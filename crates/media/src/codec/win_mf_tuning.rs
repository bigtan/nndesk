//! Windows Media Foundation 硬件编码器超低延迟调优、4:4:4 / 10-bit 格式协商与降级辅助模块。
//!
//! 针对 RTX 5080 (NVENC) 与 AMD Radeon (AMF) 硬件编码器定制零 B 帧、2 帧紧缩 VBV 缓冲、
//! 1.5x 瞬时突发码率上限（优化静动切换锐度）及 CABAC 高清晰文本模式；在驱动不支持
//! P010（10-bit HDR）或 AYUV（4:4:4）时透明安全降级至 NV12 并如实回报协商状态。
//!
//! @author kongweiguang

use std::{mem::size_of, sync::OnceLock};

use nndesk_application::{
    AppError,
    ports::media::{CapturedFrame, EncoderConfig, PixelFormat},
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use tracing::{debug, warn};
use windows::{
    Win32::{
        Graphics::Dxgi::Common::{
            DXGI_FORMAT, DXGI_FORMAT_AYUV, DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
        },
        Media::MediaFoundation::{
            CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonLowLatency,
            CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
            CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
            CODECAPI_AVEncCommonRealTime, CODECAPI_AVEncH264CABACEnable,
            CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
            CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate, IMFTransform, MF_MT_MPEG2_PROFILE,
            MFT_INPUT_TYPES_Attributes, MFT_OUTPUT_TYPES_Attributes, MFT_REGISTER_TYPE_INFO,
            MFVideoFormat_AYUV, MFVideoFormat_NV12, MFVideoFormat_P010,
            eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_LowDelayVBR,
            eAVEncH265VProfile_Main_420_10,
        },
    },
    core::GUID,
};

use crate::{
    codec::{
        win_mf_common::{
            MfRuntimeGuard, build_video_media_type, codec_to_mf_subtype, find_hardware_mfts,
        },
        win_mf_d3d::{codec_api_set_bool, codec_api_set_u32},
    },
    color::{
        ColorSpace, I420Layout, Nv12Layout, Yuv444Layout, bgra_to_nv12_into, bgra_to_yuv444_into,
        i420_to_nv12_into,
    },
};

/// 硬件编码器最终协商落地的输入表面格式与色深/色度元信息（供 `EncodedPacketMeta` 如实上报）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NegotiatedInputFormat {
    pub dxgi_format: DXGI_FORMAT,
    pub color_depth: ColorDepth,
    pub chroma: ChromaSubsampling,
}

impl NegotiatedInputFormat {
    /// 返回标准 8-bit 4:2:0 NV12 基线格式。
    pub const fn nv12() -> Self {
        Self {
            dxgi_format: DXGI_FORMAT_NV12,
            color_depth: ColorDepth::Bit8,
            chroma: ChromaSubsampling::Yuv420,
        }
    }

    /// 返回当前协商格式是否真正运行在 10-bit HDR 管线。
    pub const fn is_hdr10(self) -> bool {
        matches!(self.color_depth, ColorDepth::Bit10)
    }

    /// 返回当前协商格式是否真正运行在 4:4:4 无色度抽样管线。
    pub const fn is_chroma_444(self) -> bool {
        matches!(self.chroma, ChromaSubsampling::Yuv444)
    }
}

/// 单个硬件 MFT 注册属性中声明的高级像素格式支持探测结果（非侵入式读取，零 GPU 会话开销）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HardwareFormatSupport {
    pub supports_p010: bool,
    pub supports_ayuv: bool,
}

/// 汇总探测指定视频标准下本机全部硬件编码器 MFT 注册声明的 P010 / AYUV 输入能力（不激活硬件会话，结果进程内缓存）。
pub fn probe_hardware_encoder_format_support(codec: VideoCodecKind) -> HardwareFormatSupport {
    static H264_CACHE: OnceLock<HardwareFormatSupport> = OnceLock::new();
    static HEVC_CACHE: OnceLock<HardwareFormatSupport> = OnceLock::new();
    match codec {
        VideoCodecKind::H264 => {
            *H264_CACHE.get_or_init(|| probe_mft_formats_for_codec(codec, true))
        }
        VideoCodecKind::Hevc => {
            *HEVC_CACHE.get_or_init(|| probe_mft_formats_for_codec(codec, true))
        }
        _ => HardwareFormatSupport::default(),
    }
}

