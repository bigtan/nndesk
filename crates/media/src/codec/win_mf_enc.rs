//! Windows 原生 Media Foundation 硬件低延迟视频编码器（H.264 / HEVC）：
//! 支持同步与异步硬件 MFT（NVENC / AMF / QSV）、强制零 B 帧低延迟模式、
//! 即时强制 IDR、动态调整码率、`MF_E_TRANSFORM_STREAM_CHANGE` 处理及参数集随 IDR 输出。
//!
//! @author kongweiguang

use std::{
    mem::ManuallyDrop,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{CapturedFrame, EncodedPacketMeta, EncoderConfig, PixelFormat, VideoEncoder},
};
use nndesk_domain::VideoCodecKind;
use tracing::{debug, warn};
use windows::{
    Win32::Media::MediaFoundation::{
        CODECAPI_AVEncCommonLowLatency, CODECAPI_AVEncCommonMeanBitRate,
        CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
        CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
        IMFSample, IMFTransform, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
        MF_E_TRANSFORM_STREAM_CHANGE, MFT_MESSAGE_COMMAND_FLUSH,
        MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_OUTPUT_DATA_BUFFER, MFVideoFormat_NV12, eAVEncCommonRateControlMode_CBR,
        eAVEncCommonRateControlMode_LowDelayVBR,
    },
    core::Interface,
};

use crate::{
    codec::{
        annex_b::ParameterSetCache,
        probe::CodecBackendKind,
        win_mf_common::{
            ActivatedMftGuard, AsyncMftEvents, MfRuntimeGuard, allocate_output_sample,
            build_video_media_type, codec_to_mf_subtype, create_memory_sample, find_hardware_mfts,
            query_output_stream_requirements, read_encoded_sample_into_vec, unlock_and_query_async,
        },
        win_mf_d3d::{
            MfD3d11Context, codec_api_set_bool, codec_api_set_u32, try_attach_d3d11_manager,
        },
    },
    color::{ColorSpace, I420Layout, Nv12Layout, bgra_to_nv12_into, i420_to_nv12_into},
};

/// 单帧异步硬件编码输入/输出事件等待超时（毫秒），杜绝驱动异常引起无限阻塞。
const ASYNC_ENCODE_EVENT_TIMEOUT_MS: u64 = 400;

/// Windows Media Foundation 硬件视频编码器（支持 NVENC / AMF / QSV 的 H.264 与 HEVC）。
/// 字段声明顺序严格保证析构时先释放事件生成器/编解码器/MFT/D3D11，最后再执行 `MFShutdown`。
pub struct MfHardwareEncoder {
    events: AsyncMftEvents,
    codec_api: Option<ICodecAPI>,
    transform: IMFTransform,
    activate: IMFActivate,
    _d3d11: Option<MfD3d11Context>,
    codec: VideoCodecKind,
    backend: CodecBackendKind,
    friendly_name: String,
    config: EncoderConfig,
    provides_output_samples: bool,
    output_sample_size: u32,
    nv12_scratch: Vec<u8>,
    force_next_keyframe: bool,
    frame_index: u64,
    param_cache: ParameterSetCache,
    _runtime: MfRuntimeGuard,
}

// SAFETY: `MfHardwareEncoder` 仅由单一编码线程独占持有并在多线程 COM 套间初始化。
unsafe impl Send for MfHardwareEncoder {}

impl MfHardwareEncoder {
    /// 按优先顺序尝试激活本机最高分硬件 MFT 编码器并完成超低延迟参数配置。
    pub fn new(codec: VideoCodecKind, config: EncoderConfig) -> Result<Self, AppError> {
        let _probe_rt = MfRuntimeGuard::acquire()?;
        let candidates = find_hardware_mfts(codec, true)?;
        if candidates.is_empty() {
            return Err(AppError::Media(format!(
                "本机未检测到支持 {codec:?} 的 Media Foundation 硬件编码器"
            )));
        }

        let mut last_error = String::new();
        for cand in candidates {
            match Self::activate_candidate(
                cand.activate,
                codec,
                cand.descriptor.backend,
                cand.descriptor.friendly_name,
                config.clone(),
            ) {
                Ok(encoder) => return Ok(encoder),
                Err(err) => {
                    warn!("尝试激活硬件编码器候选失败：{err}");
                    last_error = err.to_string();
                }
            }
        }
        Err(AppError::Media(format!(
            "所有 {codec:?} 硬件编码器候选均初始化失败：{last_error}"
        )))
    }

