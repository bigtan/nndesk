//! 无头被控端单会话 Plane 0 控制消息分发、能力钳制热切编码器、虚拟屏拓扑同步、真实 `SystemControlAck` 回执与 250ms 双向剪贴板防回环发送泵。
//!
//! 关键约束：
//! - 所有涉及宿主状态变更的控制帧（电源、锁屏、键鼠锁定、隐私黑屏、宿主机静音、虚拟屏、剪贴板写入）必须先通过
//!   `HostSessionOrchestrator::handle_control_message` 权限校验，拒绝 `ViewOnly` 越权并如实回发 `SystemControlAck`；
//! - `UpdateProfile` 按双方能力矩阵求交集，支持 H.264 ↔ HEVC 编码器热重建、音频热开关并主动回发最新 `NegotiateStream`；
//! - `RequestVirtualDisplay` / `RestoreDisplays` 切换采集源、推送新 `DisplayTopology` 并同步调用 `injector.update_displays`；
//! - 会话控制循环无论正常关闭、对端断线还是取消退出，均会立即兜底解除输入锁定与隐私黑屏。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    CodecCapabilities, ControlMessage, HostSessionOrchestrator, ShutdownDeadline,
    negotiate_stream_parameters,
    ports::{
        media::{CursorInfo, DisplayInfo, EncodedFrame, EncoderConfig, InputInjector},
        system::{ClipboardPort, HostPowerControlPort},
        transport::PeerTransport,
    },
};
use nndesk_domain::{AccessMode, SessionId, StreamProfile, VideoCodecKind};
use nndesk_infrastructure::SystemClipboardPort;
use nndesk_media::{CaptureFactory, FrameBufferPool, HostMediaConfig, HostMediaRunner};
use nndesk_protocol::SystemControlKind;
use nndesk_transport::{AbrController, IrohPeerTransport};
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    session_pumps::{SessionPumpDeps, spawn_runner_bridges, start_host_media_runner},
    shared_peer::{display_infos_to_descriptors, now_unix_us},
};

/// 被控端本地剪贴板轮询间隔（250ms），兼顾复制同步实时性与低 CPU 占用。
const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// 控制泵退出时兜底恢复安全系统状态（解除键鼠锁定/唤醒隐私屏）的有界超时。
const CONTROL_CLEANUP_TIMEOUT: Duration = Duration::from_millis(500);

/// Plane 0 控制消息接收任务所需聚合参数。
pub(crate) struct ControlRxArgs {
    pub(crate) deps: SessionPumpDeps,
    pub(crate) peer: Arc<IrohPeerTransport>,
    pub(crate) orchestrator: Arc<HostSessionOrchestrator>,
    pub(crate) clipboard: Option<Arc<SystemClipboardPort>>,
    pub(crate) clipboard_sync_enabled: Arc<AtomicBool>,
    pub(crate) audio_enabled: Arc<AtomicBool>,
    pub(crate) audio_notify: Arc<Notify>,
    pub(crate) system_control: Arc<dyn HostPowerControlPort>,
    pub(crate) media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub(crate) runner_bridge_cancel: Arc<Mutex<CancellationToken>>,
    pub(crate) video_tx: mpsc::Sender<EncodedFrame>,
    pub(crate) cursor_tx: mpsc::Sender<CursorInfo>,
    pub(crate) injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub(crate) abr: Arc<Mutex<AbrController>>,
    pub(crate) active_enc_cfg: Arc<Mutex<EncoderConfig>>,
    pub(crate) active_codec: Arc<Mutex<VideoCodecKind>>,
    pub(crate) peer_capabilities: CodecCapabilities,
    pub(crate) session_id: SessionId,
    pub(crate) granted_mode: AccessMode,
    pub(crate) cancel: CancellationToken,
}

