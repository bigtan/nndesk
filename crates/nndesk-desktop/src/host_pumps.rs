//! 被控端单会话四平面异步泵（视频发送、光标增量、控制指令、Datagram 输入、批量通道、ABR 与音频）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ControlMessage, HostSessionRecord, ShutdownDeadline,
    ports::{
        media::{AudioCapturer, EncoderConfig, InputInjector},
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

use crate::{
    host_bulk::spawn_bulk_rx_task, host_service::HostRuntimeDeps, shared_peer::now_unix_us,
};

/// 单个正在推流的入站会话后台运行句柄，保证断开、顶替或整机退出时彻底回收媒体线程与全部任务。
pub struct RunningHostSession {
    session_id: SessionId,
    granted_mode: AccessMode,
    cancel: CancellationToken,
    media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    injector: Arc<Mutex<Box<dyn InputInjector>>>,
    tasks: Vec<JoinHandle<()>>,
}

impl RunningHostSession {
    /// 返回该后台媒体会话对应的领域 `SessionId`。
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// 克隆该会话专属取消令牌，供宿主服务监听退出并自动回收资源。
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// 判断该会话是否已进入退出/取消状态。
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// 在给定截止时间内停止该会话的专用媒体线程、兜底释放修饰键并有界回收全部异步与阻塞任务。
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

/// 为通过鉴权的单个入站会话拉起采集编码线程、Plane 0/1/2/3 异步泵与 ABR 自适应调速任务。
pub async fn spawn_session_pumps(
    deps: &HostRuntimeDeps,
    parent_cancel: &CancellationToken,
    record: HostSessionRecord,
    peer: Arc<IrohPeerTransport>,
) -> Result<RunningHostSession, AppError> {
    let session_cancel = parent_cancel.child_token();
    let pool = FrameBufferPool::new(4, 16 * 1024 * 1024);
    let capturer = (deps.capturer_builder)(record.negotiated.display_id, pool.clone())?;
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

    let injector = Arc::new(Mutex::new((deps.injector_builder)(deps.displays.clone())?));
    let abr = Arc::new(Mutex::new(AbrController::from_profile(
        &StreamProfile::balanced(),
    )));
    let active_enc_cfg = Arc::new(Mutex::new(enc_cfg));
    let mut tasks = Vec::new();

    // 1. Plane 2 视频帧发送泵。
    let (video_tx, mut video_rx) = tokio::sync::mpsc::channel(4);
    let video_bridge_cancel = session_cancel.clone();
    tasks.push(tokio::task::spawn_blocking(move || {
        while !video_bridge_cancel.is_cancelled() {
            match encoded_rx.recv_timeout(Duration::from_millis(25)) {
                Ok(frame) => {
                    if video_tx.blocking_send(frame).is_err() {
                        break;
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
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
                            debug!("被控端发送视频帧结束：{err}");
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }));

    // 2. 光标形状增量同步泵（Plane 0 可靠流）。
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
    tasks.push(spawn_control_rx_task(ControlRxContext {
        peer_ctrl: Arc::clone(&peer),
        orchestrator: Arc::clone(&deps.orchestrator),
        clipboard: deps.clipboard.clone(),
        runner_for_ctrl: Arc::clone(&media_runner),
        injector_for_ctrl: Arc::clone(&injector),
        abr_for_ctrl: Arc::clone(&abr),
        cfg_for_ctrl: Arc::clone(&active_enc_cfg),
        session_id: record.session_id,
        granted_mode: record.granted_mode,
        cancel_ctrl: session_cancel.clone(),
    }));

    // 4. Plane 1 Datagram 接收泵（高频鼠标移动 + 相对游戏位移 + RTT Pong）。
    let peer_dgram = Arc::clone(&peer);
    let injector_dgram = Arc::clone(&injector);
    let cancel_dgram = session_cancel.clone();
    let granted_mode = record.granted_mode;
    tasks.push(tokio::spawn(async move {
        loop {
            let pkt = tokio::select! {
                _ = cancel_dgram.cancelled() => break,
                received = peer_dgram.recv_datagram() => match received {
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
                    let mut inj = injector_dgram.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = inj.inject_mouse_move(display_id, x_norm, y_norm);
                }
                DatagramPacket::MouseRelative { dx, dy, .. }
                    if granted_mode == AccessMode::FullControl =>
                {
                    let mut inj = injector_dgram.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = inj.inject_mouse_relative(dx, dy);
                }
                DatagramPacket::TelemetryPing { seq, client_ts_us } => {
                    let _ = peer_dgram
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
    }));

    // 5. Plane 3 批量子流接收泵（强制校验 ViewOnly 门控与安全文件名落盘）。
    tasks.push(spawn_bulk_rx_task(
        Arc::clone(&peer),
        Arc::clone(&deps.file_transfer),
        deps.download_dir.clone(),
        record.granted_mode,
        session_cancel.clone(),
    ));

    // 6. 250ms ABR 自适应码率调节循环。
    let peer_abr = Arc::clone(&peer);
    let runner_abr = Arc::clone(&media_runner);
    let cfg_abr = Arc::clone(&active_enc_cfg);
    let cancel_abr = session_cancel.clone();
    tasks.push(tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        loop {
            tokio::select! {
                _ = cancel_abr.cancelled() => break,
                _ = interval.tick() => {
                    let stats = peer_abr.stats();
                    let qm = peer_abr.video_queue_metrics();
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
                    let maybe_new_cfg = {
                        let mut cfg = cfg_abr.lock().unwrap_or_else(|p| p.into_inner());
                        let diff = cfg.bitrate_kbps.abs_diff(decision.recommended_bitrate_kbps);
                        if diff >= 500 || cfg.target_fps != decision.recommended_fps {
                            cfg.bitrate_kbps = decision.recommended_bitrate_kbps;
                            cfg.target_fps = decision.recommended_fps;
                            Some(cfg.clone())
                        } else {
                            None
                        }
                    };
                    if let Some(new_cfg) = maybe_new_cfg
                        && let Some(runner) = runner_abr
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_ref()
                    {
                        let _ = runner.reconfigure(new_cfg);
                    }
                }
            }
        }
    }));

    // 7. 可选系统音频环回采集发送泵（保留阻塞采集句柄并在退出时有界等待回收）。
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

/// 生成系统音频环回采集与 Plane 1 Datagram 发送任务，退出时取消子令牌并有界回收阻塞采集线程。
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

/// Plane 0 控制流接收泵所需的聚合上下文，保持函数签名清晰紧凑。
struct ControlRxContext {
    peer_ctrl: Arc<IrohPeerTransport>,
    orchestrator: Arc<nndesk_application::HostSessionOrchestrator>,
    clipboard: Option<Arc<dyn nndesk_application::ports::system::ClipboardPort>>,
    runner_for_ctrl: Arc<Mutex<Option<HostMediaRunner>>>,
    injector_for_ctrl: Arc<Mutex<Box<dyn InputInjector>>>,
    abr_for_ctrl: Arc<Mutex<AbrController>>,
    cfg_for_ctrl: Arc<Mutex<EncoderConfig>>,
    session_id: SessionId,
    granted_mode: AccessMode,
    cancel_ctrl: CancellationToken,
}

/// 生成单会话 Plane 0 控制消息接收任务，退出时兜底释放修饰键、清理编排器并触发宿主会话自动回收。
fn spawn_control_rx_task(ctx: ControlRxContext) -> JoinHandle<()> {
    let ControlRxContext {
        peer_ctrl,
        orchestrator,
        clipboard,
        runner_for_ctrl,
        injector_for_ctrl,
        abr_for_ctrl,
        cfg_for_ctrl,
        session_id,
        granted_mode,
        cancel_ctrl,
    } = ctx;
    tokio::spawn(async move {
        let mut handled_closing = false;
        loop {
            let msg = tokio::select! {
                _ = cancel_ctrl.cancelled() => break,
                received = peer_ctrl.recv_control() => match received {
                    Ok(Some(msg)) => msg,
                    Ok(None) | Err(_) => break,
                }
            };
            match &msg {
                ControlMessage::RequestIdr { .. } => {
                    if let Some(runner) = runner_for_ctrl
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                    {
                        runner.request_idr();
                    }
                }
                ControlMessage::UpdateProfile(profile) if profile.validate().is_ok() => {
                    let next_cfg = {
                        let mut abr_guard = abr_for_ctrl.lock().unwrap_or_else(|p| p.into_inner());
                        abr_guard.reconfigure_from_profile(profile);
                        let mut cfg_guard = cfg_for_ctrl.lock().unwrap_or_else(|p| p.into_inner());
                        cfg_guard.target_fps = profile.target_fps;
                        cfg_guard.bitrate_kbps = abr_guard.current_bitrate_kbps();
                        cfg_guard.chroma = profile.chroma;
                        cfg_guard.color_depth = profile.color_depth;
                        cfg_guard.clone()
                    };
                    if let Some(runner) = runner_for_ctrl
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                    {
                        let _ = runner.reconfigure(next_cfg);
                    }
                }
                ControlMessage::SwitchDisplay { display_id } => {
                    if let Some(runner) = runner_for_ctrl
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                    {
                        let _ = runner.switch_display(*display_id);
                    }
                }
                ControlMessage::ClipboardUpdate(payload)
                    if granted_mode == AccessMode::FullControl =>
                {
                    if let Some(clip) = &clipboard {
                        let _ = clip.write(payload).await;
                    }
                }
                ControlMessage::Ping { seq, client_ts_us } => {
                    let _ = peer_ctrl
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
                let mut inj = injector_for_ctrl.lock().unwrap_or_else(|p| p.into_inner());
                orchestrator.handle_control_message(session_id, &msg, &mut **inj)
            };
            if let Err(err) = handle_res {
                debug!(%session_id, "处理控制消息被拒绝或失败：{err}");
            }
            if closing {
                handled_closing = true;
                break;
            }
        }

        if !handled_closing && granted_mode == AccessMode::FullControl {
            let mut inj = injector_for_ctrl.lock().unwrap_or_else(|p| p.into_inner());
            let _ = inj.release_all_modifiers();
        }
        let _ = orchestrator
            .disconnect_session(
                session_id,
                "control channel ended",
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        // 触发外层宿主服务的会话回收监听，立即停止 HostMediaRunner 并释放 GPU 编码槽位与 OS 线程。
        cancel_ctrl.cancel();
    })
}
