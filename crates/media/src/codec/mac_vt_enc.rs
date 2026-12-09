//! macOS 原生 VideoToolbox 硬件低延迟视频编码器（H.264 / HEVC）：
//! 严格要求硬件编码（`RequireHardwareAcceleratedVideoEncoder = true`）、零 B 帧实时模式、
//! H.264 禁用 LTR、按架构自动协商低延迟速率控制与回退、H.264 Level 5.2 帧率封顶、
//! 非连续 `CMBlockBufferCreateContiguous` 兼容，以及 `Drop` 严格 `CompleteFrames → Invalidate → CFRelease`。
//!
//! @author kongweiguang

#![cfg(target_os = "macos")]

use std::{
    ffi::c_void,
    ptr,
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{
        CapturedFrame, EncodedPacketMeta, EncoderConfig, H264ProfileHint, VideoEncoder,
    },
};
use nndesk_domain::{ColorDepth, VideoCodecKind};
use tracing::{debug, info, warn};

use crate::codec::{
    annex_b::{ParameterSetCache, append_vt_sample_to_annex_b},
    mac_vt_ffi::{
        CM_TIME_INVALID, CfDictBuilder, CfRef, CfTypeRef, CmBlockBufferRef, CmFormatDescriptionRef,
        CmSampleBufferRef, K_CF_ALLOCATOR_DEFAULT, K_CF_BOOLEAN_FALSE, K_CF_BOOLEAN_TRUE,
        K_CM_SAMPLE_ATTACHMENT_KEY_NOT_SYNC, K_CM_VIDEO_CODEC_TYPE_HEVC,
        K_VT_COMP_PROP_ALLOW_FRAME_REORDERING, K_VT_COMP_PROP_AVERAGE_BIT_RATE,
        K_VT_COMP_PROP_COLOR_PRIMARIES, K_VT_COMP_PROP_ENABLE_LTR,
        K_VT_COMP_PROP_EXPECTED_FRAME_RATE, K_VT_COMP_PROP_MAX_KEY_FRAME_INTERVAL,
        K_VT_COMP_PROP_PROFILE_LEVEL, K_VT_COMP_PROP_REAL_TIME, K_VT_COMP_PROP_TRANSFER_FUNCTION,
        K_VT_COMP_PROP_YCBCR_MATRIX, K_VT_ENC_SPEC_ENABLE_HW, K_VT_ENC_SPEC_ENABLE_LOW_LATENCY,
        K_VT_ENC_SPEC_REQUIRE_HW, K_VT_ENCODE_FRAME_OPTION_FORCE_KEY_FRAME,
        K_VT_ENCODE_INFO_FRAME_DROPPED, K_VT_PROFILE_H264_BASELINE_AUTO,
        K_VT_PROFILE_H264_HIGH_AUTO, K_VT_PROFILE_HEVC_MAIN_AUTO, K_VT_PROFILE_HEVC_MAIN10_AUTO,
        OsStatus, VtCompressionSessionRef, cf_array_get_count, cf_array_get_value_at_index,
        cf_boolean_get_value, cf_dictionary_get_value, cf_release,
        cm_block_buffer_create_contiguous, cm_block_buffer_get_data_pointer,
        cm_format_description_get_media_sub_type, cm_sample_buffer_get_data_buffer,
        cm_sample_buffer_get_format_description, cm_sample_buffer_get_sample_attachments_array,
        cm_time_make, cm_video_format_description_get_h264_parameter_set_at_index,
        cm_video_format_description_get_hevc_parameter_set_at_index,
        create_pixel_buffer_from_frame, vt_codec_type, vt_colorimetry_refs,
        vt_compression_session_complete_frames, vt_compression_session_create,
        vt_compression_session_encode_frame, vt_compression_session_invalidate,
        vt_compression_session_prepare_to_encode_frames, vt_set_data_rate_limit,
        vt_set_i32_property, vt_set_property,
    },
    mac_vt_policy::{
        VtEncodeSeqGate, cap_expected_fps, data_rate_limit_bytes_per_sec, select_vt_colorimetry,
        should_apply_data_rate_limits, should_try_low_latency,
    },
};

/// 单帧编码回调同步等待上限，防止驱动异常导致采集编码线程永久死等。
const VT_ENCODE_TIMEOUT: Duration = Duration::from_secs(1);