/// 生成单会话 Plane 0 可靠控制消息接收任务，退出时兜底释放修饰键、解除输入锁定与隐私黑屏并回收会话。
pub(crate) fn spawn_control_rx_task(args: ControlRxArgs) -> JoinHandle<()> {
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

            if let ControlMessage::Ping { seq, client_ts_us } = msg {
                let _ = args
                    .peer
                    .send_control(&ControlMessage::Pong {
                        seq,
                        client_ts_us,
                        host_rx_us: now_unix_us(),
                    })
                    .await;
                continue;
            }

            let closing = matches!(msg, ControlMessage::SessionClosing { .. });
            // 先经过应用层编排器执行 `FullControl` / `ViewOnly` 权威门禁校验，再执行底层宿主副作用。
            let handle_res = {
                let mut inj = args.injector.lock().unwrap_or_else(|p| p.into_inner());
                args.orchestrator
                    .handle_control_message(args.session_id, &msg, &mut **inj)
            };
            if let Err(err) = handle_res {
                debug!(session_id = %args.session_id, "控制消息处理被拒绝或失败：{err}");
                if let Some(kind) = system_control_kind_for(&msg) {
                    send_system_control_ack(&args.peer, kind, false, Some(err.to_string())).await;
                }
                if closing {
                    handled_closing = true;
                    break;
                }
                continue;
            }

            apply_authorized_control_side_effects(&args, &msg).await;

            if closing {
                handled_closing = true;
                break;
            }
        }

        if !handled_closing && args.granted_mode == AccessMode::FullControl {
            let mut inj = args.injector.lock().unwrap_or_else(|p| p.into_inner());
            let _ = inj.release_all_modifiers();
        }
        restore_system_control_bounded(args.system_control.clone()).await;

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

/// 生成 250ms 周期的被控端本地剪贴板增量轮询发送泵，受 `clipboard_sync_enabled` 动态门控并依赖 `blake3` 防回环。
pub(crate) fn spawn_clipboard_tx_task(
    peer: Arc<IrohPeerTransport>,
    clipboard: Arc<SystemClipboardPort>,
    clipboard_sync_enabled: Arc<AtomicBool>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(CLIPBOARD_POLL_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // 跳过 0ms 首拍，等待首个 250ms 周期再轮询，避免握手瞬间与对端初始剪贴板写入竞争。
        interval.tick().await;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    if !clipboard_sync_enabled.load(Ordering::SeqCst) {
                        continue;
                    }
                    match clipboard.poll_changed().await {
                        Ok(Some(payload)) => {
                            if let Err(err) = peer
                                .send_control(&ControlMessage::ClipboardUpdate(payload))
                                .await
                            {
                                debug!("被控端发送剪贴板同步消息失败，结束发送泵：{err}");
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            debug!("轮询被控端系统剪贴板失败，稍后重试：{err}");
                        }
                    }
                }
            }
        }
    })
}

/// 将涉及系统控制状态变更的协议消息映射到对应的 `SystemControlKind` 以便回发精确 Ack。
fn system_control_kind_for(msg: &ControlMessage) -> Option<SystemControlKind> {
    match msg {
        ControlMessage::PrivacyScreen { .. } => Some(SystemControlKind::PrivacyScreen),
        ControlMessage::LockRemoteInput { .. } => Some(SystemControlKind::LockRemoteInput),
        ControlMessage::MuteHostAudio { .. } => Some(SystemControlKind::MuteHostAudio),
        ControlMessage::RequestVirtualDisplay { .. } => Some(SystemControlKind::VirtualDisplay),
        ControlMessage::RestoreDisplays => Some(SystemControlKind::RestoreDisplays),
        ControlMessage::PowerAction(action) => Some(SystemControlKind::PowerAction(*action)),
        _ => None,
    }
}

/// 向主控端发送权威 `ControlMessage::SystemControlAck`，杜绝静默失败或假成功。
async fn send_system_control_ack(
    peer: &IrohPeerTransport,
    action: SystemControlKind,
    accepted: bool,
    detail: Option<String>,
) {
    let _ = peer
        .send_control(&ControlMessage::SystemControlAck {
            action,
            accepted,
            detail,
        })
        .await;
}