    /// 返回当前激活硬件编码器所属厂商后端类型。
    pub fn backend(&self) -> CodecBackendKind {
        self.backend
    }

    /// 返回当前硬件 MFT 友好名称。
    pub fn friendly_name(&self) -> &str {
        &self.friendly_name
    }

    /// 激活单个候选 `IMFActivate`，配置低延迟输出/输入媒体类型并启动流式会话（失败自动释放硬件槽位）。
    fn activate_candidate(
        activate: IMFActivate,
        codec: VideoCodecKind,
        backend: CodecBackendKind,
        friendly_name: String,
        config: EncoderConfig,
    ) -> Result<Self, AppError> {
        let runtime = MfRuntimeGuard::acquire()?;
        // SAFETY: 激活 COM 硬件 MFT，并立即交由 `ActivatedMftGuard` 保护防止中途失败泄漏。
        let transform: IMFTransform = unsafe {
            activate.ActivateObject().map_err(|err| {
                AppError::Media(format!("ActivateObject({friendly_name}) 失败：{err}"))
            })?
        };
        let guard = ActivatedMftGuard::new(activate);

        let is_async = unlock_and_query_async(&transform)?;
        let d3d11 = try_attach_d3d11_manager(&transform, backend);
        let codec_api = transform.cast::<ICodecAPI>().ok();

        if let Some(api) = &codec_api {
            apply_low_latency_codec_api(api, &config);
        }
        configure_encoder_types(&transform, codec, &config)?;
        if let Some(api) = &codec_api {
            apply_low_latency_codec_api(api, &config);
        }

        let (provides_output_samples, output_sample_size) =
            query_output_stream_requirements(&transform)?;
        let events = AsyncMftEvents::new(&transform, is_async)?;

        // SAFETY: 通知 MFT 预分配内部资源并启动流。
        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        debug!(
            ?codec,
            ?backend,
            name = %friendly_name,
            is_async,
            d3d11 = d3d11.is_some(),
            "MF 硬件编码器启动完成"
        );

        Ok(Self {
            events,
            codec_api,
            transform,
            activate: guard.into_inner(),
            _d3d11: d3d11,
            codec,
            backend,
            friendly_name,
            config,
            provides_output_samples,
            output_sample_size,
            nv12_scratch: Vec::new(),
            force_next_keyframe: true,
            frame_index: 0,
            param_cache: ParameterSetCache::new(),
            _runtime: runtime,
        })
    }

