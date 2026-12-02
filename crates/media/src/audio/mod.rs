//! 音频采集、低延迟播放与 48kHz PCM 紧凑帧封装（兼容单条 QUIC Datagram 5ms 帧长）。
//!
//! @author kongweiguang

pub mod capture;
pub mod player;

use nndesk_application::{AppError, ports::media::AudioFrame};

/// 统一内部串流采样率（48 kHz，与 Opus 及 WASAPI 共享模式默认速率对齐）。
pub const STREAM_AUDIO_SAMPLE_RATE: u32 = 48_000;
/// 统一内部串流声道数（双声道立体声）。
pub const STREAM_AUDIO_CHANNELS: u8 = 2;
/// 默认低延迟音频帧长（5 ms：48kHz 双声道 i16 PCM 仅占 960 字节，可直接装入单条 1200B QUIC Datagram）。
pub const DEFAULT_AUDIO_FRAME_MS: u8 = 5;

/// 计算指定采样率、声道数与帧长对应的交错采样点数（每声道帧数 × 声道数）。
pub const fn samples_per_frame(sample_rate: u32, channels: u8, frame_ms: u8) -> usize {
    let frames_per_ch = (sample_rate as usize * frame_ms as usize) / 1000;
    frames_per_ch * (channels as usize)
}

/// 将 `f32`（`[-1.0, 1.0]`）交错音频样本编码为小端 `i16` PCM 字节切片，防溢出饱和限幅。
pub fn encode_f32_to_pcm16_le(samples: &[f32], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(samples.len() * 2);
    for &sample in samples {
        let clamped = if sample.is_finite() {
            sample.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let quantized = (clamped * f32::from(i16::MAX)).round() as i16;
        out.extend_from_slice(&quantized.to_le_bytes());
    }
}

/// 将小端 `i16` PCM 载荷解码为 `f32`（`[-1.0, 1.0]`）交错样本并按音量缩放。
pub fn decode_pcm16_le_to_f32(
    payload: &[u8],
    volume: f32,
    out: &mut Vec<f32>,
) -> Result<(), AppError> {
    if !payload.len().is_multiple_of(2) {
        return Err(AppError::Media(format!(
            "PCM16 音频载荷字节数必须为偶数，实际为 {}",
            payload.len()
        )));
    }
    let gain = if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        0.0
    };
    out.clear();
    out.reserve(payload.len() / 2);
    let (chunks, _) = payload.as_chunks::<2>();
    for chunk in chunks {
        let sample = i16::from_le_bytes(*chunk);
        out.push((f32::from(sample) / f32::from(i16::MAX)) * gain);
    }
    Ok(())
}

/// 将任意设备声道与采样率的交错 `f32` 缓冲转换为目标声道数与采样率（轻量线性重采样）。
pub fn resample_and_remix_f32(
    input: &[f32],
    src_rate: u32,
    src_channels: usize,
    dst_rate: u32,
    dst_channels: usize,
    out: &mut Vec<f32>,
) {
    out.clear();
    if input.is_empty() || src_channels == 0 || dst_channels == 0 || src_rate == 0 || dst_rate == 0
    {
        return;
    }
    let src_frames = input.len() / src_channels;
    if src_frames == 0 {
        return;
    }

    if src_rate == dst_rate && src_channels == dst_channels {
        out.extend_from_slice(&input[..src_frames * src_channels]);
        return;
    }

    let dst_frames =
        ((src_frames as u64 * u64::from(dst_rate)) / u64::from(src_rate)).max(1) as usize;
    out.reserve(dst_frames * dst_channels);
    let step = (src_frames as f64) / (dst_frames as f64);

    for df in 0..dst_frames {
        let pos = (df as f64) * step;
        let idx0 = (pos.floor() as usize).min(src_frames - 1);
        let idx1 = (idx0 + 1).min(src_frames - 1);
        let frac = (pos - (idx0 as f64)) as f32;

        for ch in 0..dst_channels {
            let s0 = sample_channel(input, idx0, src_channels, ch);
            let s1 = sample_channel(input, idx1, src_channels, ch);
            out.push(s0 + (s1 - s0) * frac);
        }
    }
}

/// 构造标准 48kHz 立体声 `AudioFrame` 封装包。
pub fn build_pcm_audio_frame(
    seq: u32,
    timestamp_us: u64,
    channels: u8,
    frame_ms: u8,
    pcm_f32: &[f32],
) -> AudioFrame {
    let mut payload = Vec::with_capacity(pcm_f32.len() * 2);
    encode_f32_to_pcm16_le(pcm_f32, &mut payload);
    AudioFrame {
        seq,
        timestamp_us,
        sample_rate: STREAM_AUDIO_SAMPLE_RATE,
        channels,
        frame_ms,
        payload,
    }
}

/// 按声道数安全读取交错样本，支持单声道复制到双声道与多声道截断混音。
fn sample_channel(input: &[f32], frame: usize, src_channels: usize, dst_ch: usize) -> f32 {
    let base = frame * src_channels;
    if src_channels == 1 {
        input[base]
    } else if dst_ch < src_channels {
        input[base + dst_ch]
    } else {
        input[base]
    }
}
