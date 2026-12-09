//! Windows 原生 Media Foundation 硬件低延迟视频解码器（H.264 / HEVC）：
//! 支持同步与异步硬件 MFT、D3D11/CPU 双路径读取（含 `IMF2DBuffer` / `IMFDXGIBuffer` staging 回读）、
//! `MF_E_TRANSFORM_STREAM_CHANGE` 动态分辨率与步长协商，以及 NV12 / 10-bit P010 / 4:4:4 AYUV → BGRA8 转换。
//!
//! @author kongweiguang

use std::{
    mem::ManuallyDrop,
    ptr,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{DecodedFrame, EncodedFrame, PixelFormat, VideoDecoder},
};
use nndesk_domain::VideoCodecKind;
use tracing::{debug, warn};
use windows::{
    Win32::Media::MediaFoundation::{
        CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer, IMFActivate, IMFDXGIBuffer,
        IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MF_E_NOTACCEPTING,
        MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
        MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
        MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
        MFCreateMediaType, MFMediaType_Video, MFT_MESSAGE_COMMAND_FLUSH,
        MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_OUTPUT_DATA_BUFFER, MFVideoArea, MFVideoFormat_AYUV, MFVideoFormat_I420,
        MFVideoFormat_IYUV, MFVideoFormat_NV12, MFVideoFormat_P010, MFVideoInterlace_Progressive,
    },
    core::Interface,
};

use crate::{
    codec::{
        probe::CodecBackendKind,
        win_mf_common::{
            ActivatedMftGuard, AsyncMftEvents, MfRuntimeGuard, allocate_output_sample,
            codec_to_mf_subtype, create_memory_sample, find_hardware_mfts, get_attr_struct,
            get_attr_u32, get_attr_u64, pack_u64, query_output_stream_requirements,
            unlock_and_query_async, unpack_u64,
        },
        win_mf_d3d::{
            DecodedSurfaceLayout, DirectBgraOutputSpec, MfD3d11Context, StagingTextureCache,
            codec_api_set_bool, copy_dxgi_surface_to_scratch, copy_i420_planar_strided,
            copy_packed_rows_strided, copy_semiplanar_strided, try_attach_d3d11_manager,
            try_convert_dxgi_nv12_direct_to_bgra,
        },
    },
    color::{
        AyuvLayout, ColorSpace, I420Layout, Nv12Layout, P010Layout, ayuv_to_bgra_into,
        i420_to_bgra_into, nv12_planes_to_bgra_into_with_scratch, p010_to_bgra_into,
    },
};

/// 单帧异步解码事件等待上限（毫秒），杜绝驱动异常导致永久阻塞。
const ASYNC_DECODE_EVENT_TIMEOUT_MS: u64 = 200;

/// 硬件解码器当前协商落地的输出像素格式。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DecoderPixelFormat {
    Nv12,
    P010,
    Ayuv,
    I420,
}

impl DecoderPixelFormat {
    /// 返回有效像素宽对应的单行字节数。
    const fn row_bytes(self, width: u32) -> u32 {
        match self {
            Self::Nv12 | Self::I420 => width,
            Self::P010 => width.saturating_mul(2),
            Self::Ayuv => width.saturating_mul(4),
        }
    }

    /// 构造对应的紧凑回读表面布局元数据。
    const fn into_surface_layout(self, stride_bytes: u32) -> DecodedSurfaceLayout {
        match self {
            Self::Nv12 => DecodedSurfaceLayout::Nv12 { stride_bytes },
            Self::P010 => DecodedSurfaceLayout::P010 { stride_bytes },
            Self::Ayuv => DecodedSurfaceLayout::Ayuv { stride_bytes },
            Self::I420 => DecodedSurfaceLayout::I420 { stride_bytes },
        }
    }
}

/// 解码输出视频几何与步长参数。
#[derive(Clone, Copy, Debug)]
struct OutputFormatInfo {
    pixel_format: DecoderPixelFormat,
    coded_height: u32,
    display_width: u32,
    display_height: u32,
    stride: u32,
}

