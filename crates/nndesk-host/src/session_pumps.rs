//! 无头被控端单会话四平面任务泵（视频发送、光标同步、控制消息、Datagram 输入、Plane 3 批量通道、ABR 与音频）。
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ControlMessage, FileTransferService, HostSessionOrchestrator, HostSessionRecord,
    ShutdownDeadline,
    ports::{
        media::{AudioCapturer, DisplayInfo, EncoderConfig, InputInjector, ScreenCapturer},
        system::ClipboardPort,
        transport::PeerTransport,
    },
};
use nndesk_domain::{AccessMode, SessionId, StreamProfile};
use nndesk_media::{
    CpalAudioCapturer, EncoderFactory, FrameBufferPool, HostMediaConfig, HostMediaRunner,
};
use nndesk_protocol::DatagramPacket;
use nndesk_transport::{AbrController, AbrSample, IrohPeerTransport};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{bulk_handler::spawn_bulk_rx_task, shared_peer::now_unix_us};

/// 允许测试注入观测型屏幕采集器工厂，生产环境默认使用真实 `CaptureFactory`。
pub type CapturerFactoryFn =
    Arc<dyn Fn(u16, FrameBufferPool) -> Result<Box<dyn ScreenCapturer>, AppError> + Send + Sync>;

/// 允许测试注入观测型输入注入器工厂以避免污染宿主机真实键鼠，生产默认使用 `InputInjectorFactory`。
pub type InjectorFactoryFn =
    Arc<dyn Fn(Vec<DisplayInfo>) -> Result<Box<dyn InputInjector>, AppError> + Send + Sync>;

/// 单会话四平面媒体与控制泵共享依赖上下文。
#[derive(Clone)]
pub struct SessionPumpDeps {
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub file_transfer: Arc<FileTransferService>,
    pub clipboard: Option<Arc<dyn ClipboardPort>>,
    pub displays: Vec<DisplayInfo>,
    pub download_dir: PathBuf,
    pub prefer_hardware_encoder: bool,
    pub enable_audio_capture: bool,
    pub capturer_factory: CapturerFactoryFn,
    pub injector_factory: InjectorFactoryFn,
}

/// 单个正在推流的被控端入站会话运行句柄，负责按统一截止时间回收媒体线程、修饰键与后台协程。
pub struct RunningHostSession {
    session_id: SessionId,
    granted_mode: AccessMode,
    cancel: CancellationToken,
    media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    injector: Arc<Mutex<Box<dyn InputInjector>>>,
    tasks: Vec<JoinHandle<()>>,
}

impl RunningHostSession {
    /// 返回该会话的领域 `SessionId`。
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// 克隆该会话的取消令牌，供外层无头宿主服务监听控制流结束并立即回收资源。
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// 判断该会话是否已进入退出/取消状态。
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// 按 `ShutdownDeadline` 优雅停止媒体编码线程、兜底释放所有修饰键并回收后台异步任务。
    pub async fn shutdown(self, deadline: ShutdownDeadline) {
        self.cancel.cancel();
        if self.granted_mode == AccessMode::FullControl {
            let mut inj = self
                .injector
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = inj.release_all_modifiers();
        }
        let runner = self
            .media_runner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(mut runner) = runner {
            let remaining = deadline.remaining();
            let stop_task = tokio::task::spawn_blocking(move || {
                let _ = runner.shutdown(deadline);
            });
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, stop_task).await;
            }
        }
        for mut handle in self.tasks {
            let grace = deadline.remaining().min(Duration::from_millis(250));
            if !grace.is_zero() && tokio::time::timeout(grace, &mut handle).await.is_ok() {
                continue;
            }
            handle.abort();
            let remaining = deadline.remaining();
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, handle).await;
            }
        }
    }
}

