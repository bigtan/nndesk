//! 基于 `cpal 0.18.2` 的主控端低延迟音频播放器：支持有界抖动缓冲（超限自动丢旧帧防积压）、
//! 原子静音/音量控制与欠载静音填充（零爆音）。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

use cpal::{
    SampleFormat, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use nndesk_application::{
    AppError,
    ports::media::{AudioFrame, AudioPlayer},
};
use tracing::warn;

use crate::audio::{decode_pcm16_le_to_f32, resample_and_remix_f32};

/// 播放侧允许缓存的最大音频时长（50 ms），超出即裁剪队首旧样本确保低延迟实时播放。
const MAX_PLAYBACK_BUFFER_MS: usize = 50;

/// 音频播放共享状态（渲染回调与推流线程共享）。
struct PlaybackRing {
    samples: Mutex<VecDeque<f32>>,
    max_samples: usize,
    dst_rate: u32,
    dst_channels: usize,
    muted: AtomicBool,
    volume_bits: AtomicU32,
}

impl PlaybackRing {
    /// 创建有界播放环形缓冲状态。
    fn new(dst_rate: u32, dst_channels: usize) -> Self {
        let max_samples = ((dst_rate as usize * MAX_PLAYBACK_BUFFER_MS) / 1000) * dst_channels;
        Self {
            samples: Mutex::new(VecDeque::with_capacity(max_samples)),
            max_samples: max_samples.max(dst_channels * 256),
            dst_rate,
            dst_channels,
            muted: AtomicBool::new(false),
            volume_bits: AtomicU32::new(1.0_f32.to_bits()),
        }
    }

    /// 推入已转换到目标设备格式的样本，超过低延迟上限时按整帧声道对齐裁剪队首陈旧音频（杜绝左右声道错位）。
    fn push_samples(&self, data: &[f32]) {
        let mut guard = match self.samples.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.len() + data.len() > self.max_samples {
            let overflow = (guard.len() + data.len()).saturating_sub(self.max_samples);
            let ch = self.dst_channels.max(1);
            let aligned_overflow = overflow.div_ceil(ch) * ch;
            let aligned_avail = (guard.len() / ch) * ch;
            let drain_count = aligned_overflow.min(aligned_avail);
            guard.drain(..drain_count);
        }
        guard.extend(data.iter().copied());
    }

    /// 从环形缓冲读取样本填充音频设备输出切片；静音或欠载时平滑补零。
    fn pop_into_f32(&self, dst: &mut [f32]) {
        let muted = self.muted.load(Ordering::Relaxed);
        let volume = f32::from_bits(self.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0);
        let mut guard = match self.samples.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        for out in dst.iter_mut() {
            let sample = guard.pop_front().unwrap_or(0.0);
            *out = if muted { 0.0 } else { sample * volume };
        }
    }
}

/// 基于 `cpal` 的主控端低延迟音频播放器。
pub struct CpalAudioPlayer {
    _stream: Stream,
    ring: Arc<PlaybackRing>,
    decoded_scratch: Vec<f32>,
    resampled_scratch: Vec<f32>,
}

// SAFETY: `CpalAudioPlayer` 封装已激活的 `cpal::Stream` 及线程安全 `Arc<PlaybackRing>`。
unsafe impl Send for CpalAudioPlayer {}

impl CpalAudioPlayer {
    /// 打开系统默认音频输出设备并启动实时播放流。
    pub fn new() -> Result<Self, AppError> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| AppError::Media("未找到可用的系统默认音频输出设备".to_owned()))?;
        let supported = device
            .default_output_config()
            .map_err(|err| AppError::Media(format!("获取默认音频输出配置失败：{err}")))?;
        let sample_format = supported.sample_format();
        let stream_config: StreamConfig = supported.into();
        let ring = Arc::new(PlaybackRing::new(
            stream_config.sample_rate,
            usize::from(stream_config.channels),
        ));
        let ring_for_cb = Arc::clone(&ring);

        let err_cb = |err| {
            warn!("cpal 音频播放流回调异常：{err}");
        };

        let stream = match sample_format {
            SampleFormat::F32 => device.build_output_stream(
                stream_config,
                move |data: &mut [f32], _| ring_for_cb.pop_into_f32(data),
                err_cb,
                None,
            ),
            SampleFormat::I16 => {
                let mut tmp = Vec::new();
                device.build_output_stream(
                    stream_config,
                    move |data: &mut [i16], _| {
                        tmp.resize(data.len(), 0.0);
                        ring_for_cb.pop_into_f32(&mut tmp);
                        for (dst, &src) in data.iter_mut().zip(tmp.iter()) {
                            *dst = (src.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
                        }
                    },
                    err_cb,
                    None,
                )
            }
            SampleFormat::U16 => {
                let mut tmp = Vec::new();
                device.build_output_stream(
                    stream_config,
                    move |data: &mut [u16], _| {
                        tmp.resize(data.len(), 0.0);
                        ring_for_cb.pop_into_f32(&mut tmp);
                        for (dst, &src) in data.iter_mut().zip(tmp.iter()) {
                            let norm = (src.clamp(-1.0, 1.0) + 1.0) * 0.5;
                            *dst = (norm * f32::from(u16::MAX)).round() as u16;
                        }
                    },
                    err_cb,
                    None,
                )
            }
            other => {
                return Err(AppError::Media(format!(
                    "不支持的音频输出采样格式：{other:?}"
                )));
            }
        }
        .map_err(|err| AppError::Media(format!("构建 cpal 音频播放流失败：{err}")))?;

        stream
            .play()
            .map_err(|err| AppError::Media(format!("启动 cpal 音频播放流失败：{err}")))?;

        Ok(Self {
            _stream: stream,
            ring,
            decoded_scratch: Vec::with_capacity(2048),
            resampled_scratch: Vec::with_capacity(2048),
        })
    }
}

impl AudioPlayer for CpalAudioPlayer {
    fn play(&mut self, frame: &AudioFrame) -> Result<(), AppError> {
        if frame.payload.is_empty() || frame.channels == 0 || frame.sample_rate == 0 {
            return Ok(());
        }
        decode_pcm16_le_to_f32(&frame.payload, 1.0, &mut self.decoded_scratch)?;
        resample_and_remix_f32(
            &self.decoded_scratch,
            frame.sample_rate,
            usize::from(frame.channels),
            self.ring.dst_rate,
            self.ring.dst_channels,
            &mut self.resampled_scratch,
        );
        self.ring.push_samples(&self.resampled_scratch);
        Ok(())
    }

    fn set_muted(&mut self, muted: bool) {
        self.ring.muted.store(muted, Ordering::Relaxed);
    }

    fn set_volume(&mut self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.ring
            .volume_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }
}