/// 汇总探测指定视频标准下本机全部硬件解码器 MFT 注册声明的 P010 / AYUV 输出能力（不激活硬件会话，结果进程内缓存）。
pub fn probe_hardware_decoder_format_support(codec: VideoCodecKind) -> HardwareFormatSupport {
    static H264_CACHE: OnceLock<HardwareFormatSupport> = OnceLock::new();
    static HEVC_CACHE: OnceLock<HardwareFormatSupport> = OnceLock::new();
    match codec {
        VideoCodecKind::H264 => {
            *H264_CACHE.get_or_init(|| probe_mft_formats_for_codec(codec, false))
        }
        VideoCodecKind::Hevc => {
            *HEVC_CACHE.get_or_init(|| probe_mft_formats_for_codec(codec, false))
        }
        _ => HardwareFormatSupport::default(),
    }
}

/// 枚举指定方向（编码器读 `MFT_INPUT_TYPES_Attributes`，解码器读 `MFT_OUTPUT_TYPES_Attributes`）的 P010 / AYUV 声明。
fn probe_mft_formats_for_codec(codec: VideoCodecKind, is_encoder: bool) -> HardwareFormatSupport {
    let Ok(_rt) = MfRuntimeGuard::acquire() else {
        return HardwareFormatSupport::default();
    };
    let Ok(candidates) = find_hardware_mfts(codec, is_encoder) else {
        return HardwareFormatSupport::default();
    };
    let attr_key = if is_encoder {
        &MFT_INPUT_TYPES_Attributes
    } else {
        &MFT_OUTPUT_TYPES_Attributes
    };
    let mut agg = HardwareFormatSupport::default();
    for cand in &candidates {
        let one = probe_mft_format_support_attr(&cand.activate, attr_key);
        agg.supports_p010 |= one.supports_p010;
        agg.supports_ayuv |= one.supports_ayuv;
    }
    agg
}

/// 在不激活 MFT 实例的前提下读取 `MFT_INPUT_TYPES_Attributes`，快速检测是否声明支持 P010 / AYUV。
pub fn probe_mft_input_format_support(activate: &IMFActivate) -> HardwareFormatSupport {
    probe_mft_format_support_attr(activate, &MFT_INPUT_TYPES_Attributes)
}

/// 在不激活 MFT 实例的前提下读取指定注册类型数组属性，检测是否包含 P010 / AYUV 子类型。
fn probe_mft_format_support_attr(activate: &IMFActivate, attr_key: &GUID) -> HardwareFormatSupport {
    // SAFETY: 只读查询 `IMFActivate` 注册属性中的 `MFT_REGISTER_TYPE_INFO` 数组。
    unsafe {
        let Ok(byte_len) = activate.GetBlobSize(attr_key) else {
            return HardwareFormatSupport::default();
        };
        let entry_size = size_of::<MFT_REGISTER_TYPE_INFO>();
        if (byte_len as usize) < entry_size {
            return HardwareFormatSupport::default();
        }
        let mut blob = vec![0u8; byte_len as usize];
        let mut written = 0u32;
        if activate
            .GetBlob(attr_key, &mut blob, Some(&mut written))
            .is_err()
        {
            return HardwareFormatSupport::default();
        }
        let count = (written as usize) / entry_size;
        let mut support = HardwareFormatSupport::default();
        for idx in 0..count {
            let offset = idx * entry_size;
            let info: MFT_REGISTER_TYPE_INFO =
                std::ptr::read_unaligned(blob.as_ptr().add(offset).cast());
            if info.guidSubtype == MFVideoFormat_P010 {
                support.supports_p010 = true;
            } else if info.guidSubtype == MFVideoFormat_AYUV {
                support.supports_ayuv = true;
            }
        }
        support
    }
}