/// `VTCompressionSessionRef` RAII 守卫：常规析构严格按 `CompleteFrames → Invalidate → CFRelease`
/// 顺序销毁；当会话因编码超时挂死被废弃时，跳过可能阻塞的 `CompleteFrames` 直接 `Invalidate → CFRelease`。
struct VtCompressionSessionGuard {
    raw: VtCompressionSessionRef,
    skip_complete_on_drop: bool,
}

impl Drop for VtCompressionSessionGuard {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: 严格遵循 Apple VideoToolbox 生命周期规范，先使会话失效停回调，再释放引用。
            unsafe {
                if !self.skip_complete_on_drop {
                    vt_compression_session_complete_frames(self.raw, CM_TIME_INVALID);
                }
                vt_compression_session_invalidate(self.raw);
                cf_release(self.raw as CfTypeRef);
            }
            self.raw = ptr::null_mut();
        }
    }
}

/// 编码输出回调与 `encode()` 调用线程之间的同步状态载体（单帧在途，经 `seq_gate` 严格按序号匹配防迟到串帧）。
struct EncodeCallbackInner {
    seq_gate: VtEncodeSeqGate,
    ready: bool,
    failed: bool,
    error_detail: Option<String>,
    idr_out: bool,
    need_idr: bool,
    annexb: Vec<u8>,
    /// 仅做指针身份比对，绝不解引用：用于感知流中途参数集变化并在下一帧强制输出 IDR。
    last_format_ptr: usize,
}

struct EncodeCallbackState {
    mutex: Mutex<EncodeCallbackInner>,
    cv: Condvar,
}

impl EncodeCallbackState {
    /// 创建单帧在途回调同步状态。
    fn new() -> Self {
        Self {
            mutex: Mutex::new(EncodeCallbackInner {
                seq_gate: VtEncodeSeqGate::new(),
                ready: false,
                failed: false,
                error_detail: None,
                idr_out: false,
                need_idr: false,
                annexb: Vec::with_capacity(256 * 1024),
                last_format_ptr: 0,
            }),
            cv: Condvar::new(),
        }
    }
}

/// macOS VideoToolbox 硬件视频编码器。
/// 字段顺序严格保证 `session` 在 `callback_state` 之前析构（先 `Invalidate` 停回调再释放 `Box`）。
pub struct MacVtEncoder {
    session: Option<VtCompressionSessionGuard>,
    callback_state: Box<EncodeCallbackState>,
    codec: VideoCodecKind,
    config: EncoderConfig,
    low_latency_active: bool,
    constrained_baseline: bool,
    is_hdr10: bool,
    frame_index: u64,
    force_next_keyframe: bool,
    nv12_scratch: Vec<u8>,
    param_cache: ParameterSetCache,
}

// SAFETY: `MacVtEncoder` 仅由单一编码线程独占操作，回调共享状态完全由 `Mutex + Condvar` 保护。
unsafe impl Send for MacVtEncoder {}

impl MacVtEncoder {
    /// 创建并初始化 macOS VideoToolbox 硬件低延迟编码器（支持 H.264 与 HEVC）。
    pub fn new(codec: VideoCodecKind, config: EncoderConfig) -> Result<Self, AppError> {
        if vt_codec_type(codec).is_none() {
            return Err(AppError::Media(format!(
                "macOS VideoToolbox 硬件编码器不支持 {codec:?}"
            )));
        }
        if codec == VideoCodecKind::H264 && config.color_depth == ColorDepth::Bit10 {
            return Err(AppError::Media(
                "macOS VideoToolbox 不支持 10-bit H.264 编码".to_owned(),
            ));
        }
        if config.width == 0 || config.height == 0 {
            return Err(AppError::Media(format!(
                "非法编码分辨率：{}x{}",
                config.width, config.height
            )));
        }

        let mut encoder = Self {
            session: None,
            callback_state: Box::new(EncodeCallbackState::new()),
            codec,
            config,
            low_latency_active: false,
            constrained_baseline: false,
            is_hdr10: false,
            frame_index: 0,
            force_next_keyframe: true,
            nv12_scratch: Vec::new(),
            param_cache: ParameterSetCache::new(),
        };
        encoder.rebuild_session()?;
        Ok(encoder)
    }