/// Windows Media Foundation 硬件视频解码器（H.264 / HEVC）。
/// 字段声明顺序严格保证先释放事件生成器/MFT/激活对象/staging/D3D11，最后再调用 `MFShutdown`。
pub struct MfHardwareDecoder {
    events: AsyncMftEvents,
    transform: IMFTransform,
    activate: IMFActivate,
    staging: StagingTextureCache,
    d3d11: Option<MfD3d11Context>,
    codec: VideoCodecKind,
    backend: CodecBackendKind,
    friendly_name: String,
    provides_output_samples: bool,
    output_sample_size: u32,
    output_format: OutputFormatInfo,
    surface_scratch: Vec<u8>,
    uv_scratch: Vec<u8>,
    p010_u16_scratch: Vec<u16>,
    _runtime: MfRuntimeGuard,
}

// SAFETY: `MfHardwareDecoder` 仅在单一专用解码 OS 线程中独占使用，且 COM/D3D11 已启用多线程保护。
unsafe impl Send for MfHardwareDecoder {}

impl MfHardwareDecoder {
    /// 激活并初始化本机优先级最高的硬件 MFT 解码器（NVDEC / AMF / QSV / D3D11VA 等）。
    pub fn new(codec: VideoCodecKind) -> Result<Self, AppError> {
        let _probe_rt = MfRuntimeGuard::acquire()?;
        let candidates = find_hardware_mfts(codec, false)?;
        if candidates.is_empty() {
            return Err(AppError::Media(format!(
                "本机未检测到支持 {codec:?} 的 Media Foundation 硬件解码器"
            )));
        }

        let mut last_error = String::new();
        for cand in candidates {
            match Self::activate_candidate(
                cand.activate,
                codec,
                cand.descriptor.backend,
                cand.descriptor.friendly_name,
            ) {
                Ok(decoder) => return Ok(decoder),
                Err(err) => {
                    warn!("尝试激活硬件解码器候选失败：{err}");
                    last_error = err.to_string();
                }
            }
        }
        Err(AppError::Media(format!(
            "所有 {codec:?} 硬件解码器候选均初始化失败：{last_error}"
        )))
    }

    /// 返回当前解码器硬件后端标识。
    pub fn backend(&self) -> CodecBackendKind {
        self.backend
    }

    /// 返回当前解码器 MFT 友好名称。
    pub fn friendly_name(&self) -> &str {
        &self.friendly_name
    }