/// 应用面向 RTX 5080 (NVENC) 与 AMD Radeon (AMF) 的超低延迟编码参数调优（容忍驱动忽略的可选键）。
pub fn apply_low_latency_codec_api(
    api: &ICodecAPI,
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
    negotiated: NegotiatedInputFormat,
) {
    let fps = u32::from(cfg.target_fps.clamp(1, 240));
    let mean_bps = cfg
        .bitrate_kbps
        .saturating_mul(1000)
        .clamp(256_000, 200_000_000);
    // 允许 1.5x 瞬时突发码率以保证静态画面切入高速运动或高细节文字滚屏时不糊屏。
    let max_bps = mean_bps
        .saturating_add(mean_bps / 2)
        .clamp(mean_bps, 240_000_000);
    // 紧缩 VBV 缓冲至约 2 帧预算，兼顾超低排队延迟与关键帧突发容纳能力。
    let vbv_bytes = ((mean_bps / 8) / fps.max(1))
        .saturating_mul(2)
        .clamp(16_384, 4_000_000);
    // 2 秒 GOP（120 帧 @ 60fps），既省静态带宽又避免长周期漂移；断包场景由按需 IDR 立即修复。
    let gop_size = fps.saturating_mul(2).clamp(30, 480);
    // 高码率锐利办公/4:4:4/10-bit 请求偏重画质细节（70），标准实时串流偏重极限编码速度（35）。
    let quality_vs_speed = if cfg.chroma == ChromaSubsampling::Yuv444
        || cfg.color_depth == ColorDepth::Bit10
        || cfg.bitrate_kbps >= 20_000
    {
        70u32
    } else {
        35u32
    };

    let _ = codec_api_set_bool(api, &CODECAPI_AVLowLatencyMode, true);
    let _ = codec_api_set_bool(api, &CODECAPI_AVEncCommonLowLatency, true);
    let _ = codec_api_set_bool(api, &CODECAPI_AVEncCommonRealTime, true);
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncMPVGOPSize, gop_size);

    if codec_api_set_u32(
        api,
        &CODECAPI_AVEncCommonRateControlMode,
        eAVEncCommonRateControlMode_LowDelayVBR.0 as u32,
    )
    .is_err()
    {
        let _ = codec_api_set_u32(
            api,
            &CODECAPI_AVEncCommonRateControlMode,
            eAVEncCommonRateControlMode_CBR.0 as u32,
        );
    }
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonMeanBitRate, mean_bps);
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonMaxBitRate, max_bps);
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonBufferSize, vbv_bytes);
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonQualityVsSpeed, quality_vs_speed);

    if codec == VideoCodecKind::H264 {
        // 开启 CABAC 显著提升小字文本与高对比 UI 边缘清晰度，现代 GPU 硬编延迟开销几乎为零。
        let _ = codec_api_set_bool(api, &CODECAPI_AVEncH264CABACEnable, true);
    }

    debug!(
        ?codec,
        mean_bps,
        max_bps,
        vbv_bytes,
        gop_size,
        quality_vs_speed,
        negotiated = ?negotiated,
        "已应用硬件编码器超低延迟参数调优"
    );
}

/// 按 MF 规范先配置编码器输出媒体类型，再按请求优先级尝试 P010 / AYUV 输入类型并在驱动不支持时优雅降级至 NV12。
pub fn configure_encoder_types(
    transform: &IMFTransform,
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
) -> Result<NegotiatedInputFormat, AppError> {
    let subtype = codec_to_mf_subtype(codec)?;
    let fps = u32::from(cfg.target_fps.clamp(1, 240));
    let bps = cfg
        .bitrate_kbps
        .saturating_mul(1000)
        .clamp(256_000, 200_000_000);

    // 1. 尝试 10-bit HEVC（Main10 + P010）；若驱动或平台 MFT 拒绝则自动回退至 8-bit 路径。
    if cfg.color_depth == ColorDepth::Bit10 {
        if codec == VideoCodecKind::Hevc {
            if let Ok(negotiated) = try_set_hevc_p010(transform, &subtype, cfg, fps, bps) {
                return Ok(negotiated);
            }
            warn!("硬件 HEVC 编码器不支持 Main10/P010 输入，自动安全降级至 8-bit NV12");
        } else {
            warn!(
                ?codec,
                "非 HEVC 编码器不启用 10-bit Main10，自动安全降级至 8-bit"
            );
        }
    }

    // 2. 设置标准 8-bit 输出媒体类型。
    let out_type = build_video_media_type(&subtype, cfg.width, cfg.height, fps, Some(bps))?;
    // SAFETY: 遵循 MF 编码器规范先设输出类型。
    unsafe {
        transform
            .SetOutputType(0, &out_type, 0)
            .map_err(|err| AppError::Media(format!("硬件编码器 SetOutputType 失败：{err}")))?;
    }

    // 3. 若调用方请求 4:4:4 锐利文本模式，尝试 AYUV 输入；不支持则透明降级 NV12 并开启高码率锐利调优。
    if cfg.chroma == ChromaSubsampling::Yuv444 {
        let ayuv_type =
            build_video_media_type(&MFVideoFormat_AYUV, cfg.width, cfg.height, fps, None)?;
        // SAFETY: 探测 MFT 是否接受 AYUV（4:4:4）输入媒体类型。
        if unsafe { transform.SetInputType(0, &ayuv_type, 0) }.is_ok() {
            return Ok(NegotiatedInputFormat {
                dxgi_format: DXGI_FORMAT_AYUV,
                color_depth: ColorDepth::Bit8,
                chroma: ChromaSubsampling::Yuv444,
            });
        }
        warn!(
            ?codec,
            "当前 Windows MF 硬件编码器不支持 AYUV (4:4:4) 输入，已安全降级至 NV12 高锐度模式"
        );
    }

    let nv12_type = build_video_media_type(&MFVideoFormat_NV12, cfg.width, cfg.height, fps, None)?;
    // SAFETY: 设置最广泛支持的 NV12 硬件编码输入类型。
    unsafe {
        transform
            .SetInputType(0, &nv12_type, 0)
            .map_err(|err| AppError::Media(format!("硬件编码器 SetInputType(NV12) 失败：{err}")))?;
    }
    Ok(NegotiatedInputFormat::nv12())
}

