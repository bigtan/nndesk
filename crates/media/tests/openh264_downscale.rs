//! OpenH264 软编码器超分辨率等比降采样外置回归测试（覆盖 macOS Retina / 5K 帧场景）。
//!
//! @author kongweiguang

use std::{
    error::Error,
    time::{Duration, Instant},
};

use nndesk_application::ports::media::{CapturedFrame, EncoderConfig, PixelFormat, VideoEncoder};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_media::codec::{
    annex_b::ParameterSetCache,
    sw_openh264::{
        OPENH264_MAX_HEIGHT, OPENH264_MAX_WIDTH, OPENH264_SOFT_CAP_HEIGHT, OPENH264_SOFT_CAP_WIDTH,
        OpenH264Encoder,
    },
};

type TestResult = Result<(), Box<dyn Error>>;

fn sample_config(width: u32, height: u32) -> EncoderConfig {
    EncoderConfig {
        width,
        height,
        target_fps: 60,
        bitrate_kbps: 8_000,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    }
}

fn synthetic_bgra_frame(width: u32, height: u32, fill: u8) -> CapturedFrame {
    let stride = width * 4;
    let mut data = vec![fill; (stride as usize) * (height as usize)];
    for y in 0..height.min(16) as usize {
        for x in 0..width.min(64) as usize {
            let idx = y * (stride as usize) + x * 4;
            data[idx] = fill.wrapping_add((x * 3) as u8);
            data[idx + 1] = fill.wrapping_add((y * 5) as u8);
            data[idx + 2] = fill ^ 0x2A;
            data[idx + 3] = 255;
        }
    }
    CapturedFrame {
        display_id: 1,
        width,
        height,
        stride,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: 16_000,
        dirty_rects: Vec::new(),
        data,
        cursor: None,
    }
}

#[test]
fn openh264_downscales_retina_and_5k_frames_instead_of_failing() -> TestResult {
    // 1. 软编 1080p 基线配置遇到 MacBook Pro 16" Retina (3456x2234，高 > 2160) 必须等比降采样编码成功
    let mut enc = OpenH264Encoder::new(sample_config(
        OPENH264_SOFT_CAP_WIDTH,
        OPENH264_SOFT_CAP_HEIGHT,
    ))?;
    let retina = synthetic_bgra_frame(3456, 2234, 64);
    let mut out = Vec::new();
    let meta = enc.encode(&retina, &mut out)?;
    assert!(meta.is_keyframe);
    assert!(!out.is_empty());
    let mut ps_cache = ParameterSetCache::new();
    let summary = ps_cache.inspect_and_update(VideoCodecKind::H264, &out);
    assert!(summary.has_idr && summary.has_sps && summary.has_pps);
    assert!(enc.active_config().width <= OPENH264_SOFT_CAP_WIDTH);
    assert!(enc.active_config().height <= OPENH264_SOFT_CAP_HEIGHT);
    assert_eq!(enc.active_config().width % 2, 0);
    assert_eq!(enc.active_config().height % 2, 0);

    // 2. 上限 3840x2160 配置遇到 5K (5120x2880) 必须钳制到 OpenH264 硬上限 3840x2160 并输出合法 IDR
    let mut enc_uhd = OpenH264Encoder::new(sample_config(OPENH264_MAX_WIDTH, OPENH264_MAX_HEIGHT))?;
    let five_k = synthetic_bgra_frame(5120, 2880, 128);
    let mut out_5k = Vec::new();
    let meta_5k = enc_uhd.encode(&five_k, &mut out_5k)?;
    assert!(meta_5k.is_keyframe);
    assert!(!out_5k.is_empty());
    assert_eq!(enc_uhd.active_config().width, OPENH264_MAX_WIDTH);
    assert_eq!(enc_uhd.active_config().height, OPENH264_MAX_HEIGHT);

    // 3. 标准 1920x1080 帧直通编码不发生缩放
    let mut enc_1080 = OpenH264Encoder::new(sample_config(1920, 1080))?;
    let fhd = synthetic_bgra_frame(1920, 1080, 180);
    let mut out_fhd = Vec::new();
    let meta_fhd = enc_1080.encode(&fhd, &mut out_fhd)?;
    assert!(meta_fhd.is_keyframe);
    assert!(!out_fhd.is_empty());
    assert_eq!(enc_1080.active_config().width, 1920);
    assert_eq!(enc_1080.active_config().height, 1080);

    // 4. 模拟 ABR `pin_reconfigure_to_captured_dimensions` 回写 3456x2234：软编上限仍锁定在 1920x1080，绝不撑大到 3342x2160
    let mut enc_locked = OpenH264Encoder::new(sample_config(
        OPENH264_SOFT_CAP_WIDTH,
        OPENH264_SOFT_CAP_HEIGHT,
    ))?;
    let mut inflight_cfg = sample_config(3456, 2234);
    inflight_cfg.bitrate_kbps = 12_000;
    let _ = enc_locked.reconfigure_at(&inflight_cfg, Instant::now() + Duration::from_secs(3))?;
    let mut out_locked = Vec::new();
    let meta_locked = enc_locked.encode(&retina, &mut out_locked)?;
    assert!(meta_locked.is_keyframe);
    assert!(!out_locked.is_empty());
    assert!(enc_locked.active_config().width <= OPENH264_SOFT_CAP_WIDTH);
    assert!(enc_locked.active_config().height <= OPENH264_SOFT_CAP_HEIGHT);
    assert_eq!(
        (
            enc_locked.active_config().width,
            enc_locked.active_config().height
        ),
        (1670, 1080)
    );
    Ok(())
}