    /// 激活单个候选解码器并配置输入流类型、NV12/P010/AYUV 输出类型与低延迟标记（失败自动释放硬件会话）。
    fn activate_candidate(
        activate: IMFActivate,
        codec: VideoCodecKind,
        backend: CodecBackendKind,
        friendly_name: String,
    ) -> Result<Self, AppError> {
        let runtime = MfRuntimeGuard::acquire()?;
        // SAFETY: 激活硬件解码 MFT，并立即由 `ActivatedMftGuard` 保护防泄漏。
        let transform: IMFTransform = unsafe {
            activate.ActivateObject().map_err(|err| {
                AppError::Media(format!("ActivateObject({friendly_name}) 失败：{err}"))
            })?
        };
        let guard = ActivatedMftGuard::new(activate);

        let is_async = unlock_and_query_async(&transform)?;
        // 在设置媒体类型前通过 MFT 属性显式开启 `MF_LOW_LATENCY = 1`，
        // 关闭 Microsoft H.264/HEVC Decoder MFT 及 IHV D3D11VA 解码器内部 2~4 帧 DPB 重排缓冲（立省 33~66ms）。
        // SAFETY: `transform` 已成功激活，`SetUINT32` 仅写入低延迟布尔标量属性。
        if let Ok(attrs) = unsafe { transform.GetAttributes() } {
            let _ = unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) };
        }
        let d3d11 = try_attach_d3d11_manager(&transform, backend);
        if let Ok(api) = transform.cast::<ICodecAPI>() {
            let _ = codec_api_set_bool(&api, &CODECAPI_AVLowLatencyMode, true);
        }

        configure_decoder_input_type(&transform, codec)?;
        let output_format = select_decoder_output_type(&transform)?;
        let (provides_output_samples, output_sample_size) =
            query_output_stream_requirements(&transform)?;
        let events = AsyncMftEvents::new(&transform, is_async)?;

        // SAFETY: 启动解码流。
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
            pixel_format = ?output_format.pixel_format,
            "MF 硬件解码器启动完成"
        );

        Ok(Self {
            events,
            transform,
            activate: guard.into_inner(),
            staging: StagingTextureCache::new(),
            d3d11,
            codec,
            backend,
            friendly_name,
            provides_output_samples,
            output_sample_size,
            output_format,
            surface_scratch: Vec::new(),
            uv_scratch: Vec::new(),
            p010_u16_scratch: Vec::new(),
            _runtime: runtime,
        })
    }

    /// 送入一帧压缩访问单元；异步 MFT 按有界超时等待 `METransformNeedInput`，永不无限阻塞。
    fn feed_packet(&mut self, packet: &EncodedFrame) -> Result<(), AppError> {
        let timestamp_100ns = (packet.header.capture_timestamp_us as i64).saturating_mul(10);
        let sample = create_memory_sample(&packet.payload, timestamp_100ns, 166_667)?;

        if self.events.is_async() {
            self.events.drain_nonblocking()?;
            let deadline = Instant::now() + Duration::from_millis(ASYNC_DECODE_EVENT_TIMEOUT_MS);
            while self.events.need_input == 0 {
                if !self.events.wait_for_event_until(deadline)? {
                    break;
                }
            }
        }

        // SAFETY: 将编码包样本递交至解码器输入流 0；仅在成功接收后扣减异步 `need_input` 令牌防止计数漂移。
        let res = unsafe { self.transform.ProcessInput(0, &sample, 0) };
        let accepted = match res {
            Ok(()) => Ok(()),
            Err(err) if err.code() == MF_E_NOTACCEPTING => {
                let _ = self.poll_decoded_sample()?;
                unsafe { self.transform.ProcessInput(0, &sample, 0) }
                    .map_err(|e| AppError::Media(format!("MF 解码器 ProcessInput 失败：{e}")))
            }
            Err(err) => Err(AppError::Media(format!(
                "MF 解码器 ProcessInput 失败：{err}"
            ))),
        };
        if accepted.is_ok() && self.events.is_async() {
            self.events.need_input = self.events.need_input.saturating_sub(1);
        }
        accepted
    }

    /// 拉取一个已解码样本，自动处理 `MF_E_TRANSFORM_STREAM_CHANGE` 输出重协商，异步事件等待严格有界。
    fn poll_decoded_sample(&mut self) -> Result<Option<IMFSample>, AppError> {
        if self.events.is_async() {
            self.events.drain_nonblocking()?;
            let deadline = Instant::now() + Duration::from_millis(ASYNC_DECODE_EVENT_TIMEOUT_MS);
            while self.events.have_output == 0 && self.events.need_input == 0 {
                if !self.events.wait_for_event_until(deadline)? {
                    break;
                }
            }
            if self.events.have_output == 0 {
                return Ok(None);
            }
            self.events.have_output -= 1;
        }

        for _ in 0..4 {
            let preallocated = if self.provides_output_samples {
                None
            } else {
                Some(allocate_output_sample(
                    self.output_sample_size.max(1920 * 1080 * 4),
                )?)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(preallocated),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            // SAFETY: 立即接管 `ManuallyDrop` 字段释放 COM 引用。
            let res = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
            let _events = unsafe { ManuallyDrop::take(&mut buffers[0].pEvents) };

            match res {
                Ok(()) => return Ok(sample),
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.output_format = select_decoder_output_type(&self.transform)?;
                    debug!(
                        pixel_format = ?self.output_format.pixel_format,
                        width = self.output_format.display_width,
                        height = self.output_format.display_height,
                        "MF 硬件解码器触发 STREAM_CHANGE，已重新协商输出格式"
                    );
                    let (provides, size) = query_output_stream_requirements(&self.transform)?;
                    self.provides_output_samples = provides;
                    self.output_sample_size = size;
                }
                Err(err) => {
                    return Err(AppError::Media(format!(
                        "MF 硬件解码器 ProcessOutput 失败：{err}"
                    )));
                }
            }
        }
        Ok(None)
    }

    /// 将解码得到的 `IMFSample`（支持 D3D11 `IMFDXGIBuffer` / `IMF2DBuffer` / 线性缓冲，
    /// 涵盖 NV12 / 10-bit P010 / 4:4:4 AYUV）统一转为 BGRA8 `DecodedFrame`；
    /// 优先复用调用方传入的池化 `dst_bgra` 与内部 `uv_scratch`，消除每帧 8~33 MiB 大块分配与对齐 UV 堆分配。
    fn sample_to_bgra_frame(
        &mut self,
        sample: &IMFSample,
        packet: &EncodedFrame,
        started: Instant,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<DecodedFrame, AppError> {
        let fmt = self.output_format;
        let width = fmt.display_width & !1;
        let height = fmt.display_height & !1;
        let coded_h = fmt.coded_height.max(height);
        if width == 0 || height == 0 {
            return Err(AppError::Media(
                "硬件解码器尚未提供有效输出分辨率".to_owned(),
            ));
        }

        // SAFETY: 读取样本首个缓冲。
        let buffer: IMFMediaBuffer = unsafe {
            sample
                .GetBufferByIndex(0)
                .map_err(|err| AppError::Media(format!("获取解码输出缓冲失败：{err}")))?
        };

        let bgra_stride = width * 4;
        let target_len = (bgra_stride as usize) * (height as usize);
        // 首次冷分配走 `vec![0u8; len]` (`alloc_zeroed` / Windows 原生零页)；
        // 稳态直接复用 `ViewerMediaRunner` 池化缓冲，且当 `len == target_len` 时零分配、零 `memset`。
        if dst_bgra.capacity() == 0 {
            *dst_bgra = vec![0u8; target_len];
        } else if dst_bgra.len() != target_len {
            dst_bgra.resize(target_len, 0);
        }

        // 零中转快路径：1080p/2K/4K 对齐 NV12 纹理直接一步 SIMD 转为 BGRA，免除整帧 surface_scratch 读写。
        let direct_converted = if let Ok(dxgi_buf) = buffer.cast::<IMFDXGIBuffer>()
            && let Some(d3d) = self.d3d11.as_ref()
        {
            try_convert_dxgi_nv12_direct_to_bgra(
                d3d,
                &mut self.staging,
                &dxgi_buf,
                DirectBgraOutputSpec {
                    width,
                    height,
                    bgra_stride,
                },
                &mut self.uv_scratch,
                dst_bgra,
            )
            .unwrap_or(false)
        } else {
            false
        };

        if !direct_converted {
            let surface_layout =
                self.extract_surface_from_buffer(&buffer, width, height, coded_h)?;
            match surface_layout {
                DecodedSurfaceLayout::Nv12 { stride_bytes } => {
                    let nv12_layout =
                        Nv12Layout::with_strides(width, height, stride_bytes, stride_bytes)?;
                    let y_plane = &self.surface_scratch[..nv12_layout.y_len];
                    let uv_plane = &self.surface_scratch[nv12_layout.y_len..nv12_layout.total_len];
                    nv12_planes_to_bgra_into_with_scratch(
                        y_plane,
                        uv_plane,
                        nv12_layout,
                        ColorSpace::Bt709Limited,
                        bgra_stride,
                        &mut self.uv_scratch,
                        dst_bgra,
                    )?;
                }
                DecodedSurfaceLayout::P010 { stride_bytes } => {
                    let p010_layout =
                        P010Layout::with_byte_strides(width, height, stride_bytes, stride_bytes)?;
                    p010_to_bgra_into(
                        &self.surface_scratch,
                        p010_layout,
                        ColorSpace::Bt709Limited,
                        bgra_stride,
                        &mut self.p010_u16_scratch,
                        dst_bgra,
                    )?;
                }
                DecodedSurfaceLayout::Ayuv { stride_bytes } => {
                    let ayuv_layout = AyuvLayout::with_stride(width, height, stride_bytes)?;
                    ayuv_to_bgra_into(
                        &self.surface_scratch,
                        ayuv_layout,
                        ColorSpace::Bt709Limited,
                        bgra_stride,
                        dst_bgra,
                    )?;
                }
                DecodedSurfaceLayout::I420 { stride_bytes } => {
                    let i420_layout = I420Layout::with_strides(
                        width,
                        height,
                        stride_bytes,
                        stride_bytes / 2,
                        stride_bytes / 2,
                    )?;
                    i420_to_bgra_into(
                        &self.surface_scratch,
                        i420_layout,
                        ColorSpace::Bt709Limited,
                        bgra_stride,
                        dst_bgra,
                    )?;
                }
            }
        }

        let bgra = std::mem::take(dst_bgra);
        Ok(DecodedFrame {
            frame_seq: packet.header.frame_seq,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            width,
            height,
            stride: bgra_stride,
            pixel_format: PixelFormat::Bgra8,
            data: bgra,
        })
    }

    /// 将解码器输出缓冲（`IMFDXGIBuffer` / `IMF2DBuffer` / 线性缓冲）规范化复制到 `surface_scratch`。
    fn extract_surface_from_buffer(
        &mut self,
        buffer: &IMFMediaBuffer,
        width: u32,
        height: u32,
        coded_h: u32,
    ) -> Result<DecodedSurfaceLayout, AppError> {
        if let Ok(dxgi_buf) = buffer.cast::<IMFDXGIBuffer>()
            && let Some(d3d) = self.d3d11.as_ref()
            && let Ok(layout) = copy_dxgi_surface_to_scratch(
                d3d,
                &mut self.staging,
                &dxgi_buf,
                width,
                height,
                &mut self.surface_scratch,
            )
        {
            return Ok(layout);
        }

        let fmt = self.output_format.pixel_format;
        let row_bytes = fmt.row_bytes(width) as usize;

        if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
            let mut scan0 = ptr::null_mut();
            let mut pitch = 0i32;
            // SAFETY: 配对 `Lock2D` / `Unlock2D`；严格拒绝负 pitch（bottom-up 表面）避免高地址越界 UB。
            if unsafe { buf2d.Lock2D(&mut scan0, &mut pitch) }.is_ok() {
                let res = if !scan0.is_null() && pitch > 0 && (pitch as usize) >= row_bytes {
                    // SAFETY: 已验证 `pitch > 0 && pitch >= row_bytes`，正向步进拷贝完全在 2D 表面界内。
                    unsafe {
                        copy_decoder_surface_bytes(
                            fmt,
                            scan0,
                            pitch as usize,
                            coded_h as usize,
                            row_bytes,
                            height as usize,
                            &mut self.surface_scratch,
                        );
                    }
                    Ok(fmt.into_surface_layout(row_bytes as u32))
                } else {
                    Err(AppError::Media(format!(
                        "IMF2DBuffer::Lock2D 返回不可直接正向读取的步长（null={}, pitch={pitch}, min={row_bytes}）",
                        scan0.is_null()
                    )))
                };
                let _ = unsafe { buf2d.Unlock2D() };
                if res.is_ok() {
                    return res;
                }
            }
        }

        let mut raw_ptr = ptr::null_mut();
        let mut cur_len = 0u32;
        // SAFETY: 锁定并验证长度边界后再拷贝，随后立即解锁。
        unsafe {
            buffer
                .Lock(&mut raw_ptr, None, Some(&mut cur_len))
                .map_err(|err| AppError::Media(format!("IMFMediaBuffer::Lock 失败：{err}")))?;
        }
        let stride = (self.output_format.stride as usize).max(row_bytes);
        let needed = match fmt {
            DecoderPixelFormat::Nv12 | DecoderPixelFormat::P010 => {
                stride.checked_mul(coded_h as usize).and_then(|y| {
                    stride
                        .checked_mul(height as usize / 2)
                        .and_then(|uv| y.checked_add(uv))
                })
            }
            DecoderPixelFormat::I420 => stride.checked_mul(coded_h as usize).and_then(|y| {
                let uv_stride = stride / 2;
                let coded_uv_rows = (coded_h as usize) / 2;
                let active_uv_rows = (height as usize) / 2;
                uv_stride
                    .checked_mul(coded_uv_rows)
                    .and_then(|u_plane| {
                        uv_stride
                            .checked_mul(active_uv_rows)
                            .and_then(|v| u_plane.checked_add(v))
                    })
                    .and_then(|uv| y.checked_add(uv))
            }),
            DecoderPixelFormat::Ayuv => stride.checked_mul(height as usize),
        };
        let result = if !raw_ptr.is_null()
            && let Some(min_bytes) = needed
            && (cur_len as usize) >= min_bytes
        {
            // SAFETY: 已校验 `raw_ptr` 非空且 `cur_len >= min_bytes`。
            unsafe {
                copy_decoder_surface_bytes(
                    fmt,
                    raw_ptr,
                    stride,
                    coded_h as usize,
                    row_bytes,
                    height as usize,
                    &mut self.surface_scratch,
                );
            }
            Ok(fmt.into_surface_layout(row_bytes as u32))
        } else {
            Err(AppError::Media(format!(
                "线性 {fmt:?} 输出长度不足：actual={cur_len}, needed={needed:?}"
            )))
        };
        let _ = unsafe { buffer.Unlock() };
        result
    }
}

