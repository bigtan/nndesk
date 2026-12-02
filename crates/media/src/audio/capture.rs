//! 基于 `cpal 0.18.2` 的系统音频采集器：在 Windows 上通过默认渲染设备的输入流自动启用
//! WASAPI Loopback 采集，以有界通道避免延迟积压并输出 48kHz 立体声 5ms 低延迟音频帧。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use cpal::{
    SampleFormat, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use nndesk_application::{
    AppError,
    ports::media::{AudioCapturer, AudioFrame},
};
use tracing::warn;

use crate::audio::{
    DEFAULT_AUDIO_FRAME_MS, STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE,
    encode_f32_to_pcm16_le, resample_and_remix_f32, samples_per_frame,
};

/// 有界音频帧队列上限（8 帧 × 5ms = 40ms），超限时丢弃最老帧防止音画延迟持续漂移。
const MAX_QUEUED_CAPTURE_FRAMES: usize = 8;

/// 基于 `cpal` 的低延迟系统音频采集器。
pub struct CpalAudioCapturer {
    _stream: Stream,
    rx: Receiver<AudioFrame>,
    sample_rate: u32,
    channels: u8,
}

// SAFETY: `CpalAudioCapturer` 仅封装后台已启动的 `cpal::Stream` 句柄与线程安全 `Receiver`，
// 在 `AudioCapturer: Send` 线程间安全移交所有权并在停止时统一释放。
unsafe impl Send for CpalAudioCapturer {}

impl CpalAudioCapturer {
    /// 启动默认输出设备的环回采集（Windows WASAPI Loopback）；若无输出设备则回退默认输入设备。
    pub fn new_system_loopback() -> Result<Self, AppError> {
        let host = cpal::default_host();
        let (device, supported) = if let Some(out_dev) = host.default_output_device() {
            let cfg = out_dev
                .default_output_config()
                .map_err(|err| AppError::Media(format!("获取默认音频输出设备配置失败：{err}")))?;
            (out_dev, cfg)
        } else if let Some(in_dev) = host.default_input_device() {
            let cfg = in_dev
                .default_input_config()
                .map_err(|err| AppError::Media(format!("获取默认音频输入设备配置失败：{err}")))?;
            (in_dev, cfg)
        } else {
            return Err(AppError::Media(
                "本机未检测到可用的音频采集或环回设备".to_owned(),
            ));
        };

        let sample_format = supported.sample_format();
        let stream_config: StreamConfig = supported.into();
        let src_rate = stream_config.sample_rate;
        let src_channels = usize::from(stream_config.channels);

        let (tx, rx) = bounded::<AudioFrame>(MAX_QUEUED_CAPTURE_FRAMES);
        let seq = Arc::new(AtomicU32::new(1));
        let frame_samples = samples_per_frame(
            STREAM_AUDIO_SAMPLE_RATE,
            STREAM_AUDIO_CHANNELS,
            DEFAULT_AUDIO_FRAME_MS,
        );

        let err_cb = |err| {
            warn!("cpal 音频采集流回调异常：{err}");
        };

        let stream = match sample_format {
            SampleFormat::F32 => {
                let mut acc =
                    CaptureAccumulator::new(tx, seq, src_rate, src_channels, frame_samples);
                device.build_input_stream(
                    stream_config,
                    move |data: &[f32], _| acc.push_f32(data),
                    err_cb,
                    None,
                )
            }
            SampleFormat::I16 => {
                let mut acc =
                    CaptureAccumulator::new(tx, seq, src_rate, src_channels, frame_samples);
                let mut scratch = Vec::new();
                device.build_input_stream(
                    stream_config,
                    move |data: &[i16], _| {
                        scratch.clear();
                        scratch.extend(data.iter().map(|&s| f32::from(s) / f32::from(i16::MAX)));
                        acc.push_f32(&scratch);
                    },
                    err_cb,
                    None,
                )
            }
            SampleFormat::U16 => {
                let mut acc =
                    CaptureAccumulator::new(tx, seq, src_rate, src_channels, frame_samples);
                let mut scratch = Vec::new();
                device.build_input_stream(
                    stream_config,
                    move |data: &[u16], _| {
                        scratch.clear();
                        scratch.extend(data.iter().map(|&s| (f32::from(s) / 32768.0) - 1.0));
                        acc.push_f32(&scratch);
                    },
                    err_cb,
                    None,
                )
            }
            other => {
                return Err(AppError::Media(format!(
                    "不支持的音频采集采样格式：{other:?}"
                )));
            }
        }
        .map_err(|err| AppError::Media(format!("构建 cpal 环回音频采集流失败：{err}")))?;

        stream
            .play()
            .map_err(|err| AppError::Media(format!("启动 cpal 音频采集流失败：{err}")))?;

        Ok(Self {
            _stream: stream,
            rx,
            sample_rate: STREAM_AUDIO_SAMPLE_RATE,
            channels: STREAM_AUDIO_CHANNELS,
        })
    }
}