    /// 切换 H.264 Profile 兼容提示（对端仅 OpenH264 软解时改用 Baseline 规避 High 8x8 DCT 不兼容）。
    pub fn set_constrained_baseline(&mut self, constrained_baseline: bool) -> Result<(), AppError> {
        if self.codec != VideoCodecKind::H264 || self.constrained_baseline == constrained_baseline {
            return Ok(());
        }
        self.constrained_baseline = constrained_baseline;
        self.rebuild_session()
    }

    /// 返回人类可读的硬件后端展示名称。
    pub fn friendly_name(&self) -> &'static str {
        match self.codec {
            VideoCodecKind::H264 => "Apple VideoToolbox H.264 Hardware Encoder",
            VideoCodecKind::Hevc => "Apple VideoToolbox HEVC Hardware Encoder",
            VideoCodecKind::Av1 => "Apple VideoToolbox AV1",
        }
    }

    /// 返回当前会话是否运行在低延迟速率控制模式下。
    pub fn is_low_latency_active(&self) -> bool {
        self.low_latency_active
    }

    /// 销毁旧会话并按当前 `config` 重建硬件 `VTCompressionSession`。
    fn rebuild_session(&mut self) -> Result<(), AppError> {
        // 先销毁旧会话，触发 `CompleteFrames -> Invalidate -> CFRelease` 确保旧回调完全停止。
        self.session = None;
        self.param_cache.clear();
        self.force_next_keyframe = true;

        {
            let mut guard = match self.callback_state.mutex.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.seq_gate.mark_session_rebuilt();
            guard.ready = false;
            guard.failed = false;
            guard.error_detail = None;
            guard.need_idr = false;
            guard.last_format_ptr = 0;
            guard.annexb.clear();
        }

        let codec_type = vt_codec_type(self.codec).ok_or_else(|| {
            AppError::Media(format!("不支持的 VideoToolbox 编解码器：{:?}", self.codec))
        })?;
        let is_arm64 = cfg!(target_arch = "aarch64");
        let try_ll = should_try_low_latency(self.codec, is_arm64);

        let (session_guard, low_latency) = if try_ll {
            match self.create_raw_session(codec_type, true) {
                Ok(guard) => (guard, true),
                Err(err) => {
                    info!(
                        codec = ?self.codec,
                        "VideoToolbox 低延迟速率控制不可用，自动回退标准速率控制：{err}"
                    );
                    (self.create_raw_session(codec_type, false)?, false)
                }
            }
        } else {
            (self.create_raw_session(codec_type, false)?, false)
        };

        let raw = session_guard.raw;
        self.configure_session_properties(raw, low_latency)?;

        // SAFETY: `raw` 为刚完成属性配置的有效硬件编码会话。
        let prep_status = unsafe { vt_compression_session_prepare_to_encode_frames(raw) };
        if prep_status != 0 {
            warn!(
                codec = ?self.codec,
                status = prep_status,
                "VTCompressionSessionPrepareToEncodeFrames 返回非零状态，继续尝试首帧编码"
            );
        }

        self.session = Some(session_guard);
        self.low_latency_active = low_latency;
        info!(
            codec = ?self.codec,
            width = self.config.width,
            height = self.config.height,
            fps = self.config.target_fps,
            bitrate_kbps = self.config.bitrate_kbps,
            low_latency,
            hdr10 = self.is_hdr10,
            "Apple VideoToolbox 硬件编码器初始化完成"
        );
        Ok(())
    }

    /// 优先以强制硬件加速（`RequireHW`）创建 `VTCompressionSession`，不支持强制模式时回落至 `EnableHW` 与探测 Path B 契约对齐。
    fn create_raw_session(
        &mut self,
        codec_type: u32,
        low_latency: bool,
    ) -> Result<VtCompressionSessionGuard, AppError> {
        let mut last_status: OsStatus = 0;
        for require_hw in [true, false] {
            let mut spec = CfDictBuilder::new(3)?;
            // SAFETY: 只读系统静态字符串常量。
            unsafe {
                spec.set_bool(K_VT_ENC_SPEC_ENABLE_HW, true);
                if require_hw {
                    spec.set_bool(K_VT_ENC_SPEC_REQUIRE_HW, true);
                }
                if low_latency {
                    spec.set_bool(K_VT_ENC_SPEC_ENABLE_LOW_LATENCY, true);
                }
            }

            let refcon = (&raw mut *self.callback_state).cast::<c_void>();
            let mut raw_session: VtCompressionSessionRef = ptr::null_mut();
            // SAFETY: `refcon` 指向 `self.callback_state` 堆稳定地址，且会在 `session` 失效后才释放。
            let status = unsafe {
                vt_compression_session_create(
                    K_CF_ALLOCATOR_DEFAULT,
                    self.config.width as i32,
                    self.config.height as i32,
                    codec_type,
                    spec.as_dict(),
                    ptr::null(),
                    ptr::null(),
                    Some(vt_encode_output_callback),
                    refcon,
                    &mut raw_session,
                )
            };
            if status == 0 && !raw_session.is_null() {
                if !require_hw {
                    warn!(
                        codec = ?self.codec,
                        low_latency,
                        "VideoToolbox 强制硬件规格不可用，已按 EnableHW 策略降级创建编码会话"
                    );
                }
                return Ok(VtCompressionSessionGuard {
                    raw: raw_session,
                    skip_complete_on_drop: false,
                });
            }
            last_status = status;
        }
        Err(AppError::Media(format!(
            "VTCompressionSessionCreate 失败（low_latency={low_latency}）：OSStatus={last_status}"
        )))
    }

    /// 配置实时、零 B 帧、H.264 禁 LTR、ProfileLevel、码率与 VUI 色彩属性。
    fn configure_session_properties(
        &mut self,
        raw: VtCompressionSessionRef,
        low_latency: bool,
    ) -> Result<(), AppError> {
        // SAFETY: 所有 `K_VT_*` / `K_CF_BOOLEAN_*` 均为只读系统框架静态常量。
        unsafe {
            log_if_rejected(
                "RealTime",
                vt_set_property(raw, K_VT_COMP_PROP_REAL_TIME, K_CF_BOOLEAN_TRUE),
            );
            log_if_rejected(
                "AllowFrameReordering",
                vt_set_property(
                    raw,
                    K_VT_COMP_PROP_ALLOW_FRAME_REORDERING,
                    K_CF_BOOLEAN_FALSE,
                ),
            );
            if self.codec == VideoCodecKind::H264 {
                log_if_rejected(
                    "EnableLTR",
                    vt_set_property(raw, K_VT_COMP_PROP_ENABLE_LTR, K_CF_BOOLEAN_FALSE),
                );
            }

            let is_10bit =
                self.codec == VideoCodecKind::Hevc && self.config.color_depth == ColorDepth::Bit10;
            let profile = match self.codec {
                VideoCodecKind::Hevc if is_10bit => K_VT_PROFILE_HEVC_MAIN10_AUTO,
                VideoCodecKind::Hevc => K_VT_PROFILE_HEVC_MAIN_AUTO,
                VideoCodecKind::H264 if self.constrained_baseline => {
                    K_VT_PROFILE_H264_BASELINE_AUTO
                }
                VideoCodecKind::H264 => K_VT_PROFILE_H264_HIGH_AUTO,
                VideoCodecKind::Av1 => {
                    return Err(AppError::Media("VideoToolbox 不支持 AV1 编码".to_owned()));
                }
            };
            let profile_st = vt_set_property(raw, K_VT_COMP_PROP_PROFILE_LEVEL, profile);
            if profile_st != 0 {
                if is_10bit {
                    return Err(AppError::Media(format!(
                        "VideoToolbox 拒绝 HEVC Main10 Profile：OSStatus={profile_st}"
                    )));
                }
                warn!(status = profile_st, "VideoToolbox 拒绝 ProfileLevel 配置");
            }

            self.apply_rate_and_fps(raw, low_latency);

            log_if_rejected(
                "MaxKeyFrameInterval",
                vt_set_i32_property(raw, K_VT_COMP_PROP_MAX_KEY_FRAME_INTERVAL, i32::MAX),
            );

            let colorimetry = select_vt_colorimetry(self.codec, self.config.color_depth);
            self.is_hdr10 = colorimetry.is_hdr10;
            let (primaries, transfer, matrix) = vt_colorimetry_refs(colorimetry);
            log_if_rejected(
                "ColorPrimaries",
                vt_set_property(raw, K_VT_COMP_PROP_COLOR_PRIMARIES, primaries),
            );
            log_if_rejected(
                "TransferFunction",
                vt_set_property(raw, K_VT_COMP_PROP_TRANSFER_FUNCTION, transfer),
            );
            log_if_rejected(
                "YCbCrMatrix",
                vt_set_property(raw, K_VT_COMP_PROP_YCBCR_MATRIX, matrix),
            );
        }
        Ok(())
    }

    /// 设置平均码率、按策略条件设置 `DataRateLimits` 与 Level 5.2 封顶帧率（支持运行期热更新）。
    fn apply_rate_and_fps(&self, raw: VtCompressionSessionRef, low_latency: bool) {
        let bitrate_bps = self
            .config
            .bitrate_kbps
            .max(100)
            .saturating_mul(1000)
            .min(i32::MAX as u32) as i32;
        let expected_fps = cap_expected_fps(
            self.codec,
            self.config.width,
            self.config.height,
            self.config.target_fps.max(1),
        );
        if expected_fps != self.config.target_fps {
            debug!(
                requested = self.config.target_fps,
                capped = expected_fps,
                width = self.config.width,
                height = self.config.height,
                "H.264 ExpectedFrameRate 已按 Level 5.2 MaxMBPS 上限封顶"
            );
        }

        // SAFETY: 系统静态键只读。
        unsafe {
            log_if_rejected(
                "AverageBitRate",
                vt_set_i32_property(raw, K_VT_COMP_PROP_AVERAGE_BIT_RATE, bitrate_bps),
            );
            if should_apply_data_rate_limits(low_latency) {
                log_if_rejected(
                    "DataRateLimits",
                    vt_set_data_rate_limit(
                        raw,
                        data_rate_limit_bytes_per_sec(self.config.bitrate_kbps),
                    ),
                );
            }
            log_if_rejected(
                "ExpectedFrameRate",
                vt_set_i32_property(
                    raw,
                    K_VT_COMP_PROP_EXPECTED_FRAME_RATE,
                    i32::from(expected_fps),
                ),
            );
        }
    }
}

