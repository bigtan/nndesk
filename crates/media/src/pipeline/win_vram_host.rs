//! Windows 纯显存（VRAM）零拷贝被控端媒体管线运行器：
//! 共享同一 `ID3D11Device` 串联 `DxgiScreenCapturer::capture_gpu_frame` → GPU 色彩转换（`D3D11VideoProcessor` / HLSL AYUV 着色器）
//! → `MfHardwareEncoder` 或 `NvencNativeEncoder`，全程免除 CPU 像素读回；仅在编码器设备指针
//! 实际变化时重绑采集器（纯改码率零抖动），跨适配器或驱动异常时自动无缝回退。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use nndesk_application::{
    AppError,
    ports::media::{
        CursorInfo, EncodedFrame, EncodedPacketMeta, EncoderConfig, ScreenCapturer, VideoEncoder,
    },
};
use nndesk_domain::VideoCodecKind;
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
use tracing::{debug, warn};
use windows::{
    Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D},
    core::Interface,
};

use crate::{
    capture::{win_dxgi::DxgiScreenCapturer, win_dxgi_gpu::GpuCaptureOutcome},
    codec::{win_mf_enc::MfHardwareEncoder, win_nvenc_native::NvencNativeEncoder},
    frame_pool::FrameBufferPool,
    input::CursorStateTracker,
    pipeline::{
        elevate_current_thread_priority,
        host_runner::{
            EncoderPipelineShape, HostMediaConfig, HostMediaRunner, HostPipelineCommand,
            SharedHostCounters, sleep_for_frame_pacing, target_frame_interval,
        },
    },
};

/// 内部统一封装支持 `ID3D11Texture2D` 显存零拷贝输入的 Windows 硬件编码后端。
enum VramEncoderBackend {
    Mf(Box<MfHardwareEncoder>),
    NativeNvenc(Box<NvencNativeEncoder>),
}

impl VramEncoderBackend {
    /// 返回编码标准类型。
    fn kind(&self) -> VideoCodecKind {
        match self {
            Self::Mf(e) => e.kind(),
            Self::NativeNvenc(e) => e.kind(),
        }
    }

    /// 返回当前绑定的 `ID3D11Device`（供同设备 DXGI 采集共享零拷贝）。
    fn d3d11_device(&self) -> Option<&ID3D11Device> {
        match self {
            Self::Mf(e) => e.d3d11_device(),
            Self::NativeNvenc(e) => Some(e.d3d11_device()),
        }
    }

    /// 标记下一帧强制输出 IDR。
    fn request_keyframe(&mut self) {
        match self {
            Self::Mf(e) => e.request_keyframe(),
            Self::NativeNvenc(e) => e.request_keyframe(),
        }
    }

    /// 热重配码率、分辨率或色度/色深参数。
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        match self {
            Self::Mf(e) => e.reconfigure(cfg),
            Self::NativeNvenc(e) => e.reconfigure(cfg),
        }
    }

    /// 直接编码 GPU `ID3D11Texture2D` 纹理。
    fn encode_d3d11_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        capture_timestamp_us: u64,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        match self {
            Self::Mf(e) => e.encode_d3d11_texture(texture, capture_timestamp_us, out),
            Self::NativeNvenc(e) => e.encode_d3d11_texture(texture, capture_timestamp_us, out),
        }
    }
}

impl HostMediaRunner {
    /// 启动基于 Media Foundation 硬件 MFT 的 Windows 纯显存（VRAM）零拷贝采集 + 硬编管线运行器。
    pub fn spawn_vram_zero_copy(
        encoder: MfHardwareEncoder,
        config: HostMediaConfig,
        fallback_pool: FrameBufferPool,
    ) -> Result<Self, AppError> {
        spawn_vram_runner_with_backend(
            VramEncoderBackend::Mf(Box::new(encoder)),
            config,
            fallback_pool,
        )
    }

    /// 启动基于原生 NVIDIA NVENC DirectX 11 的纯显存（VRAM）零拷贝采集 + 硬编管线运行器，
    /// 端到端解锁真 4:4:4（HLSL AYUV 着色器）与 10-bit HDR（P010）零 CPU 读回推流。
    pub fn spawn_native_nvenc_zero_copy(
        encoder: NvencNativeEncoder,
        config: HostMediaConfig,
        fallback_pool: FrameBufferPool,
    ) -> Result<Self, AppError> {
        spawn_vram_runner_with_backend(
            VramEncoderBackend::NativeNvenc(Box::new(encoder)),
            config,
            fallback_pool,
        )
    }
}

