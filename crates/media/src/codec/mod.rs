//! 视频编解码器策略模块与工厂：优先实例化硬件低延迟编解码器，失败时透明优雅降级至 OpenH264。
//! 非桌面（`--no-default-features`）模式下仅导出 100% 纯 Rust 的 `annex_b` 比特流与参数集缓存引擎。
//!
//! @author kongweiguang

pub mod annex_b;
#[cfg(all(feature = "desktop", target_os = "linux"))]
pub mod linux_probe;
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub mod mac_vt_dec;
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub mod mac_vt_enc;
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub mod mac_vt_ffi;
#[cfg(feature = "desktop")]
pub mod mac_vt_policy;
#[cfg(feature = "desktop")]
pub mod probe;
#[cfg(feature = "desktop")]
pub mod sw_openh264;
#[cfg(all(feature = "desktop", windows))]
pub mod win_d3d11_ayuv_shader;
#[cfg(all(feature = "desktop", windows))]
pub mod win_d3d11_shader;
#[cfg(all(feature = "desktop", windows))]
pub mod win_d3d11_vp;
#[cfg(all(feature = "desktop", windows))]
pub mod win_d3d11va_hevc;
pub mod win_hevc_dpb;
pub mod win_hevc_dxva;
pub mod win_hevc_syntax;
#[cfg(all(feature = "desktop", windows))]
pub mod win_mf_common;
#[cfg(all(feature = "desktop", windows))]
pub mod win_mf_d3d;
#[cfg(all(feature = "desktop", windows))]
pub mod win_mf_dec;
#[cfg(all(feature = "desktop", windows))]
pub mod win_mf_dec_format;
#[cfg(all(feature = "desktop", windows))]
pub mod win_mf_enc;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_mf_enc_vram;
#[cfg(all(feature = "desktop", windows))]
pub mod win_mf_probe;
#[cfg(all(feature = "desktop", windows))]
pub mod win_mf_tuning;
#[cfg(all(feature = "desktop", windows))]
pub mod win_nvenc_config;
#[cfg(all(feature = "desktop", windows))]
pub mod win_nvenc_ffi;
#[cfg(all(feature = "desktop", windows))]
pub mod win_nvenc_native;
#[cfg(all(feature = "desktop", windows))]
mod win_nvenc_surface;

pub use annex_b::{
    ANNEX_B_START_CODE, AccessUnitSummary, AnnexBNal, ParameterSetCache, ParameterSetUpdate,
};
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub use mac_vt_enc::{
    MacVtZeroCopyEncoder, ZeroCopyEncodedOutput, ZeroCopyEncoderWakeFn, mac_vt_zero_copy,
};
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub use mac_vt_ffi::mac_vt_ffi_pixel;
#[cfg(feature = "desktop")]
use nndesk_application::{
    AppError,
    ports::media::{EncoderConfig, VideoDecoder, VideoEncoder},
};
#[cfg(feature = "desktop")]
use nndesk_domain::VideoCodecKind;
#[cfg(feature = "desktop")]
pub use probe::{
    CodecBackendKind, CodecDescriptor, CodecProbeReport, build_capabilities_from_descriptors,
    probe_local_codecs,
};
#[cfg(all(feature = "desktop", any(windows, target_os = "macos")))]
use tracing::{info, warn};

/// 视频编码器工厂：硬件优先（NVENC / VideoToolbox / AMF / QSV）并支持按需透明回退到 OpenH264 软编。
#[cfg(feature = "desktop")]
pub struct EncoderFactory;