/// 尝试为 HEVC 硬件编码器协商 Main10 输出与 P010 输入媒体类型。
fn try_set_hevc_p010(
    transform: &IMFTransform,
    hevc_subtype: &GUID,
    cfg: &EncoderConfig,
    fps: u32,
    bps: u32,
) -> Result<NegotiatedInputFormat, AppError> {
    let out_type = build_video_media_type(hevc_subtype, cfg.width, cfg.height, fps, Some(bps))?;
    // SAFETY: 设置 HEVC Main10 Profile 并测试 MFT 是否同时接受 Main10 输出与 P010 输入。
    unsafe {
        let _ = out_type.SetUINT32(
            &MF_MT_MPEG2_PROFILE,
            eAVEncH265VProfile_Main_420_10.0 as u32,
        );
        transform
            .SetOutputType(0, &out_type, 0)
            .map_err(|err| AppError::Media(format!("SetOutputType(HEVC Main10) 失败：{err}")))?;
        let p010_type =
            build_video_media_type(&MFVideoFormat_P010, cfg.width, cfg.height, fps, None)?;
        transform
            .SetInputType(0, &p010_type, 0)
            .map_err(|err| AppError::Media(format!("SetInputType(P010) 失败：{err}")))?;
    }
    Ok(NegotiatedInputFormat {
        dxgi_format: DXGI_FORMAT_P010,
        color_depth: ColorDepth::Bit10,
        chroma: ChromaSubsampling::Yuv420,
    })
}

/// 在编码器触发 `MF_E_TRANSFORM_STREAM_CHANGE` 后重新采纳首个可用输出媒体类型。
pub fn renegotiate_encoder_output_type(transform: &IMFTransform) -> Result<(), AppError> {
    // SAFETY: 从 MFT 枚举更新后的可用输出类型并设回流 0。
    unsafe {
        let next_type = transform.GetOutputAvailableType(0, 0).map_err(|err| {
            AppError::Media(format!("编码器 STREAM_CHANGE 获取输出类型失败：{err}"))
        })?;
        transform.SetOutputType(0, &next_type, 0).map_err(|err| {
            AppError::Media(format!("编码器 STREAM_CHANGE 设置输出类型失败：{err}"))
        })?;
    }
    Ok(())
}

/// 将 CPU 采集帧转换为硬件编码器当前协商的目标格式（NV12 / P010 / AYUV），复用暂存缓冲实现零每帧分配。
pub fn prepare_cpu_input_bytes<'a>(
    frame: &CapturedFrame,
    negotiated: NegotiatedInputFormat,
    nv12_scratch: &'a mut Vec<u8>,
    alt_scratch: &'a mut Vec<u8>,
) -> Result<&'a [u8], AppError> {
    if negotiated.dxgi_format == DXGI_FORMAT_AYUV {
        if frame.pixel_format == PixelFormat::Bgra8 {
            let yuv_layout = Yuv444Layout::packed(frame.width, frame.height)?;
            bgra_to_yuv444_into(
                &frame.data,
                frame.stride,
                yuv_layout,
                ColorSpace::Bt709Limited,
                nv12_scratch,
            )?;
            pack_yuv444_to_ayuv_into(nv12_scratch, frame.width, frame.height, alt_scratch);
            return Ok(alt_scratch.as_slice());
        }
        return Err(AppError::Media(format!(
            "AYUV 4:4:4 编码路径仅支持 BGRA8 CPU 输入，实际 {:?}",
            frame.pixel_format
        )));
    }

    prepare_nv12_scratch(frame, nv12_scratch)?;
    if negotiated.dxgi_format == DXGI_FORMAT_P010 {
        expand_nv12_to_p010_into(nv12_scratch, alt_scratch);
        return Ok(alt_scratch.as_slice());
    }
    Ok(nv12_scratch.as_slice())
}