/// 统一构建共享 `ID3D11Device` 采集器与高优先级 VRAM 零拷贝被控端媒体线程。
fn spawn_vram_runner_with_backend(
    encoder: VramEncoderBackend,
    config: HostMediaConfig,
    fallback_pool: FrameBufferPool,
) -> Result<HostMediaRunner, AppError> {
    let shared_dev = encoder.d3d11_device().cloned();
    let capturer = DxgiScreenCapturer::new_with_device(
        Some(config.initial_display_id),
        fallback_pool,
        shared_dev,
    )?;
    let (cmd_tx, cmd_rx) = bounded::<HostPipelineCommand>(32);
    let (encoded_tx, encoded_rx) = bounded::<EncodedFrame>(config.encoded_queue_depth.max(1));
    let (cursor_tx, cursor_rx) = bounded::<CursorInfo>(config.cursor_queue_depth.max(1));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let counters = Arc::new(SharedHostCounters::new());

    let stop_for_thread = Arc::clone(&stop_flag);
    let counters_for_thread = Arc::clone(&counters);

    let join_handle = thread::Builder::new()
        .name("nndesk-host-vram".to_owned())
        .spawn(move || {
            elevate_current_thread_priority();
            run_vram_host_loop(VramHostLoopContext {
                capturer,
                encoder,
                config,
                cmd_rx,
                encoded_tx,
                cursor_tx,
                stop_flag: stop_for_thread,
                counters: counters_for_thread,
            });
        })
        .map_err(|err| AppError::Media(format!("启动 VRAM 零拷贝被控端线程失败：{err}")))?;

    Ok(HostMediaRunner::from_worker_parts(
        cmd_tx,
        encoded_rx,
        cursor_rx,
        stop_flag,
        counters,
        join_handle,
    ))
}

/// Windows VRAM 零拷贝媒体线程运行上下文。
struct VramHostLoopContext {
    capturer: DxgiScreenCapturer,
    encoder: VramEncoderBackend,
    config: HostMediaConfig,
    cmd_rx: Receiver<HostPipelineCommand>,
    encoded_tx: Sender<EncodedFrame>,
    cursor_tx: Sender<CursorInfo>,
    stop_flag: Arc<AtomicBool>,
    counters: Arc<SharedHostCounters>,
}