#[cfg(feature = "desktop")]
impl EncoderFactory {
    /// 创建最佳可用编码器；`prefer_hardware` 为 `true` 时优先尝试平台原生硬件编码器，失败则对 H.264 优雅回退软编。
    pub fn create(
        codec: VideoCodecKind,
        config: EncoderConfig,
        prefer_hardware: bool,
    ) -> Result<(CodecBackendKind, Box<dyn VideoEncoder>), AppError> {
        #[cfg(windows)]
        if prefer_hardware && matches!(codec, VideoCodecKind::H264 | VideoCodecKind::Hevc) {
            match win_nvenc_native::NvencNativeEncoder::new(codec, config.clone()) {
                Ok(native) => {
                    let backend = native.backend();
                    info!(
                        ?codec,
                        ?backend,
                        name = native.friendly_name(),
                        negotiated = ?native.negotiated_format(),
                        "已启用 Windows 原生 NVENC DirectX 11 超低延迟硬件编码器"
                    );
                    return Ok((backend, Box::new(native)));
                }
                Err(err) => {
                    warn!(
                        ?codec,
                        "原生 NVENC 初始化未命中，自动回退 Media Foundation 硬件 MFT：{err}"
                    );
                }
            }
            match win_mf_enc::MfHardwareEncoder::new(codec, config.clone()) {
                Ok(hw) => {
                    let backend = hw.backend();
                    info!(
                        ?codec,
                        ?backend,
                        name = hw.friendly_name(),
                        "已启用 Windows Media Foundation 硬件视频编码器"
                    );
                    return Ok((backend, Box::new(hw)));
                }
                Err(err) => {
                    warn!(?codec, "硬件编码器初始化失败，尝试优雅降级：{err}");
                }
            }
        }

        #[cfg(target_os = "macos")]
        if prefer_hardware && matches!(codec, VideoCodecKind::H264 | VideoCodecKind::Hevc) {
            match mac_vt_enc::MacVtEncoder::new(codec, config.clone()) {
                Ok(vt) => {
                    info!(
                        ?codec,
                        backend = ?CodecBackendKind::VideoToolbox,
                        name = vt.friendly_name(),
                        low_latency = vt.is_low_latency_active(),
                        "已启用 macOS Apple VideoToolbox 硬件视频编码器"
                    );
                    return Ok((CodecBackendKind::VideoToolbox, Box::new(vt)));
                }
                Err(err) => {
                    warn!(
                        ?codec,
                        "macOS VideoToolbox 硬件编码器初始化失败，尝试优雅降级：{err}"
                    );
                }
            }
        }

        let _ = prefer_hardware;
        match codec {
            VideoCodecKind::H264 => {
                let sw = sw_openh264::OpenH264Encoder::new(config)?;
                Ok((CodecBackendKind::OpenH264Software, Box::new(sw)))
            }
            other => Err(AppError::Media(format!(
                "当前环境无可用的 {other:?} 硬件编码器，且仅 H.264 提供软件兜底"
            ))),
        }
    }
}

/// 视频解码器工厂：平台原生硬件解码优先并支持透明回退到 OpenH264 软解。
#[cfg(feature = "desktop")]
pub struct DecoderFactory;

#[cfg(feature = "desktop")]
impl DecoderFactory {
    /// 创建最佳可用解码器；`prefer_hardware` 为 `true` 时优先尝试平台原生硬件解码器，失败则对 H.264 回退软解。
    pub fn create(
        codec: VideoCodecKind,
        prefer_hardware: bool,
    ) -> Result<(CodecBackendKind, Box<dyn VideoDecoder>), AppError> {
        #[cfg(windows)]
        if prefer_hardware && matches!(codec, VideoCodecKind::H264 | VideoCodecKind::Hevc) {
            match win_mf_dec::MfHardwareDecoder::new(codec) {
                Ok(hw) => {
                    let backend = hw.backend();
                    info!(
                        ?codec,
                        ?backend,
                        name = hw.friendly_name(),
                        "已启用 Windows Media Foundation 硬件视频解码器"
                    );
                    return Ok((backend, Box::new(hw)));
                }
                Err(err) => {
                    warn!(
                        ?codec,
                        "MF 硬件解码器初始化未命中，尝试原生 D3D11VA / 优雅降级：{err}"
                    );
                }
            }
            if codec == VideoCodecKind::Hevc {
                match win_d3d11va_hevc::WinD3d11vaHevcDecoder::new() {
                    Ok(va) => {
                        info!(
                            ?codec,
                            backend = ?CodecBackendKind::D3d11vaNative,
                            "已启用零扩展依赖原生 D3D11VA HEVC 硬件视频解码器"
                        );
                        return Ok((CodecBackendKind::D3d11vaNative, Box::new(va)));
                    }
                    Err(err) => {
                        warn!(?codec, "原生 D3D11VA HEVC 解码器初始化失败：{err}");
                    }
                }
            }
        }

        #[cfg(target_os = "macos")]
        if prefer_hardware && matches!(codec, VideoCodecKind::H264 | VideoCodecKind::Hevc) {
            match mac_vt_dec::MacVtDecoder::new(codec) {
                Ok(vt) => {
                    let backend = CodecBackendKind::VideoToolbox;
                    info!(
                        ?codec,
                        ?backend,
                        name = vt.friendly_name(),
                        "已启用 macOS Apple VideoToolbox 硬件视频解码器"
                    );
                    return Ok((backend, Box::new(vt)));
                }
                Err(err) => {
                    warn!(
                        ?codec,
                        "macOS VideoToolbox 硬件解码器初始化失败，尝试优雅降级：{err}"
                    );
                }
            }
        }

        let _ = prefer_hardware;
        match codec {
            VideoCodecKind::H264 => {
                let sw = sw_openh264::OpenH264Decoder::new()?;
                Ok((CodecBackendKind::OpenH264Software, Box::new(sw)))
            }
            other => Err(AppError::Media(format!(
                "当前环境无可用的 {other:?} 硬件解码器，且仅 H.264 提供软件兜底"
            ))),
        }
    }
}