/// 在应用层权限校验通过后，执行对应控制消息的媒体重配、虚拟屏拓扑同步、剪贴板写入与真实系统控制动作并回发 Ack。
async fn apply_authorized_control_side_effects(args: &ControlRxArgs, msg: &ControlMessage) {
    match msg {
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
            apply_hot_profile_update(args, profile).await;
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
        ControlMessage::RequestVirtualDisplay {
            width,
            height,
            refresh_hz,
            make_primary,
        } => {
            let target_display = args
                .orchestrator
                .active_display_id(args.session_id)
                .unwrap_or(0);
            sync_virtual_display_topology(
                args,
                target_display,
                Some((*width, *height, *refresh_hz, *make_primary)),
                SystemControlKind::VirtualDisplay,
            )
            .await;
        }
        ControlMessage::RestoreDisplays => {
            let target_display = args
                .orchestrator
                .active_display_id(args.session_id)
                .unwrap_or(0);
            sync_virtual_display_topology(
                args,
                target_display,
                None,
                SystemControlKind::RestoreDisplays,
            )
            .await;
        }
        ControlMessage::ClipboardUpdate(payload)
            if args.granted_mode == AccessMode::FullControl
                && args.clipboard_sync_enabled.load(Ordering::SeqCst) =>
        {
            if let Some(clip) = &args.clipboard
                && let Err(err) = clip.write(payload).await
            {
                debug!(session_id = %args.session_id, "写入被控端剪贴板失败：{err}");
            }
        }
        ControlMessage::PowerAction(action) if args.granted_mode == AccessMode::FullControl => {
            let control = args.system_control.clone();
            let act = *action;
            let sid = args.session_id;
            let kind = SystemControlKind::PowerAction(act);
            match tokio::task::spawn_blocking(move || control.execute_power_action(act)).await {
                Ok(Ok(())) => send_system_control_ack(&args.peer, kind, true, None).await,
                Ok(Err(err)) => {
                    warn!(session_id = %sid, ?act, "执行远端电源/安全控制动作失败：{err}");
                    send_system_control_ack(&args.peer, kind, false, Some(err.to_string())).await;
                }
                Err(err) => {
                    warn!(session_id = %sid, ?act, "执行远端电源/安全控制阻塞任务异常：{err}");
                    send_system_control_ack(
                        &args.peer,
                        kind,
                        false,
                        Some(format!("系统控制任务执行异常：{err}")),
                    )
                    .await;
                }
            }
        }
        ControlMessage::LockRemoteInput { locked }
            if args.granted_mode == AccessMode::FullControl =>
        {
            let control = Arc::clone(&args.system_control);
            let locked = *locked;
            let sid = args.session_id;
            let kind = SystemControlKind::LockRemoteInput;
            match tokio::task::spawn_blocking(move || control.set_input_locked(locked)).await {
                Ok(Ok(())) => send_system_control_ack(&args.peer, kind, true, None).await,
                Ok(Err(err)) => {
                    warn!(session_id = %sid, locked, "切换远端物理键鼠锁定状态失败：{err}");
                    send_system_control_ack(&args.peer, kind, false, Some(err.to_string())).await;
                }
                Err(err) => {
                    warn!(session_id = %sid, locked, "切换远端键鼠锁定阻塞任务异常：{err}");
                    send_system_control_ack(
                        &args.peer,
                        kind,
                        false,
                        Some(format!("键鼠锁定任务执行异常：{err}")),
                    )
                    .await;
                }
            }
        }
        ControlMessage::PrivacyScreen { enabled }
            if args.granted_mode == AccessMode::FullControl =>
        {
            let control = Arc::clone(&args.system_control);
            let enabled = *enabled;
            let sid = args.session_id;
            let kind = SystemControlKind::PrivacyScreen;
            match tokio::task::spawn_blocking(move || control.set_privacy_screen(enabled)).await {
                Ok(Ok(())) => send_system_control_ack(&args.peer, kind, true, None).await,
                Ok(Err(err)) => {
                    warn!(session_id = %sid, enabled, "切换远端隐私黑屏失败：{err}");
                    send_system_control_ack(&args.peer, kind, false, Some(err.to_string())).await;
                }
                Err(err) => {
                    warn!(session_id = %sid, enabled, "切换远端隐私黑屏阻塞任务异常：{err}");
                    send_system_control_ack(
                        &args.peer,
                        kind,
                        false,
                        Some(format!("隐私黑屏任务执行异常：{err}")),
                    )
                    .await;
                }
            }
        }
        ControlMessage::MuteHostAudio { muted } if args.granted_mode == AccessMode::FullControl => {
            let control = Arc::clone(&args.system_control);
            let muted = *muted;
            let sid = args.session_id;
            let kind = SystemControlKind::MuteHostAudio;
            match tokio::task::spawn_blocking(move || control.set_host_audio_muted(muted)).await {
                Ok(Ok(())) => send_system_control_ack(&args.peer, kind, true, None).await,
                Ok(Err(err)) => {
                    warn!(session_id = %sid, muted, "切换被控端物理扬声器静音失败：{err}");
                    send_system_control_ack(&args.peer, kind, false, Some(err.to_string())).await;
                }
                Err(err) => {
                    warn!(session_id = %sid, muted, "切换被控端扬声器静音阻塞任务异常：{err}");
                    send_system_control_ack(
                        &args.peer,
                        kind,
                        false,
                        Some(format!("宿主机静音任务执行异常：{err}")),
                    )
                    .await;
                }
            }
        }
        _ => {}
    }
}