/// 将输入帧准备为紧凑 NV12 字节数据（复用内部暂存区，避免每帧分配）。
fn prepare_nv12_scratch(
    frame: &CapturedFrame,
    nv12_scratch: &mut Vec<u8>,
) -> Result<Nv12Layout, AppError> {
    let layout = Nv12Layout::packed(frame.width, frame.height)?;
    match frame.pixel_format {
        PixelFormat::Bgra8 => {
            bgra_to_nv12_into(
                &frame.data,
                frame.stride,
                layout,
                ColorSpace::Bt709Limited,
                nv12_scratch,
            )?;
        }
        PixelFormat::Nv12 => {
            if frame.stride == frame.width && frame.data.len() >= layout.total_len {
                nv12_scratch.clear();
                nv12_scratch.extend_from_slice(&frame.data[..layout.total_len]);
            } else {
                let src_layout = Nv12Layout::with_strides(
                    frame.width,
                    frame.height,
                    frame.stride,
                    frame.stride,
                )?;
                if frame.data.len() < src_layout.total_len {
                    return Err(AppError::Media("输入 NV12 帧字节长度不足".to_owned()));
                }
                nv12_scratch.resize(layout.total_len, 0);
                let w = frame.width as usize;
                let h = frame.height as usize;
                let (src_y, src_uv) = frame.data.split_at(src_layout.y_len);
                let (dst_y, dst_uv) = nv12_scratch.split_at_mut(layout.y_len);
                for row in 0..h {
                    let s = row * src_layout.y_stride as usize;
                    dst_y[row * w..(row + 1) * w].copy_from_slice(&src_y[s..s + w]);
                }
                for row in 0..(h / 2) {
                    let s = row * src_layout.uv_stride as usize;
                    dst_uv[row * w..(row + 1) * w].copy_from_slice(&src_uv[s..s + w]);
                }
            }
        }
        PixelFormat::I420 => {
            let src_layout = I420Layout::packed(frame.width, frame.height)?;
            i420_to_nv12_into(&frame.data, src_layout, layout, nv12_scratch)?;
        }
        other => {
            return Err(AppError::Media(format!(
                "MF 硬件编码器暂不支持输入像素格式 {other:?}"
            )));
        }
    }
    Ok(layout)
}

/// 将紧凑 8-bit NV12 平面高位对齐提升为 16-bit 小端 P010（供 10-bit 编码器的 CPU 回退路径复用）。
pub fn expand_nv12_to_p010_into(nv12: &[u8], dst_p010: &mut Vec<u8>) {
    dst_p010.clear();
    dst_p010.reserve(nv12.len() * 2);
    for &sample in nv12 {
        // P010 将 10-bit 采样存放在 16-bit 字的高位，8-bit 值左移 8 位即可无损映射为 [0, sample]。
        dst_p010.push(0);
        dst_p010.push(sample);
    }
}

/// 将紧凑平面 YUV444（Y + U + V）打包为 Media Foundation `AYUV`（每像素 4 字节：`[V, U, Y, 255]`）。
pub fn pack_yuv444_to_ayuv_into(yuv444: &[u8], width: u32, height: u32, dst_ayuv: &mut Vec<u8>) {
    let plane_len = (width as usize) * (height as usize);
    if yuv444.len() < plane_len * 3 {
        dst_ayuv.clear();
        return;
    }
    let y_plane = &yuv444[..plane_len];
    let u_plane = &yuv444[plane_len..plane_len * 2];
    let v_plane = &yuv444[plane_len * 2..plane_len * 3];
    dst_ayuv.clear();
    dst_ayuv.reserve(plane_len * 4);
    for idx in 0..plane_len {
        dst_ayuv.push(v_plane[idx]);
        dst_ayuv.push(u_plane[idx]);
        dst_ayuv.push(y_plane[idx]);
        dst_ayuv.push(255);
    }
}