/// 按当前解码像素格式将已校验边界的 2D/线性缓冲紧凑拷贝至 `dst_bytes`。
///
/// # Safety
/// 调用方必须确保 `src_base` 非空且可读内存覆盖目标格式所需的全部扫描行。
unsafe fn copy_decoder_surface_bytes(
    fmt: DecoderPixelFormat,
    src_base: *const u8,
    src_stride: usize,
    coded_h: usize,
    row_bytes: usize,
    height: usize,
    dst_bytes: &mut Vec<u8>,
) {
    // SAFETY: 转发至已校验边界的半平面、三平面 I420 或打包行拷贝辅助函数。
    unsafe {
        match fmt {
            DecoderPixelFormat::Nv12 | DecoderPixelFormat::P010 => {
                copy_semiplanar_strided(
                    src_base, src_stride, coded_h, row_bytes, height, dst_bytes,
                );
            }
            DecoderPixelFormat::I420 => {
                copy_i420_planar_strided(
                    src_base, src_stride, coded_h, row_bytes, height, dst_bytes,
                );
            }
            DecoderPixelFormat::Ayuv => {
                copy_packed_rows_strided(src_base, src_stride, row_bytes, height, dst_bytes);
            }
        }
    }
}

impl VideoDecoder for MfHardwareDecoder {
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        let mut bgra = Vec::new();
        self.decode_into(packet, &mut bgra)
    }

    fn decode_into(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<DecodedFrame>, AppError> {
        if packet.payload.is_empty() {
            return Ok(None);
        }
        let started = Instant::now();
        self.feed_packet(packet)?;
        let Some(sample) = self.poll_decoded_sample()? else {
            return Ok(None);
        };
        let frame = self.sample_to_bgra_frame(&sample, packet, started, dst_bgra)?;
        Ok(Some(frame))
    }

    fn flush(&mut self) {
        // SAFETY: 先冲刷解码器并排空冲刷前遗留的旧异步事件，清零计数后再重启流并同步新事件，
        // 避免陈旧 `METransformHaveOutput` 或丢失同步发出的 `METransformNeedInput` 引发计数器失步。
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
        if self.events.is_async() {
            let _ = self.events.drain_nonblocking();
        }
        self.events.need_input = 0;
        self.events.have_output = 0;
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        if self.events.is_async() {
            let _ = self.events.drain_nonblocking();
        }
    }
}

