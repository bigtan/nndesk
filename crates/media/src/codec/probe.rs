//! 启动期硬件编解码能力探测与打分：扫描 Windows Media Foundation Hardware MFT（NVENC / AMF / QSV）
//! 与 OpenH264 软编解兜底，输出有序候选列表及协议握手用的 `CodecCapabilities`。
//!
//! @author kongweiguang

use nndesk_domain::VideoCodecKind;
use nndesk_protocol::CodecCapabilities;

/// 编解码实现后端标识，供工厂择优选择并在 HUD 中如实展示硬件加速来源。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CodecBackendKind {
    NvencNative,
    VideoToolbox,
    MfNvenc,
    LinuxNvencNative,
    LinuxVaapi,
    MfAmf,
    MfQsv,
    MfGenericHardware,
    OpenH264Software,
}

impl CodecBackendKind {
    /// 判断该后端是否属于 GPU 硬件加速路径。
    pub const fn is_hardware(self) -> bool {
        !matches!(self, Self::OpenH264Software)
    }

    /// 返回固定优先级分值（原生 NVENC > VideoToolbox > MF/Linux NVENC > Linux VA-API / AMD AMF > Intel QSV > 通用硬件 MFT > 软编解）。
    pub const fn priority_score(self) -> u16 {
        match self {
            Self::NvencNative => 1100,
            Self::VideoToolbox => 1050,
            Self::MfNvenc => 1000,
            Self::LinuxNvencNative => 1000,
            Self::LinuxVaapi => 900,
            Self::MfAmf => 900,
            Self::MfQsv => 850,
            Self::MfGenericHardware => 700,
            Self::OpenH264Software => 200,
        }
    }
}

/// 单个被探测到的编解码器条目。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodecDescriptor {
    pub codec: VideoCodecKind,
    pub backend: CodecBackendKind,
    pub friendly_name: String,
    pub is_hardware: bool,
    pub score: u16,
}

/// 本机编解码能力探测报告，同时覆盖编码器与解码器清单以及协商能力摘要。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodecProbeReport {
    pub encoders: Vec<CodecDescriptor>,
    pub decoders: Vec<CodecDescriptor>,
    pub capabilities: CodecCapabilities,
}

impl CodecProbeReport {
    /// 返回指定视频标准下得分最高的编码器候选。
    pub fn best_encoder(&self, codec: VideoCodecKind) -> Option<&CodecDescriptor> {
        self.encoders.iter().find(|entry| entry.codec == codec)
    }

    /// 返回指定视频标准下得分最高的解码器候选。
    pub fn best_decoder(&self, codec: VideoCodecKind) -> Option<&CodecDescriptor> {
        self.decoders.iter().find(|entry| entry.codec == codec)
    }

    /// 判断本机是否具备任意硬件视频编码器。
    pub fn has_hardware_encoder(&self) -> bool {
        self.encoders.iter().any(|entry| entry.is_hardware)
    }

    /// 判断本机是否具备任意硬件视频解码器。
    pub fn has_hardware_decoder(&self) -> bool {
        self.decoders.iter().any(|entry| entry.is_hardware)
    }

    /// 返回作为被控端（编码侧）对外声明的协议能力清单，如实反映本机已探测到的真实编码能力（含原生 NVENC 4:4:4 / 10-bit 与系统音频采集就绪度）。
    pub fn host_capabilities(&self) -> CodecCapabilities {
        let mut caps = build_role_capabilities(&self.encoders);
        caps.supports_opus_audio = crate::audio::has_audio_capture_endpoint();
        #[cfg(windows)]
        {
            if self
                .encoders
                .iter()
                .any(|entry| entry.backend == CodecBackendKind::NvencNative)
                && let Some(nv_caps) =
                    crate::codec::win_nvenc_native::probe_native_nvenc_capabilities()
            {
                caps.supports_yuv444 |= nv_caps.h264_yuv444 || nv_caps.hevc_yuv444;
                caps.supports_hdr10 |= nv_caps.hevc_10bit;
            }
            if self
                .encoders
                .iter()
                .any(|entry| entry.is_hardware && entry.codec == VideoCodecKind::Hevc)
            {
                let mf_hevc = crate::codec::win_mf_tuning::probe_hardware_encoder_format_support(
                    VideoCodecKind::Hevc,
                );
                caps.supports_hdr10 |= mf_hevc.supports_p010;
                caps.supports_yuv444 |= mf_hevc.supports_ayuv;
            }
        }
        #[cfg(target_os = "macos")]
        {
            if self.encoders.iter().any(|entry| {
                entry.backend == CodecBackendKind::VideoToolbox
                    && entry.codec == VideoCodecKind::Hevc
            }) {
                caps.supports_hdr10 = true;
            }
        }
        caps
    }