impl AudioCapturer for CpalAudioCapturer {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u8 {
        self.channels
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<Option<AudioFrame>, AppError> {
        let timeout = Duration::from_millis(u64::from(timeout_ms));
        match self.rx.recv_timeout(timeout) {
            Ok(frame) => Ok(Some(frame)),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(None),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                Err(AppError::Media("音频采集流已意外关闭".to_owned()))
            }
        }
    }
}

/// 回调侧定长分帧累积器：将不定长 WASAPI 回调切片重采样并切割为严格 5ms 帧投递。
struct CaptureAccumulator {
    tx: Sender<AudioFrame>,
    seq: Arc<AtomicU32>,
    src_rate: u32,
    src_channels: usize,
    frame_samples: usize,
    resampled_scratch: Vec<f32>,
    pending: Vec<f32>,
    payload_scratch: Vec<u8>,
}

impl CaptureAccumulator {
    /// 初始化重采样与分帧复用缓冲，避免音频实时回调中频繁分配。
    fn new(
        tx: Sender<AudioFrame>,
        seq: Arc<AtomicU32>,
        src_rate: u32,
        src_channels: usize,
        frame_samples: usize,
    ) -> Self {
        Self {
            tx,
            seq,
            src_rate,
            src_channels,
            frame_samples,
            resampled_scratch: Vec::with_capacity(frame_samples * 2),
            pending: Vec::with_capacity(frame_samples * 4),
            payload_scratch: Vec::with_capacity(frame_samples * 2),
        }
    }

    /// 接收一批 `f32` 采集样本，切分为定长 48kHz 双声道帧并写入有界通道。
    fn push_f32(&mut self, input: &[f32]) {
        resample_and_remix_f32(
            input,
            self.src_rate,
            self.src_channels,
            STREAM_AUDIO_SAMPLE_RATE,
            usize::from(STREAM_AUDIO_CHANNELS),
            &mut self.resampled_scratch,
        );
        self.pending.extend_from_slice(&self.resampled_scratch);

        while self.pending.len() >= self.frame_samples {
            encode_f32_to_pcm16_le(
                &self.pending[..self.frame_samples],
                &mut self.payload_scratch,
            );
            self.pending.drain(..self.frame_samples);
            let frame = AudioFrame {
                seq: self.seq.fetch_add(1, Ordering::Relaxed),
                timestamp_us: now_unix_micros(),
                sample_rate: STREAM_AUDIO_SAMPLE_RATE,
                channels: STREAM_AUDIO_CHANNELS,
                frame_ms: DEFAULT_AUDIO_FRAME_MS,
                payload: self.payload_scratch.clone(),
            };
            if let Err(TrySendError::Full(_)) = self.tx.try_send(frame) {
                // 队列满说明消费者滞后，直接丢弃该帧保持端到端低延迟。
            }
        }
    }
}

/// 返回当前 UNIX 微秒时间戳。
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