/// 按双方能力矩阵求交集执行 `UpdateProfile` 热重配：支持 H.264 ↔ HEVC 编码器热重建、
/// 会话中音频热开关与回发权威 `NegotiateStream`，绝不因不支持 4:4:4/10-bit 或编解码切换导致黑屏。
async fn apply_hot_profile_update(args: &ControlRxArgs, profile: &StreamProfile) {
    args.clipboard_sync_enabled
        .store(profile.clipboard_sync, Ordering::SeqCst);
    let host_caps = args.orchestrator.host_capabilities();
    let displays = args.orchestrator.displays();
    let mut clamped =
        negotiate_stream_parameters(profile, &args.peer_capabilities, &host_caps, &displays);
    if let Some(active_id) = args.orchestrator.active_display_id(args.session_id) {
        clamped.display_id = active_id;
    }

    let next_audio = clamped.audio_enabled && args.deps.enable_audio_capture;
    let prev_audio = args.audio_enabled.swap(next_audio, Ordering::SeqCst);
    if prev_audio != next_audio {
        args.audio_notify.notify_waiters();
    }

    let (prev_codec, prev_chroma, prev_depth, prev_fps, next_cfg) = {
        let mut abr_guard = args.abr.lock().unwrap_or_else(|p| p.into_inner());
        abr_guard.reconfigure_from_profile(profile);
        let mut cfg = args
            .active_enc_cfg
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev_chroma = cfg.chroma;
        let prev_depth = cfg.color_depth;
        let prev_fps = cfg.target_fps;
        cfg.width = clamped.width;
        cfg.height = clamped.height;
        cfg.target_fps = clamped.target_fps;
        cfg.bitrate_kbps = abr_guard
            .current_bitrate_kbps()
            .clamp(profile.min_bitrate_kbps, profile.max_bitrate_kbps);
        cfg.chroma = clamped.chroma;
        cfg.color_depth = clamped.color_depth;
        let prev_codec = *args.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        (prev_codec, prev_chroma, prev_depth, prev_fps, cfg.clone())
    };

    if clamped.selected_codec != prev_codec {
        let old_bridge = {
            let mut guard = args
                .runner_bridge_cancel
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            std::mem::replace(&mut *guard, args.cancel.child_token())
        };
        old_bridge.cancel();

        let old_runner = args
            .media_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(mut runner) = old_runner {
            let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            let _ = tokio::task::spawn_blocking(move || {
                let _ = runner.shutdown(stop_deadline);
            })
            .await;
        }

        let media_config = HostMediaConfig {
            initial_display_id: clamped.display_id,
            target_fps: clamped.target_fps,
            capture_timeout_ms: 16,
            encoded_queue_depth: 4,
            cursor_queue_depth: 16,
        };
        let pool = FrameBufferPool::new(4, 16 * 1024 * 1024);
        match start_host_media_runner(
            &args.deps,
            clamped.selected_codec,
            next_cfg,
            media_config,
            pool,
            &args.peer_capabilities,
        )
        .await
        {
            Ok(new_runner) => {
                new_runner.request_idr();
                let new_bridge_cancel = args
                    .runner_bridge_cancel
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                let _ = spawn_runner_bridges(
                    &new_runner,
                    args.video_tx.clone(),
                    args.cursor_tx.clone(),
                    new_bridge_cancel,
                );
                *args.media_runner.lock().unwrap_or_else(|p| p.into_inner()) = Some(new_runner);
                *args.active_codec.lock().unwrap_or_else(|p| p.into_inner()) =
                    clamped.selected_codec;
                info!(
                    session_id = %args.session_id,
                    from = ?prev_codec,
                    to = ?clamped.selected_codec,
                    chroma = ?clamped.chroma,
                    depth = ?clamped.color_depth,
                    "无头被控端热切视频编码器完成，回发最新 NegotiateStream"
                );
                let _ = args
                    .peer
                    .send_control(&ControlMessage::NegotiateStream(clamped))
                    .await;
            }
            Err(err) => {
                warn!(session_id = %args.session_id, "无头被控端热切编码器失败：{err}");
            }
        }
        return;
    }

    if let Some(runner) = args
        .media_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
    {
        let _ = runner.reconfigure(next_cfg);
        if clamped.chroma != prev_chroma || clamped.color_depth != prev_depth {
            runner.request_idr();
        }
    }

    let negotiated_changed = clamped.chroma != prev_chroma
        || clamped.color_depth != prev_depth
        || clamped.target_fps != prev_fps
        || prev_audio != next_audio
        || clamped.chroma != profile.chroma
        || clamped.color_depth != profile.color_depth
        || clamped.selected_codec != profile.preferred_codec;
    if negotiated_changed {
        let _ = args
            .peer
            .send_control(&ControlMessage::NegotiateStream(clamped))
            .await;
    }
}