impl Drop for MfHardwareDecoder {
    fn drop(&mut self) {
        // SAFETY: 退出前冲刷并关闭激活对象以立即释放解码器硬件实例。
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}

/// 配置硬件解码器输入压缩媒体类型（H.264 / HEVC）。
fn configure_decoder_input_type(
    transform: &IMFTransform,
    codec: VideoCodecKind,
) -> Result<(), AppError> {
    let subtype = codec_to_mf_subtype(codec)?;
    // SAFETY: 构造输入媒体类型并绑定到流 0。
    unsafe {
        let in_type: IMFMediaType = MFCreateMediaType()
            .map_err(|err| AppError::Media(format!("MFCreateMediaType(dec_in) 失败：{err}")))?;
        in_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|err| AppError::Media(format!("设置解码输入主类型失败：{err}")))?;
        in_type
            .SetGUID(&MF_MT_SUBTYPE, &subtype)
            .map_err(|err| AppError::Media(format!("设置解码输入子类型失败：{err}")))?;
        // Windows 11 HEVCVideoExtension 校验输出类型时要求输入已携带初始分辨率占位，
        // 首帧 SPS/VPS 抵达后会通过 MF_E_TRANSFORM_STREAM_CHANGE 自动更新为真实尺寸。
        let _ = in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(1920, 1080));
        let _ = in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(60, 1));
        let _ = in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1));
        let _ = in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
        transform
            .SetInputType(0, &in_type, 0)
            .map_err(|err| AppError::Media(format!("硬件解码器 SetInputType 失败：{err}")))?;
    }
    Ok(())
}