    /// 将输入帧准备为紧凑 NV12 字节数据（复用内部暂存区，避免每帧分配）。
    fn prepare_nv12(&mut self, frame: &CapturedFrame) -> Result<Nv12Layout, AppError> {
        let layout = Nv12Layout::packed(frame.width, frame.height)?;
        match frame.pixel_format {
            PixelFormat::Bgra8 => {
                bgra_to_nv12_into(
                    &frame.data,
                    frame.stride,
                    layout,
                    ColorSpace::Bt709Limited,
                    &mut self.nv12_scratch,
                )?;
            }
            PixelFormat::Nv12 => {
                if frame.stride == frame.width && frame.data.len() >= layout.total_len {
                    self.nv12_scratch.clear();
                    self.nv12_scratch
                        .extend_from_slice(&frame.data[..layout.total_len]);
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
                    self.nv12_scratch.resize(layout.total_len, 0);
                    let w = frame.width as usize;
                    let h = frame.height as usize;
                    let (src_y, src_uv) = frame.data.split_at(src_layout.y_len);
                    let (dst_y, dst_uv) = self.nv12_scratch.split_at_mut(layout.y_len);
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
                i420_to_nv12_into(&frame.data, src_layout, layout, &mut self.nv12_scratch)?;
            }
            other => {
                return Err(AppError::Media(format!(
                    "MF 硬件编码器暂不支持输入像素格式 {other:?}"
                )));
            }
        }
        Ok(layout)
    }

    /// 推送单个 NV12 `IMFSample` 进入硬件编码器，异步模式下按有界超时等待 `METransformNeedInput`。
    fn feed_input_sample(&mut self, sample: &IMFSample) -> Result<(), AppError> {
        if self.events.is_async() {
            self.events.drain_nonblocking()?;
            let deadline = Instant::now() + Duration::from_millis(ASYNC_ENCODE_EVENT_TIMEOUT_MS);
            while self.events.need_input == 0 {
                if !self.events.wait_for_event_until(deadline)? {
                    break;
                }
            }
            if self.events.need_input == 0 {
                return Err(AppError::Timeout(
                    "异步硬件编码器未在有界时间内发出 METransformNeedInput".to_owned(),
                ));
            }
            self.events.need_input -= 1;
        }

        // SAFETY: `sample` 含完整 NV12 数据，提交到输入流 0。
        let res = unsafe { self.transform.ProcessInput(0, sample, 0) };
        match res {
            Ok(()) => Ok(()),
            Err(err) if err.code() == MF_E_NOTACCEPTING => {
                let mut discard = Vec::new();
                let _ = self.poll_output_once(&mut discard);
                unsafe { self.transform.ProcessInput(0, sample, 0) }
                    .map_err(|e| AppError::Media(format!("MF 编码器 ProcessInput 失败：{e}")))
            }
            Err(err) => Err(AppError::Media(format!(
                "MF 编码器 ProcessInput 失败：{err}"
            ))),
        }
    }

    /// 拉取硬件编码器输出比特流；自动处理 `MF_E_TRANSFORM_STREAM_CHANGE` 与有界异步 `METransformHaveOutput`。
    fn pull_encoded_output(&mut self, out: &mut Vec<u8>) -> Result<(bool, bool), AppError> {
        out.clear();
        if self.events.is_async() {
            let deadline = Instant::now() + Duration::from_millis(ASYNC_ENCODE_EVENT_TIMEOUT_MS);
            self.events.drain_nonblocking()?;
            while self.events.have_output == 0 {
                if !self.events.wait_for_event_until(deadline)? {
                    break;
                }
            }
            if self.events.have_output == 0 {
                return Ok((false, false));
            }
            self.events.have_output -= 1;
        }
        self.poll_output_once(out)
    }

    /// 执行单次 `ProcessOutput`，遇到 `MF_E_TRANSFORM_STREAM_CHANGE` 时自动刷新输出媒体类型并重试。
    fn poll_output_once(&mut self, out: &mut Vec<u8>) -> Result<(bool, bool), AppError> {
        for _ in 0..3 {
            let preallocated = if self.provides_output_samples {
                None
            } else {
                Some(allocate_output_sample(
                    self.output_sample_size.max(512 * 1024),
                )?)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(preallocated),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            // SAFETY: 调用 `ProcessOutput` 后立即将 `ManuallyDrop` 字段移出释放，零 COM 泄漏。
            let res = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
            let _events = unsafe { ManuallyDrop::take(&mut buffers[0].pEvents) };

            match res {
                Ok(()) => {
                    let Some(out_sample) = sample else {
                        return Ok((false, false));
                    };
                    let clean_point = read_encoded_sample_into_vec(&out_sample, out)?;
                    return Ok((true, clean_point));
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    return Ok((false, false));
                }
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    debug!("MF 硬件编码器触发 STREAM_CHANGE，重新协商输出媒体类型");
                    renegotiate_encoder_output_type(&self.transform)?;
                    let (provides, size) = query_output_stream_requirements(&self.transform)?;
                    self.provides_output_samples = provides;
                    self.output_sample_size = size;
                }
                Err(err) => {
                    return Err(AppError::Media(format!(
                        "MF 硬件编码器 ProcessOutput 失败：{err}"
                    )));
                }
            }
        }
        Ok((false, false))
    }
}

impl VideoEncoder for MfHardwareEncoder {
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        let same_geometry = self.config.width == cfg.width
            && self.config.height == cfg.height
            && self.config.target_fps == cfg.target_fps;
        if same_geometry {
            if let Some(api) = &self.codec_api {
                let bps = cfg.bitrate_kbps.saturating_mul(1000).max(256_000);
                let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonMeanBitRate, bps);
            }
            self.config = cfg.clone();
            return Ok(());
        }
        let rebuilt = Self::new(self.codec, cfg.clone())?;
        *self = rebuilt;
        Ok(())
    }

    fn request_keyframe(&mut self) {
        self.force_next_keyframe = true;
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let started = Instant::now();
        if frame.width != self.config.width || frame.height != self.config.height {
            let mut next_cfg = self.config.clone();
            next_cfg.width = frame.width;
            next_cfg.height = frame.height;
            self.reconfigure(&next_cfg)?;
        }

        self.prepare_nv12(frame)?;
        if self.force_next_keyframe {
            if let Some(api) = &self.codec_api {
                let _ = codec_api_set_u32(api, &CODECAPI_AVEncVideoForceKeyFrame, 1);
            }
            self.force_next_keyframe = false;
        }

        let fps = u64::from(self.config.target_fps.max(1));
        let duration_100ns = (10_000_000 / fps) as i64;
        let timestamp_100ns = (self.frame_index as i64).saturating_mul(duration_100ns);
        self.frame_index = self.frame_index.saturating_add(1);

        let sample = create_memory_sample(&self.nv12_scratch, timestamp_100ns, duration_100ns)?;
        self.feed_input_sample(&sample)?;
        let (produced, clean_point) = self.pull_encoded_output(out)?;

        let summary = if produced {
            let s = self.param_cache.inspect_and_update(self.codec, out);
            self.param_cache
                .ensure_parameter_sets_on_idr(self.codec, s, out);
            s
        } else {
            Default::default()
        };
        let is_keyframe = clean_point || summary.has_idr;

        Ok(EncodedPacketMeta {
            is_keyframe,
            encode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

impl Drop for MfHardwareEncoder {
    fn drop(&mut self) {
        // SAFETY: 退出前冲刷并关闭激活对象，确保 GPU 硬件编码会话槽位立即归还。
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}

/// 应用超低延迟与零 B 帧编码参数（容忍个别驱动不支持的可选键）。
fn apply_low_latency_codec_api(api: &ICodecAPI, cfg: &EncoderConfig) {
    let bps = cfg
        .bitrate_kbps
        .saturating_mul(1000)
        .clamp(256_000, 200_000_000);
    let _ = codec_api_set_bool(api, &CODECAPI_AVLowLatencyMode, true);
    let _ = codec_api_set_bool(api, &CODECAPI_AVEncCommonLowLatency, true);
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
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
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonMeanBitRate, bps);
}

/// 按 MF 规范顺序先配置编码器输出类型（H.264/HEVC），再配置 NV12 输入类型。
fn configure_encoder_types(
    transform: &IMFTransform,
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
) -> Result<(), AppError> {
    let subtype = codec_to_mf_subtype(codec)?;
    let fps = u32::from(cfg.target_fps.clamp(1, 240));
    let bps = cfg
        .bitrate_kbps
        .saturating_mul(1000)
        .clamp(256_000, 200_000_000);

    let out_type = build_video_media_type(&subtype, cfg.width, cfg.height, fps, Some(bps))?;
    let in_type = build_video_media_type(&MFVideoFormat_NV12, cfg.width, cfg.height, fps, None)?;
    // SAFETY: 遵循 MF 编码器规范先设输出类型、再设输入 NV12 类型。
    unsafe {
        transform
            .SetOutputType(0, &out_type, 0)
            .map_err(|err| AppError::Media(format!("硬件编码器 SetOutputType 失败：{err}")))?;
        transform
            .SetInputType(0, &in_type, 0)
            .map_err(|err| AppError::Media(format!("硬件编码器 SetInputType(NV12) 失败：{err}")))?;
    }
    Ok(())
}

/// 在编码器触发 `MF_E_TRANSFORM_STREAM_CHANGE` 后重新采纳首个可用输出媒体类型。
fn renegotiate_encoder_output_type(transform: &IMFTransform) -> Result<(), AppError> {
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