impl VideoEncoder for MacVtEncoder {
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        if cfg.width == 0 || cfg.height == 0 {
            return Err(AppError::Media(format!(
                "非法编码分辨率：{}x{}",
                cfg.width, cfg.height
            )));
        }
        let needs_rebuild = cfg.width != self.config.width
            || cfg.height != self.config.height
            || cfg.color_depth != self.config.color_depth;
        self.config = cfg.clone();

        if needs_rebuild || self.session.is_none() {
            return self.rebuild_session();
        }
        if let Some(session) = &self.session {
            self.apply_rate_and_fps(session.raw, self.low_latency_active);
        }
        Ok(())
    }

    fn set_h264_profile_hint(&mut self, hint: H264ProfileHint) {
        let want_baseline = hint == H264ProfileHint::ConstrainedBaseline;
        if let Err(err) = self.set_constrained_baseline(want_baseline) {
            warn!(?hint, "切换 VideoToolbox H.264 Profile 失败：{err}");
        }
    }

    fn request_keyframe(&mut self) {
        self.force_next_keyframe = true;
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        out.clear();
        if frame.width != self.config.width || frame.height != self.config.height {
            let mut resized = self.config.clone();
            resized.width = frame.width;
            resized.height = frame.height;
            self.reconfigure(&resized)?;
        } else {
            let needs_rebuild = {
                let guard = match self.callback_state.mutex.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard.seq_gate.needs_session_rebuild()
            };
            if needs_rebuild || self.session.is_none() {
                self.rebuild_session()?;
            }
        }

        let start = Instant::now();
        let pixel_buffer =
            create_pixel_buffer_from_frame(frame, self.is_hdr10, &mut self.nv12_scratch)?;

        let mut force_idr = self.force_next_keyframe;
        let encode_seq = {
            let mut guard = match self.callback_state.mutex.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if guard.need_idr {
                force_idr = true;
            }
            guard.ready = false;
            guard.failed = false;
            guard.error_detail = None;
            guard.idr_out = false;
            guard.annexb.clear();
            guard.seq_gate.begin_frame()
        };

        let frame_options = if force_idr {
            let mut dict = CfDictBuilder::new(1)?;
            // SAFETY: 系统静态键常量只读。
            unsafe { dict.set_bool(K_VT_ENCODE_FRAME_OPTION_FORCE_KEY_FRAME, true) };
            Some(dict)
        } else {
            None
        };

        let raw_session = self
            .session
            .as_ref()
            .ok_or_else(|| AppError::Media("VideoToolbox 编码会话尚未初始化".to_owned()))?
            .raw;
        let fps = i32::from(self.config.target_fps.max(1));
        // SAFETY: `cm_time_make` 为纯值构造，`pixel_buffer` 与可选 `frame_options` 在调用期间有效；
        // `encode_seq as *mut c_void` 仅作不透明整数令牌透传给输出回调，绝不解引用。
        let pts = unsafe { cm_time_make(self.frame_index as i64, fps) };
        self.frame_index = self.frame_index.wrapping_add(1);

        let encode_status = unsafe {
            vt_compression_session_encode_frame(
                raw_session,
                pixel_buffer.as_mut_ptr(),
                pts,
                CM_TIME_INVALID,
                frame_options
                    .as_ref()
                    .map_or(ptr::null(), CfDictBuilder::as_dict),
                encode_seq as *mut c_void,
                ptr::null_mut(),
            )
        };
        drop(frame_options);
        drop(pixel_buffer);

        if encode_status != 0 {
            {
                let mut guard = match self.callback_state.mutex.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard.seq_gate.on_timeout();
            }
            if let Some(session) = self.session.as_mut() {
                session.skip_complete_on_drop = true;
            }
            self.session = None;
            return Err(AppError::Media(format!(
                "VTCompressionSessionEncodeFrame 失败：OSStatus={encode_status}"
            )));
        }

        let mut guard = match self.callback_state.mutex.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let wait_result =
            self.callback_state
                .cv
                .wait_timeout_while(guard, VT_ENCODE_TIMEOUT, |st| !st.ready);
        guard = match wait_result {
            Ok((mut g, timeout)) => {
                if timeout.timed_out() && !g.ready {
                    // 作废当前在途序号并标记重建，随后跳过阻塞式 CompleteFrames 直接 Invalidate 旧会话，
                    // 彻底杜绝迟到旧帧回调误唤醒下一帧 encode()。
                    g.seq_gate.on_timeout();
                    drop(g);
                    if let Some(session) = self.session.as_mut() {
                        session.skip_complete_on_drop = true;
                    }
                    self.session = None;
                    warn!(
                        encode_seq,
                        "VideoToolbox 编码输出回调超时（>1s），已作废在途序号并销毁失效会话待下次编码重建"
                    );
                    return Err(AppError::Media(
                        "VideoToolbox 编码输出回调超时（>1s）".to_owned(),
                    ));
                }
                g
            }
            Err(poisoned) => poisoned.into_inner().0,
        };

        if guard.failed {
            let detail = guard
                .error_detail
                .clone()
                .unwrap_or_else(|| "未知 VideoToolbox 编码回调错误".to_owned());
            let should_recreate = detail.contains("-12903");
            if should_recreate {
                guard.seq_gate.on_timeout();
                guard.need_idr = true;
            }
            drop(guard);
            if should_recreate {
                if let Some(session) = self.session.as_mut() {
                    session.skip_complete_on_drop = true;
                }
                self.session = None;
                self.force_next_keyframe = true;
                warn!(
                    "VideoToolbox 异步编码回调命中 kVTInvalidSessionErr (-12903)，已销毁失效会话待下一帧重建"
                );
            }
            return Err(AppError::Media(detail));
        }

        out.extend_from_slice(&guard.annexb);
        let idr_out = guard.idr_out;
        if idr_out {
            guard.need_idr = false;
            self.force_next_keyframe = false;
        }
        drop(guard);

        let summary = self.param_cache.inspect_and_update(self.codec, out);
        self.param_cache
            .ensure_parameter_sets_on_idr(self.codec, summary, out);

        Ok(EncodedPacketMeta {
            is_keyframe: idr_out || summary.has_idr,
            encode_time_us: start.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            is_hdr10: self.is_hdr10,
            is_chroma_444: false,
        })
    }
}