/// 为通过鉴权的单条入站连接拉起 `HostMediaRunner` 与 Plane 0/1/2/3 及 ABR/音频泵。
pub async fn spawn_session_pumps(
    deps: &SessionPumpDeps,
    parent_cancel: &CancellationToken,
    record: HostSessionRecord,
    peer: Arc<IrohPeerTransport>,
) -> Result<RunningHostSession, AppError> {
    let session_cancel = parent_cancel.child_token();
    let pool = FrameBufferPool::new(4, 16 * 1024 * 1024);
    let capturer = (deps.capturer_factory)(record.negotiated.display_id, pool.clone())?;
    let enc_cfg = EncoderConfig {
        width: record.negotiated.width,
        height: record.negotiated.height,
        target_fps: record.negotiated.target_fps,
        bitrate_kbps: record.negotiated.initial_bitrate_kbps,
        chroma: record.negotiated.chroma,
        color_depth: record.negotiated.color_depth,
        intra_refresh: true,
    };
    let (_, encoder) = EncoderFactory::create(
        record.negotiated.selected_codec,
        enc_cfg.clone(),
        deps.prefer_hardware_encoder,
    )?;
    let media_config = HostMediaConfig {
        initial_display_id: record.negotiated.display_id,
        target_fps: record.negotiated.target_fps,
        capture_timeout_ms: 16,
        encoded_queue_depth: 4,
        cursor_queue_depth: 16,
    };
    let runner = HostMediaRunner::spawn(capturer, encoder, media_config, Some(pool))?;
    runner.request_idr();
    let encoded_rx = runner.encoded_receiver().clone();
    let cursor_rx = runner.cursor_receiver().clone();
    let media_runner = Arc::new(Mutex::new(Some(runner)));

    let injector = Arc::new(Mutex::new((deps.injector_factory)(deps.displays.clone())?));
    let abr = Arc::new(Mutex::new(AbrController::from_profile(
        &StreamProfile::balanced(),
    )));
    let active_enc_cfg = Arc::new(Mutex::new(enc_cfg));
    let mut tasks = Vec::new();

    // 1. Plane 2 视频发送泵（使用 `is_timeout()` 避免直接依赖 crossbeam-channel）。
    let (video_tx, mut video_rx) = tokio::sync::mpsc::channel(4);
    let bridge_cancel = session_cancel.clone();
    tasks.push(tokio::task::spawn_blocking(move || {
        while !bridge_cancel.is_cancelled() {
            match encoded_rx.recv_timeout(Duration::from_millis(25)) {
                Ok(frame) => {
                    if video_tx.blocking_send(frame).is_err() {
                        break;
                    }
                }
                Err(err) if err.is_timeout() => {}
                Err(_) => break,
            }
        }
    }));
    let peer_video = Arc::clone(&peer);
    let cancel_video = session_cancel.clone();
    tasks.push(tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel_video.cancelled() => break,
                maybe_frame = video_rx.recv() => match maybe_frame {
                    Some(frame) => {
                        if let Err(err) = peer_video.send_video_frame(&frame.header, &frame.payload).await {
                            debug!("无头被控端视频发送流结束：{err}");
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }));

    // 2. 光标增量形状同步泵（Plane 0 可靠流）。
    let peer_cursor = Arc::clone(&peer);
    let cancel_cursor = session_cancel.clone();
    tasks.push(tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(20));
        loop {
            tokio::select! {
                _ = cancel_cursor.cancelled() => break,
                _ = interval.tick() => {
                    while let Ok(cursor) = cursor_rx.try_recv() {
                        if let Some(shape) = cursor.shape_update
                            && peer_cursor.send_control(&ControlMessage::CursorShape(shape)).await.is_err()
                        {
                            return;
                        }
                    }
                }
            }
        }
    }));

    // 3. Plane 0 控制消息接收泵。
    tasks.push(spawn_control_rx_task(ControlRxArgs {
        peer: Arc::clone(&peer),
        orchestrator: Arc::clone(&deps.orchestrator),
        clipboard: deps.clipboard.clone(),
        media_runner: Arc::clone(&media_runner),
        injector: Arc::clone(&injector),
        abr: Arc::clone(&abr),
        active_enc_cfg: Arc::clone(&active_enc_cfg),
        session_id: record.session_id,
        granted_mode: record.granted_mode,
        cancel: session_cancel.clone(),
    }));

    // 4. Plane 1 Datagram 接收泵（高频鼠标移动 + 相对游戏位移 + RTT Pong）。
    tasks.push(spawn_datagram_rx_task(
        Arc::clone(&peer),
        Arc::clone(&injector),
        record.granted_mode,
        session_cancel.clone(),
    ));

    // 5. Plane 3 批量通道接收泵。
    tasks.push(spawn_bulk_rx_task(
        Arc::clone(&peer),
        Arc::clone(&deps.file_transfer),
        deps.download_dir.clone(),
        record.granted_mode,
        session_cancel.clone(),
    ));

    // 6. 250ms ABR 自适应码率调节泵。
    tasks.push(spawn_abr_task(
        Arc::clone(&peer),
        Arc::clone(&media_runner),
        Arc::clone(&abr),
        Arc::clone(&active_enc_cfg),
        session_cancel.clone(),
    ));

    // 7. 可选系统音频环回采集发送泵。
    if record.negotiated.audio_enabled && deps.enable_audio_capture {
        tasks.push(spawn_audio_tx_task(
            Arc::clone(&peer),
            session_cancel.clone(),
        ));
    }

    Ok(RunningHostSession {
        session_id: record.session_id,
        granted_mode: record.granted_mode,
        cancel: session_cancel,
        media_runner,
        injector,
        tasks,
    })
}