/// 从解码器可用输出类型列表中按驱动首选顺序优先匹配 `P010` / `AYUV` / `NV12`，
/// 若在虚拟机、无 D3D11VA 或老旧驱动下均不可用，则二次扫描透明回退 `IYUV / I420`。
fn select_decoder_output_type(transform: &IMFTransform) -> Result<OutputFormatInfo, AppError> {
    let mut last_error = String::new();
    // SAFETY: 第一轮仅尝试主流硬件零拷贝格式（P010/AYUV/NV12），第二轮兜底 IYUV/I420 兼容老旧环境。
    unsafe {
        for allow_i420_fallback in [false, true] {
            let mut idx = 0u32;
            loop {
                let Ok(candidate) = transform.GetOutputAvailableType(0, idx) else {
                    break;
                };
                idx += 1;
                let Ok(subtype) = candidate.GetGUID(&MF_MT_SUBTYPE) else {
                    continue;
                };
                let pixel_format = if !allow_i420_fallback {
                    if subtype == MFVideoFormat_P010 {
                        DecoderPixelFormat::P010
                    } else if subtype == MFVideoFormat_AYUV {
                        DecoderPixelFormat::Ayuv
                    } else if subtype == MFVideoFormat_NV12 {
                        DecoderPixelFormat::Nv12
                    } else {
                        continue;
                    }
                } else if subtype == MFVideoFormat_IYUV || subtype == MFVideoFormat_I420 {
                    DecoderPixelFormat::I420
                } else {
                    continue;
                };

                if let Err(err) = transform.SetOutputType(0, &candidate, 0) {
                    last_error = format!("{pixel_format:?}: {err}");
                    continue;
                }
                let active = transform.GetOutputCurrentType(0).unwrap_or(candidate);
                let active_attrs = active.cast().map_err(|err| {
                    AppError::Media(format!("转换输出媒体类型 IMFAttributes 失败：{err}"))
                })?;
                let (coded_width, coded_height) =
                    get_attr_u64(&active_attrs, &MF_MT_FRAME_SIZE).map_or((0, 0), unpack_u64);
                let (display_width, display_height) =
                    get_attr_struct::<MFVideoArea>(&active_attrs, &MF_MT_MINIMUM_DISPLAY_APERTURE)
                        .map_or((coded_width, coded_height), |area| {
                            (
                                (area.Area.cx.max(0) as u32).min(coded_width.max(1)),
                                (area.Area.cy.max(0) as u32).min(coded_height.max(1)),
                            )
                        });
                let min_stride = pixel_format.row_bytes(coded_width);
                let stride = get_attr_u32(&active_attrs, &MF_MT_DEFAULT_STRIDE)
                    .map(|raw| (raw as i32).unsigned_abs())
                    .filter(|&s| s >= min_stride)
                    .unwrap_or(min_stride);
                return Ok(OutputFormatInfo {
                    pixel_format,
                    coded_height,
                    display_width: if display_width == 0 {
                        coded_width
                    } else {
                        display_width
                    },
                    display_height: if display_height == 0 {
                        coded_height
                    } else {
                        display_height
                    },
                    stride,
                });
            }
        }
    }
    Err(AppError::Media(format!(
        "硬件解码器未提供兼容的 NV12 / P010 / AYUV / IYUV 输出媒体类型（{last_error}）"
    )))
}