/// VideoToolbox C 编码输出回调：校验单调 `encode_seq` 过滤迟到旧帧，再提取参数集与 AVCC/HVCC 转为 Annex-B。
unsafe extern "C" fn vt_encode_output_callback(
    output_callback_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OsStatus,
    info_flags: u32,
    sample_buffer: CmSampleBufferRef,
) {
    if output_callback_ref_con.is_null() {
        return;
    }
    let callback_seq = source_frame_ref_con as usize;
    // SAFETY: `output_callback_ref_con` 指向 `MacVtEncoder::callback_state`，生命周期严格长于会话。
    let state = unsafe { &*output_callback_ref_con.cast::<EncodeCallbackState>() };
    let mut guard = match state.mutex.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if !guard.seq_gate.accept_callback(callback_seq) {
        debug!(
            callback_seq,
            "丢弃 VideoToolbox 迟到旧帧或不匹配的编码回调，防止误唤醒下一帧"
        );
        return;
    }
    guard.ready = true;
    guard.failed = true;
    guard.annexb.clear();

    let result = process_encoded_sample(status, info_flags, sample_buffer, &mut guard);

    match result {
        Ok(is_sync) => {
            guard.idr_out = is_sync;
            guard.failed = false;
            guard.error_detail = None;
        }
        Err(err) => {
            guard.annexb.clear();
            guard.error_detail = Some(err.to_string());
        }
    }
    drop(guard);
    state.cv.notify_one();
}