    /// 返回作为主控端（解码侧）对外声明的协议能力清单，仅包含本机真实可解码的视频格式（含 10-bit P010 / 4:4:4 AYUV 实测探测）与音频播放就绪度。
    pub fn viewer_capabilities(&self) -> CodecCapabilities {
        let mut caps = build_role_capabilities(&self.decoders);
        caps.prefers_constrained_baseline =
            best_h264_decoder_requires_constrained_baseline(&self.decoders);
        caps.supports_opus_audio = crate::audio::has_audio_playback_endpoint();
        #[cfg(windows)]
        {
            if self
                .decoders
                .iter()
                .any(|entry| entry.is_hardware && entry.codec == VideoCodecKind::Hevc)
            {
                let hevc_dec = crate::codec::win_mf_tuning::probe_hardware_decoder_format_support(
                    VideoCodecKind::Hevc,
                );
                caps.supports_hdr10 |= hevc_dec.supports_p010;
                caps.supports_yuv444 |= hevc_dec.supports_ayuv;
            }
            if self
                .decoders
                .iter()
                .any(|entry| entry.is_hardware && entry.codec == VideoCodecKind::H264)
            {
                let h264_dec = crate::codec::win_mf_tuning::probe_hardware_decoder_format_support(
                    VideoCodecKind::H264,
                );
                caps.supports_yuv444 |= h264_dec.supports_ayuv;
            }
        }
        #[cfg(target_os = "macos")]
        {
            if self.decoders.iter().any(|entry| {
                entry.backend == CodecBackendKind::VideoToolbox
                    && entry.codec == VideoCodecKind::Hevc
            }) {
                caps.supports_hdr10 = true;
            }
        }
        caps
    }
}

/// 执行本机硬件与软件编解码能力探测，并按优先级降序生成 `CodecProbeReport`。
pub fn probe_local_codecs() -> CodecProbeReport {
    let mut encoders = Vec::new();
    let mut decoders = Vec::new();

    #[cfg(windows)]
    {
        if let Some(nv_caps) = crate::codec::win_nvenc_native::probe_native_nvenc_capabilities() {
            if nv_caps.supports_hevc {
                encoders.push(CodecDescriptor {
                    codec: VideoCodecKind::Hevc,
                    backend: CodecBackendKind::NvencNative,
                    friendly_name: "NVIDIA Native NVENC HEVC (D3D11)".to_owned(),
                    is_hardware: true,
                    score: CodecBackendKind::NvencNative.priority_score(),
                });
            }
            if nv_caps.supports_h264 {
                encoders.push(CodecDescriptor {
                    codec: VideoCodecKind::H264,
                    backend: CodecBackendKind::NvencNative,
                    friendly_name: "NVIDIA Native NVENC H.264 (D3D11)".to_owned(),
                    is_hardware: true,
                    score: CodecBackendKind::NvencNative.priority_score(),
                });
            }
        }
        if let Ok((hw_enc, hw_dec)) = crate::codec::win_mf_common::enumerate_hardware_mfts() {
            encoders.extend(hw_enc);
            decoders.extend(hw_dec);
        }
    }

    #[cfg(target_os = "macos")]
    {
        let vt = crate::codec::mac_vt_ffi::probe_macos_vt_codecs();
        let vt_score = CodecBackendKind::VideoToolbox.priority_score();
        if vt.hevc_encoder {
            encoders.push(CodecDescriptor {
                codec: VideoCodecKind::Hevc,
                backend: CodecBackendKind::VideoToolbox,
                friendly_name: "Apple VideoToolbox HEVC Hardware Encoder".to_owned(),
                is_hardware: true,
                score: vt_score,
            });
        }
        if vt.h264_encoder {
            encoders.push(CodecDescriptor {
                codec: VideoCodecKind::H264,
                backend: CodecBackendKind::VideoToolbox,
                friendly_name: "Apple VideoToolbox H.264 Hardware Encoder".to_owned(),
                is_hardware: true,
                score: vt_score,
            });
        }
        if vt.hevc_decoder {
            decoders.push(CodecDescriptor {
                codec: VideoCodecKind::Hevc,
                backend: CodecBackendKind::VideoToolbox,
                friendly_name: "Apple VideoToolbox HEVC Hardware Decoder".to_owned(),
                is_hardware: true,
                score: vt_score,
            });
        }
        if vt.h264_decoder {
            decoders.push(CodecDescriptor {
                codec: VideoCodecKind::H264,
                backend: CodecBackendKind::VideoToolbox,
                friendly_name: "Apple VideoToolbox H.264 Hardware Decoder".to_owned(),
                is_hardware: true,
                score: vt_score,
            });
        }
    }

    #[cfg(target_os = "linux")]
    {
        // 运行时 dlopen 探测 NVENC/VA-API 与 /dev/dri 权限并记录诊断；
        // 当前 Linux 实际编解码路径走 OpenH264 软编解兜底，不虚报未实现的硬件编解码器，
        // 从而确保 `prefers_constrained_baseline = true` 驱动对端硬编切兼容档位。
        let _linux_diag = crate::codec::linux_probe::probe_linux_hardware_codecs();
    }

    encoders.push(CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::OpenH264Software,
        friendly_name: "OpenH264 Software Encoder".to_owned(),
        is_hardware: false,
        score: CodecBackendKind::OpenH264Software.priority_score(),
    });
    decoders.push(CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::OpenH264Software,
        friendly_name: "OpenH264 Software Decoder".to_owned(),
        is_hardware: false,
        score: CodecBackendKind::OpenH264Software.priority_score(),
    });

    encoders.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.friendly_name.cmp(&b.friendly_name))
    });
    decoders.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.friendly_name.cmp(&b.friendly_name))
    });

    let capabilities = build_capabilities_from_descriptors(&encoders, &decoders);
    let mut report = CodecProbeReport {
        encoders,
        decoders,
        capabilities,
    };
    let host_caps = report.host_capabilities();
    let viewer_caps = report.viewer_capabilities();
    report.capabilities.supports_hdr10 = host_caps.supports_hdr10 && viewer_caps.supports_hdr10;
    report.capabilities.supports_yuv444 = host_caps.supports_yuv444 && viewer_caps.supports_yuv444;
    report.capabilities.supports_opus_audio =
        host_caps.supports_opus_audio && viewer_caps.supports_opus_audio;
    report
}