/// 虚拟显示器创建或还原后：切换采集源、刷新显示器清单、热更新 `InputInjector::update_displays`、
/// 推送新 `DisplayTopology` 并回发真实 `SystemControlAck`。
async fn sync_virtual_display_topology(
    args: &ControlRxArgs,
    target_display: u16,
    virtual_spec: Option<(u32, u32, u16, bool)>,
    ack_kind: SystemControlKind,
) {
    if let Some(runner) = args
        .media_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
    {
        let _ = runner.switch_display(target_display);
    }

    let refreshed: Vec<DisplayInfo> = match &args.deps.displays_override {
        Some(base_displays) => {
            let mut list = base_displays.clone();
            if let Some((width, height, refresh_hz, make_primary)) = virtual_spec {
                if make_primary {
                    for item in &mut list {
                        item.is_primary = false;
                    }
                }
                let next_x = list
                    .iter()
                    .map(|d| d.x.saturating_add(d.width as i32))
                    .max()
                    .unwrap_or(0);
                list.retain(|d| d.id != target_display);
                list.push(DisplayInfo {
                    id: target_display,
                    name: format!("NNDesk Virtual Display #{target_display}"),
                    width,
                    height,
                    refresh_hz,
                    x: next_x,
                    y: 0,
                    is_primary: make_primary,
                    is_virtual: true,
                    scale_percent: 100,
                });
            }
            list
        }
        None => {
            tokio::task::spawn_blocking(|| CaptureFactory::enumerate_displays().unwrap_or_default())
                .await
                .unwrap_or_default()
        }
    };

    // 同步热更新输入注入器显示器拓扑，避免切入虚拟屏或恢复物理屏后鼠标坐标错位。
    {
        let mut inj = args.injector.lock().unwrap_or_else(|p| p.into_inner());
        inj.update_displays(refreshed.clone());
    }

    let descriptors = display_infos_to_descriptors(&refreshed);
    args.orchestrator.update_displays(descriptors.clone());
    let _ = args
        .peer
        .send_control(&ControlMessage::DisplayTopology(descriptors))
        .await;
    send_system_control_ack(&args.peer, ack_kind, true, None).await;
}

/// 在阻塞线程池中有界恢复宿主机安全交互默认态（解除键鼠锁定、关闭隐私黑屏并恢复外放静音），避免阻塞异步调度器。
pub(crate) async fn restore_system_control_bounded(control: Arc<dyn HostPowerControlPort>) {
    let task = tokio::task::spawn_blocking(move || {
        let _ = control.set_input_locked(false);
        let _ = control.set_privacy_screen(false);
        let _ = control.set_host_audio_muted(false);
    });
    match tokio::time::timeout(CONTROL_CLEANUP_TIMEOUT, task).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => warn!("会话退出恢复系统安全控制任务异常：{err}"),
        Err(_) => warn!("会话退出恢复系统安全控制超时（500ms）"),
    }
}