/// 纯显存零拷贝被控端主循环：指令处理 → DXGI GPU 抓取 → `encode_d3d11_texture` → 通道投递。
fn run_vram_host_loop(ctx: VramHostLoopContext) {
    let VramHostLoopContext {
        mut capturer,
        mut encoder,
        config,
        cmd_rx,
        encoded_tx,
        cursor_tx,
        stop_flag,
        counters,
    } = ctx;
    let mut frame_seq = 1u64;
    let mut encoded_scratch = Vec::with_capacity(256 * 1024);
    let mut cursor_tracker = CursorStateTracker::new();
    let mut frame_interval = target_frame_interval(config.target_fps);
    let mut last_pipeline_shape: Option<EncoderPipelineShape> = None;

    while !stop_flag.load(Ordering::Acquire) {
        if drain_vram_commands(
            &cmd_rx,
            &mut capturer,
            &mut encoder,
            &mut frame_interval,
            &mut last_pipeline_shape,
            &mut cursor_tracker,
        ) {
            break;
        }

        let tick_start = Instant::now();
        match capturer.capture_gpu_frame(config.capture_timeout_ms) {
            Ok(GpuCaptureOutcome::Unchanged) => {
                counters.unchanged_polls.fetch_add(1, Ordering::Relaxed);
            }
            Ok(GpuCaptureOutcome::AccessLost) => {
                counters.access_lost_events.fetch_add(1, Ordering::Relaxed);
                encoder.request_keyframe();
                thread::sleep(Duration::from_millis(20));
            }
            Ok(GpuCaptureOutcome::Frame(frame)) => {
                if let Some(cursor) = frame.cursor.clone()
                    && let Some(delta) = cursor_tracker.filter_delta(cursor)
                {
                    let _ = cursor_tx.try_send(delta);
                }
                let prev_dev_raw = device_raw_addr(encoder.d3d11_device());
                let encode_res = encoder.encode_d3d11_texture(
                    &frame.texture,
                    frame.capture_timestamp_us,
                    &mut encoded_scratch,
                );
                // 若桌面分辨率变更导致内部重建编码器并更换了 D3D11 设备，立即安全重绑采集器以保持纯 VRAM 零拷贝。
                sync_capturer_device_if_changed(&mut capturer, &encoder, prev_dev_raw);

                match encode_res {
                    Ok(meta) if !encoded_scratch.is_empty() => {
                        let mut flags = FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT);
                        if meta.is_keyframe {
                            flags = flags.with(FrameFlags::KEY_FRAME);
                            counters.keyframes.fetch_add(1, Ordering::Relaxed);
                        }
                        if meta.is_hdr10 {
                            flags = flags.with(FrameFlags::HDR10);
                        }
                        if meta.is_chroma_444 {
                            flags = flags.with(FrameFlags::CHROMA_444);
                        }
                        let payload = encoded_scratch.clone();
                        let header = VideoFrameHeader::new(
                            frame_seq,
                            frame.capture_timestamp_us,
                            frame.display_id,
                            WireVideoCodec::from_domain(encoder.kind()),
                            flags,
                            payload.len() as u32,
                        );
                        frame_seq = frame_seq.saturating_add(1);
                        counters
                            .last_encode_time_us
                            .store(meta.encode_time_us, Ordering::Relaxed);
                        counters.encoded_frames.fetch_add(1, Ordering::Relaxed);

                        match encoded_tx.try_send(EncodedFrame { header, payload }) {
                            Ok(()) => {}
                            Err(TrySendError::Full(_)) => {
                                counters
                                    .dropped_encoded_packets
                                    .fetch_add(1, Ordering::Relaxed);
                                encoder.request_keyframe();
                            }
                            Err(TrySendError::Disconnected(_)) => {
                                debug!("VRAM 零拷贝编码输出通道已关闭，主动结束媒体线程");
                                break;
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(err) => {
                        warn!("VRAM 零拷贝单帧编码失败：{err}");
                        encoder.request_keyframe();
                    }
                }

                sleep_for_frame_pacing(tick_start, frame_interval, &stop_flag, &cmd_rx);
            }
            Err(err) => {
                warn!("VRAM 零拷贝 DXGI 采集发生错误：{err}");
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

/// 排空 VRAM 运行器控制指令；仅当编码器重建实际更换了 `ID3D11Device` 时才重绑采集器，
/// 纯改码率/帧率热重配零重建采集会话、不强插多余 IDR。
fn drain_vram_commands(
    cmd_rx: &Receiver<HostPipelineCommand>,
    capturer: &mut DxgiScreenCapturer,
    encoder: &mut VramEncoderBackend,
    frame_interval: &mut Duration,
    last_pipeline_shape: &mut Option<EncoderPipelineShape>,
    cursor_tracker: &mut CursorStateTracker,
) -> bool {
    while let Ok(cmd) = cmd_rx.try_recv() {
        match cmd {
            HostPipelineCommand::RequestIdr => encoder.request_keyframe(),
            HostPipelineCommand::Reconfigure(cfg) => {
                *frame_interval = target_frame_interval(cfg.target_fps);
                let next_shape = EncoderPipelineShape::from_config(&cfg);
                let shape_changed = last_pipeline_shape.is_some_and(|prev| prev != next_shape);
                *last_pipeline_shape = Some(next_shape);
                let prev_dev_raw = device_raw_addr(encoder.d3d11_device());
                let mut device_changed = false;
                if let Err(err) = encoder.reconfigure(&cfg) {
                    warn!("VRAM 编码器热重配失败：{err}");
                } else {
                    device_changed = device_raw_addr(encoder.d3d11_device()) != prev_dev_raw;
                    sync_capturer_device_if_changed(capturer, encoder, prev_dev_raw);
                }
                // 仅当结构签名变化或底层 D3D11 设备重建时补发 IDR；ABR 纯调码率/帧率保持平滑 P 帧。
                if shape_changed || device_changed {
                    encoder.request_keyframe();
                }
            }
            HostPipelineCommand::SwitchDisplay(display_id) => {
                if let Err(err) = capturer.select_display(display_id) {
                    warn!("VRAM 采集切换显示器 #{display_id} 失败：{err}");
                } else {
                    cursor_tracker.reset();
                    encoder.request_keyframe();
                }
            }
            HostPipelineCommand::Stop => return true,
        }
    }
    false
}

/// 读取 `Option<&ID3D11Device>` 的原始 COM 接口地址用于判定设备实例是否发生替换。
fn device_raw_addr(device: Option<&ID3D11Device>) -> usize {
    device.map_or(0, |dev| dev.as_raw() as usize)
}

/// 仅当编码器底层 `ID3D11Device` 实际变更时先释放再重绑采集器共享设备，避免无谓重建或双会话并存。
fn sync_capturer_device_if_changed(
    capturer: &mut DxgiScreenCapturer,
    encoder: &VramEncoderBackend,
    prev_dev_raw: usize,
) {
    let current_dev_raw = device_raw_addr(encoder.d3d11_device());
    if current_dev_raw != prev_dev_raw
        && let Err(err) = capturer.rebind_shared_device(encoder.d3d11_device().cloned())
    {
        warn!("编码器设备变更后重绑 DXGI 共享设备失败（将自动回退 SIMD 路径）：{err}");
    }
}