/// 生成 Plane 1 Datagram 接收任务，按 `granted_mode` 过滤鼠标输入并响应 RTT Ping。
fn spawn_datagram_rx_task(
    peer: Arc<IrohPeerTransport>,
    injector: Arc<Mutex<Box<dyn InputInjector>>>,
    granted_mode: AccessMode,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let pkt = tokio::select! {
                _ = cancel.cancelled() => break,
                received = peer.recv_datagram() => match received {
                    Ok(Some(pkt)) => pkt,
                    Ok(None) | Err(_) => break,
                }
            };
            match pkt {
                DatagramPacket::MouseMove {
                    display_id,
                    x_norm,
                    y_norm,
                    ..
                } if granted_mode == AccessMode::FullControl => {
                    let mut inj = injector.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = inj.inject_mouse_move(display_id, x_norm, y_norm);
                }
                DatagramPacket::MouseRelative { dx, dy, .. }
                    if granted_mode == AccessMode::FullControl =>
                {
                    let mut inj = injector.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = inj.inject_mouse_relative(dx, dy);
                }
                DatagramPacket::TelemetryPing { seq, client_ts_us } => {
                    let _ = peer
                        .send_datagram(&DatagramPacket::TelemetryPong {
                            seq,
                            client_ts_us,
                            host_rx_us: now_unix_us(),
                        })
                        .await;
                }
                _ => {}
            }
        }
    })
}

/// 生成 250ms 周期的 ABR 码率/帧率自适应调节任务。
fn spawn_abr_task(
    peer: Arc<IrohPeerTransport>,
    media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    abr: Arc<Mutex<AbrController>>,
    active_enc_cfg: Arc<Mutex<EncoderConfig>>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    let stats = peer.stats();
                    let qm = peer.video_queue_metrics();
                    let dropped = qm
                        .dropped_backlog_frames
                        .saturating_add(qm.dropped_expired_frames)
                        .saturating_add(qm.reset_in_flight_streams);
                    let decision = {
                        let mut guard = abr.lock().unwrap_or_else(|p| p.into_inner());
                        guard.observe(&AbrSample {
                            stats,
                            dropped_video_frames: dropped,
                            sampled_at: Instant::now(),
                        })
                    };
                    let maybe_cfg = {
                        let mut cfg = active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner());
                        let diff = cfg.bitrate_kbps.abs_diff(decision.recommended_bitrate_kbps);
                        if diff >= 500 || cfg.target_fps != decision.recommended_fps {
                            cfg.bitrate_kbps = decision.recommended_bitrate_kbps;
                            cfg.target_fps = decision.recommended_fps;
                            Some(cfg.clone())
                        } else {
                            None
                        }
                    };
                    if let Some(new_cfg) = maybe_cfg
                        && let Some(runner) = media_runner
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_ref()
                    {
                        let _ = runner.reconfigure(new_cfg);
                    }
                }
            }
        }
    })
}