/// 校验单个 VideoToolbox 编码回调样本、检测流中途格式变更并将 AVCC/HVCC 转为 Annex-B 写入 `guard.annexb`。
fn process_encoded_sample(
    status: OsStatus,
    info_flags: u32,
    sample_buffer: CmSampleBufferRef,
    guard: &mut EncodeCallbackInner,
) -> Result<bool, AppError> {
    if status != 0 {
        return Err(AppError::Media(format!(
            "VideoToolbox 异步编码回调失败：OSStatus={status}"
        )));
    }
    if (info_flags & K_VT_ENCODE_INFO_FRAME_DROPPED) != 0 || sample_buffer.is_null() {
        return Err(AppError::Media(
            "VideoToolbox 编码器丢弃了当前帧（kVTEncodeInfo_FrameDropped）".to_owned(),
        ));
    }

    let is_sync = is_sample_buffer_sync(sample_buffer);
    // SAFETY: `sample_buffer` 已校验非空，由回调帧上下文保证有效。
    let format = unsafe { cm_sample_buffer_get_format_description(sample_buffer) };
    if format.is_null() {
        return Err(AppError::Media(
            "VideoToolbox 输出 CMSampleBuffer 缺少 CMFormatDescription".to_owned(),
        ));
    }

    let fmt_addr = format as usize;
    if !is_sync && guard.last_format_ptr != 0 && fmt_addr != guard.last_format_ptr {
        guard.need_idr = true;
    }
    guard.last_format_ptr = fmt_addr;

    extract_sample_to_annex_b(sample_buffer, format, is_sync, &mut guard.annexb)?;
    Ok(is_sync)
}