/// 根据 MFT 友好名称识别硬件厂商并分配优先级后端类型。
pub fn classify_mft_backend(friendly_name: &str) -> CodecBackendKind {
    let lower = friendly_name.to_ascii_lowercase();
    if lower.contains("nvidia") || lower.contains("nvenc") || lower.contains("nvdec") {
        CodecBackendKind::MfNvenc
    } else if lower.contains("amd") || lower.contains("radeon") || lower.contains("amf") {
        CodecBackendKind::MfAmf
    } else if lower.contains("intel") || lower.contains("quicksync") || lower.contains("qsv") {
        CodecBackendKind::MfQsv
    } else {
        CodecBackendKind::MfGenericHardware
    }
}

/// 由编解码探测列表生成双向通用 `CodecCapabilities`：无软兜底的 HEVC 仅在编码与解码**同时可用**时宣告，
/// 彻底避免单边缺失主机在握手阶段选中不可用编码器/解码器导致建链必败。
pub fn build_capabilities_from_descriptors(
    encoders: &[CodecDescriptor],
    decoders: &[CodecDescriptor],
) -> CodecCapabilities {
    let mut supported_codecs = Vec::new();
    let has_hevc_enc = encoders.iter().any(|e| e.codec == VideoCodecKind::Hevc);
    let has_hevc_dec = decoders.iter().any(|d| d.codec == VideoCodecKind::Hevc);
    if has_hevc_enc && has_hevc_dec {
        supported_codecs.push(VideoCodecKind::Hevc);
    }
    supported_codecs.push(VideoCodecKind::H264);

    let has_hw = encoders.iter().any(|e| e.is_hardware) && decoders.iter().any(|d| d.is_hardware);
    CodecCapabilities {
        supported_codecs,
        supports_yuv444: false,
        supports_hdr10: false,
        max_width: if has_hw { 3840 } else { 1920 },
        max_height: if has_hw { 2160 } else { 1080 },
        max_fps: if has_hw { 144 } else { 60 },
        supports_virtual_display: false,
        supports_opus_audio: false,
        prefers_constrained_baseline: best_h264_decoder_requires_constrained_baseline(decoders),
    }
}

/// 判断给定解码器列表中得分最高的 H.264 解码器是否退化为 OpenH264 软件解码（或缺失硬件 H.264 解码）：
/// 若为软件解码则必须置位 `prefers_constrained_baseline = true`，驱动对端硬编切入兼容档位防止花屏。
fn best_h264_decoder_requires_constrained_baseline(decoders: &[CodecDescriptor]) -> bool {
    let best_h264 = decoders
        .iter()
        .filter(|entry| entry.codec == VideoCodecKind::H264)
        .max_by_key(|entry| entry.score);
    match best_h264 {
        Some(desc) => desc.backend == CodecBackendKind::OpenH264Software || !desc.is_hardware,
        None => true,
    }
}

/// 按单一角色（纯编码侧或纯解码侧）的候选列表构造协议能力声明。
fn build_role_capabilities(descriptors: &[CodecDescriptor]) -> CodecCapabilities {
    let mut supported_codecs = Vec::new();
    if descriptors.iter().any(|d| d.codec == VideoCodecKind::Hevc) {
        supported_codecs.push(VideoCodecKind::Hevc);
    }
    supported_codecs.push(VideoCodecKind::H264);
    let has_hw = descriptors.iter().any(|d| d.is_hardware);
    CodecCapabilities {
        supported_codecs,
        supports_yuv444: false,
        supports_hdr10: false,
        max_width: if has_hw { 3840 } else { 1920 },
        max_height: if has_hw { 2160 } else { 1080 },
        max_fps: if has_hw { 144 } else { 60 },
        supports_virtual_display: false,
        supports_opus_audio: false,
        prefers_constrained_baseline: !has_hw,
    }
}