/// 生成系统音频环回采集发送任务，退出时取消子令牌并有界回收阻塞采集线程。
fn spawn_audio_tx_task(
    peer_audio: Arc<IrohPeerTransport>,
    session_cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(mut capturer) = CpalAudioCapturer::new_system_loopback() else {
            return;
        };
        let audio_stop = session_cancel.child_token();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let c_audio = audio_stop.clone();
        let cap_handle = tokio::task::spawn_blocking(move || {
            while !c_audio.is_cancelled() {
                match capturer.capture_next(20) {
                    Ok(Some(frame)) => {
                        if tx.blocking_send(frame).is_err() {
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
        });
        loop {
            tokio::select! {
                _ = audio_stop.cancelled() => break,
                maybe = rx.recv() => match maybe {
                    Some(frame) => {
                        let pkt = DatagramPacket::OpusAudio {
                            seq: frame.seq,
                            timestamp_us: frame.timestamp_us,
                            channels: frame.channels,
                            frame_ms: frame.frame_ms,
                            payload: frame.payload,
                        };
                        if peer_audio.send_datagram(&pkt).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
        audio_stop.cancel();
        drop(rx);
        let _ = tokio::time::timeout(Duration::from_millis(500), cap_handle).await;
    })
}

/// Plane 0 控制消息接收任务所需聚合参数。
struct ControlRxArgs {
    peer: Arc<IrohPeerTransport>,
    orchestrator: Arc<HostSessionOrchestrator>,
    clipboard: Option<Arc<dyn ClipboardPort>>,
    media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    injector: Arc<Mutex<Box<dyn InputInjector>>>,
    abr: Arc<Mutex<AbrController>>,
    active_enc_cfg: Arc<Mutex<EncoderConfig>>,
    session_id: SessionId,
    granted_mode: AccessMode,
    cancel: CancellationToken,
}

/// 生成单会话 Plane 0 可靠控制消息接收任务，退出时兜底释放修饰键并触发宿主回收会话。
fn spawn_control_rx_task(args: ControlRxArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut handled_closing = false;
        loop {
            let msg = tokio::select! {
                _ = args.cancel.cancelled() => break,
                received = args.peer.recv_control() => match received {
                    Ok(Some(msg)) => msg,
                    Ok(None) | Err(_) => break,
                }
            };
            match &msg {
                ControlMessage::RequestIdr { .. } => {
                    if let Some(runner) = args
                        .media_runner
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                    {
                        runner.request_idr();
                    }
                }
                ControlMessage::UpdateProfile(profile) if profile.validate().is_ok() => {
                    let next_cfg = {
                        let mut abr_guard = args.abr.lock().unwrap_or_else(|p| p.into_inner());
                        abr_guard.reconfigure_from_profile(profile);
                        let mut cfg = args
                            .active_enc_cfg
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        cfg.target_fps = profile.target_fps;
                        cfg.bitrate_kbps = abr_guard.current_bitrate_kbps();
                        cfg.chroma = profile.chroma;
                        cfg.color_depth = profile.color_depth;
                        cfg.clone()
                    };
                    if let Some(runner) = args
                        .media_runner
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                    {
                        let _ = runner.reconfigure(next_cfg);
                    }
                }
                ControlMessage::SwitchDisplay { display_id } => {
                    if let Some(runner) = args
                        .media_runner
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                    {
                        let _ = runner.switch_display(*display_id);
                    }
                }
                ControlMessage::ClipboardUpdate(payload)
                    if args.granted_mode == AccessMode::FullControl =>
                {
                    if let Some(clip) = &args.clipboard {
                        let _ = clip.write(payload).await;
                    }
                }
                ControlMessage::Ping { seq, client_ts_us } => {
                    let _ = args
                        .peer
                        .send_control(&ControlMessage::Pong {
                            seq: *seq,
                            client_ts_us: *client_ts_us,
                            host_rx_us: now_unix_us(),
                        })
                        .await;
                    continue;
                }
                _ => {}
            }

            let closing = matches!(msg, ControlMessage::SessionClosing { .. });
            let handle_res = {
                let mut inj = args.injector.lock().unwrap_or_else(|p| p.into_inner());
                args.orchestrator
                    .handle_control_message(args.session_id, &msg, &mut **inj)
            };
            if let Err(err) = handle_res {
                debug!(session_id = %args.session_id, "控制消息处理被拒绝或失败：{err}");
            }
            if closing {
                handled_closing = true;
                break;
            }
        }

        if !handled_closing && args.granted_mode == AccessMode::FullControl {
            let mut inj = args.injector.lock().unwrap_or_else(|p| p.into_inner());
            let _ = inj.release_all_modifiers();
        }
        let _ = args
            .orchestrator
            .disconnect_session(
                args.session_id,
                "control channel ended",
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        args.cancel.cancel();
    })
}