/// 检查 `CMSampleBuffer` 附件中的 `kCMSampleAttachmentKey_NotSync` 判断该帧是否为 IDR 关键帧。
fn is_sample_buffer_sync(sample_buffer: CmSampleBufferRef) -> bool {
    // SAFETY: `sample_buffer` 为回调中有效的 `CMSampleBufferRef`。
    unsafe {
        let attachments = cm_sample_buffer_get_sample_attachments_array(sample_buffer, 0);
        if attachments.is_null() || cf_array_get_count(attachments) <= 0 {
            return true;
        }
        let dict = cf_array_get_value_at_index(attachments, 0);
        if dict.is_null() {
            return true;
        }
        let not_sync = cf_dictionary_get_value(dict, K_CM_SAMPLE_ATTACHMENT_KEY_NOT_SYNC);
        not_sync.is_null() || cf_boolean_get_value(not_sync) == 0
    }
}

/// 从 `CMSampleBuffer` 提取 H.264/HEVC 参数集与（支持非连续 `CMBlockBufferCreateContiguous` 的）
/// AVCC/HVCC 字节流，调用 `append_vt_sample_to_annex_b` 写入标准 Annex-B 帧。
fn extract_sample_to_annex_b(
    sample_buffer: CmSampleBufferRef,
    format: CmFormatDescriptionRef,
    is_idr: bool,
    out: &mut Vec<u8>,
) -> Result<(), AppError> {
    // SAFETY: `format` 与 `sample_buffer` 均已校验非空。
    unsafe {
        let is_hevc =
            cm_format_description_get_media_sub_type(format) == K_CM_VIDEO_CODEC_TYPE_HEVC;
        let mut ps_count: usize = 0;
        let mut nal_len_size: i32 = 4;
        let mut dummy_ptr: *const u8 = ptr::null();
        let mut dummy_size: usize = 0;

        let count_st = if is_hevc {
            cm_video_format_description_get_hevc_parameter_set_at_index(
                format,
                0,
                &mut dummy_ptr,
                &mut dummy_size,
                &mut ps_count,
                &mut nal_len_size,
            )
        } else {
            cm_video_format_description_get_h264_parameter_set_at_index(
                format,
                0,
                &mut dummy_ptr,
                &mut dummy_size,
                &mut ps_count,
                &mut nal_len_size,
            )
        };
        if count_st != 0 {
            return Err(AppError::Media(format!(
                "读取 VideoToolbox 参数集数量失败：OSStatus={count_st}"
            )));
        }

        let mut param_slices: Vec<&[u8]> = Vec::new();
        if is_idr {
            param_slices.reserve(ps_count);
            for idx in 0..ps_count {
                let mut ps_ptr: *const u8 = ptr::null();
                let mut ps_size: usize = 0;
                let ps_st = if is_hevc {
                    cm_video_format_description_get_hevc_parameter_set_at_index(
                        format,
                        idx,
                        &mut ps_ptr,
                        &mut ps_size,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    )
                } else {
                    cm_video_format_description_get_h264_parameter_set_at_index(
                        format,
                        idx,
                        &mut ps_ptr,
                        &mut ps_size,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    )
                };
                if ps_st != 0 || ps_ptr.is_null() || ps_size == 0 {
                    return Err(AppError::Media(format!(
                        "读取 VideoToolbox 第 {idx} 项参数集失败：OSStatus={ps_st}"
                    )));
                }
                param_slices.push(std::slice::from_raw_parts(ps_ptr, ps_size));
            }
        }

        let block = cm_sample_buffer_get_data_buffer(sample_buffer);
        if block.is_null() {
            return Err(AppError::Media(
                "VideoToolbox 输出 CMSampleBuffer 缺少 CMBlockBuffer".to_owned(),
            ));
        }

        let mut data_ptr: *mut u8 = ptr::null_mut();
        let mut contiguous_len: usize = 0;
        let mut total_len: usize = 0;
        let mut contiguous_guard: Option<CfRef> = None;

        let mut st = cm_block_buffer_get_data_pointer(
            block,
            0,
            &mut contiguous_len,
            &mut total_len,
            &mut data_ptr,
        );
        if st != 0 || contiguous_len < total_len || data_ptr.is_null() {
            let mut contiguous_raw: CmBlockBufferRef = ptr::null_mut();
            let cont_st = cm_block_buffer_create_contiguous(
                K_CF_ALLOCATOR_DEFAULT,
                block,
                ptr::null(),
                ptr::null(),
                0,
                0,
                0,
                &mut contiguous_raw,
            );
            if cont_st != 0 || contiguous_raw.is_null() {
                return Err(AppError::Media(format!(
                    "CMBlockBufferCreateContiguous 失败：OSStatus={cont_st}"
                )));
            }
            let guard = CfRef::from_owned(contiguous_raw as CfTypeRef)
                .ok_or_else(|| AppError::Media("连续 CMBlockBuffer 为空".to_owned()))?;
            st = cm_block_buffer_get_data_pointer(
                guard.as_mut_ptr(),
                0,
                &mut contiguous_len,
                &mut total_len,
                &mut data_ptr,
            );
            if st != 0 || contiguous_len < total_len || data_ptr.is_null() {
                return Err(AppError::Media(format!(
                    "读取连续 CMBlockBuffer 数据指针失败：OSStatus={st}"
                )));
            }
            contiguous_guard = Some(guard);
        }

        let avcc_slice = std::slice::from_raw_parts(data_ptr, total_len);
        let nal_len_usize = usize::try_from(nal_len_size)
            .map_err(|_| AppError::Media(format!("非法 NAL 长度字段宽度：{nal_len_size}")))?;
        append_vt_sample_to_annex_b(&param_slices, avcc_slice, nal_len_usize, is_idr, out)?;
        drop(contiguous_guard);
        Ok(())
    }
}

/// 当 VideoToolbox 拒绝某非致命可选属性时打印清晰诊断日志。
fn log_if_rejected(name: &str, status: OsStatus) {
    if status != 0 {
        warn!(property = name, status, "VideoToolbox 拒绝编码属性设置");
    }
}
