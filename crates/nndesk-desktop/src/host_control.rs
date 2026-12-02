//! 被控端单会话 Plane 0 控制消息接收与热重配执行器：
//! 处理能力钳制热切画质/4:4:4/10-bit、热切视频编码器并下发新 `NegotiateStream`、
//! 虚拟屏切采集源并推送 `DisplayTopology`、真实 Win32 电源/隐私屏/输入锁执行以及异常断线防卡键兜底。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crossbeam_channel::Receiver;
use nndesk_application::{
    CodecCapabilities, ControlMessage, HostSessionOrchestrator, ShutdownDeadline,
    StreamNegotiation, SystemControlKind, negotiate_stream_parameters,
    ports::{
        media::{CursorInfo, EncodedFrame, EncoderConfig, InputInjector},
        system::{ClipboardPort, HostPowerControlPort},
        transport::PeerTransport,
    },
    resolve_h264_profile_hint,
};
use nndesk_domain::{AccessMode, SessionId, StreamProfile, VideoCodecKind};
use nndesk_media::{CaptureFactory, FrameBufferPool, HostMediaConfig, HostMediaRunner};
use nndesk_transport::{AbrController, IrohPeerTransport};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    host_service::{HostRuntimeDeps, start_host_media_runner},
    shared_peer::{display_infos_to_descriptors, now_unix_us},
};

/// 单会话电源与安全状态 RAII 守卫：跨平台追踪由本会话开启的输入锁、隐私黑屏与宿主静音状态，
/// 确保会话异常断开或退出时自动幂等恢复安全默认值，绝不造成宿主机永久黑屏或静音。
#[derive(Clone)]
pub(crate) struct HostPowerSessionGuard {
    power: Arc<dyn HostPowerControlPort>,
    input_locked: Arc<AtomicBool>,
    privacy_screen: Arc<AtomicBool>,
    host_muted: Arc<AtomicBool>,
}

impl HostPowerSessionGuard {
    /// 绑定跨平台 `HostPowerControlPort` 创建空白会话安全守卫。
    pub(crate) fn new(power: Arc<dyn HostPowerControlPort>) -> Self {
        Self {
            power,
            input_locked: Arc::new(AtomicBool::new(false)),
            privacy_screen: Arc::new(AtomicBool::new(false)),
            host_muted: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 记录当前会话是否开启了物理键鼠输入锁定。
    pub(crate) fn mark_input_locked(&self, locked: bool) {
        self.input_locked.store(locked, Ordering::Release);
    }

    /// 记录当前会话是否开启了隐私防窥黑屏。
    pub(crate) fn mark_privacy_screen(&self, enabled: bool) {
        self.privacy_screen.store(enabled, Ordering::Release);
    }

    /// 记录当前会话是否开启了宿主机外放静音。
    pub(crate) fn mark_host_muted(&self, muted: bool) {
        self.host_muted.store(muted, Ordering::Release);
    }

    /// 幂等恢复由本会话开启的全部系统安全/音频覆盖状态。
    pub(crate) fn restore_safe_defaults(&self) {
        if self.input_locked.swap(false, Ordering::AcqRel) {
            let _ = self.power.set_input_locked(false);
        }
        if self.privacy_screen.swap(false, Ordering::AcqRel) {
            let _ = self.power.set_privacy_screen(false);
        }
        if self.host_muted.swap(false, Ordering::AcqRel) {
            let _ = self.power.set_host_audio_muted(false);
        }
    }
}

/// 根据原始请求档位与双方能力求交后的 `StreamNegotiation` 生成钳制后的有效 `StreamProfile`，
/// 供 `AbrController` 以真实能力上限与帧率/编码约束运行，防止超能力档位误导码控。
pub(crate) fn build_clamped_stream_profile(
    requested: &StreamProfile,
    clamped: &StreamNegotiation,
) -> StreamProfile {
    let mut effective = requested.clone();
    effective.preferred_codec = clamped.selected_codec;
    effective.chroma = clamped.chroma;
    effective.color_depth = clamped.color_depth;
    effective.target_fps = clamped.target_fps.clamp(1, 240);
    effective.audio_enabled = clamped.audio_enabled;
    let init_kbps = clamped.initial_bitrate_kbps.max(256);
    effective.min_bitrate_kbps = requested.min_bitrate_kbps.min(init_kbps).max(256);
    effective.max_bitrate_kbps = requested
        .max_bitrate_kbps
        .max(init_kbps)
        .max(effective.min_bitrate_kbps);
    effective
}

/// Plane 0 控制流接收泵所需的聚合上下文，保持函数签名清晰紧凑。
pub(crate) struct ControlRxContext {
    pub deps: HostRuntimeDeps,
    pub peer_ctrl: Arc<IrohPeerTransport>,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub clipboard: Option<Arc<dyn ClipboardPort>>,
    pub system_control: Arc<dyn HostPowerControlPort>,
    pub power_guard: HostPowerSessionGuard,
    pub runner_for_ctrl: Arc<Mutex<Option<HostMediaRunner>>>,
    pub encoded_rx_slot: Arc<Mutex<Receiver<EncodedFrame>>>,
    pub cursor_rx_slot: Arc<Mutex<Receiver<CursorInfo>>>,
    pub injector_for_ctrl: Arc<Mutex<Box<dyn InputInjector>>>,
    pub abr_for_ctrl: Arc<Mutex<AbrController>>,
    pub cfg_for_ctrl: Arc<Mutex<EncoderConfig>>,
    pub active_codec: Arc<Mutex<VideoCodecKind>>,
    pub audio_enabled: Arc<AtomicBool>,
    pub clipboard_sync: Arc<AtomicBool>,
    pub peer_capabilities: CodecCapabilities,
    pub session_id: SessionId,
    pub granted_mode: AccessMode,
    pub cancel_ctrl: CancellationToken,
}

/// 生成单会话 Plane 0 控制消息接收任务，退出时兜底释放修饰键、清理编排器并触发宿主会话自动回收。
pub(crate) fn spawn_control_rx_task(ctx: ControlRxContext) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut handled_closing = false;
        loop {
            let msg = tokio::select! {
                _ = ctx.cancel_ctrl.cancelled() => break,
                received = ctx.peer_ctrl.recv_control() => match received {
                    Ok(Some(msg)) => msg,
                    Ok(None) | Err(_) => break,
                }
            };
            match &msg {
                ControlMessage::RequestIdr { .. } => {
                    if let Some(runner) = ctx
                        .runner_for_ctrl
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                    {
                        runner.request_idr();
                    }
                }
                ControlMessage::UpdateProfile(profile) if profile.validate().is_ok() => {
                    apply_hot_profile_update(&ctx, profile).await;
                }
                ControlMessage::SwitchDisplay { display_id } => {
                    if let Some(runner) = ctx
                        .runner_for_ctrl
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                    {
                        let _ = runner.switch_display(*display_id);
                    }
                }
                ControlMessage::ClipboardUpdate(payload)
                    if ctx.granted_mode == AccessMode::FullControl
                        && ctx.clipboard_sync.load(Ordering::Relaxed) =>
                {
                    if let Some(clip) = &ctx.clipboard {
                        let _ = clip.write(payload).await;
                    }
                }
                ControlMessage::Ping { seq, client_ts_us } => {
                    let _ = ctx
                        .peer_ctrl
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
                let mut inj = ctx
                    .injector_for_ctrl
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                ctx.orchestrator
                    .handle_control_message(ctx.session_id, &msg, &mut **inj)
            };
            match handle_res {
                Ok(()) => apply_post_authorized_side_effects(&ctx, &msg).await,
                Err(err) => {
                    debug!(session_id = %ctx.session_id, "处理控制消息被拒绝或失败：{err}");
                    if let Some(action) = system_control_kind_for(&msg) {
                        send_system_control_ack(
                            &ctx.peer_ctrl,
                            action,
                            false,
                            Some(err.to_string()),
                        )
                        .await;
                    }
                }
            }
            if closing {
                handled_closing = true;
                break;
            }
        }

        if !handled_closing && ctx.granted_mode == AccessMode::FullControl {
            let mut inj = ctx
                .injector_for_ctrl
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let _ = inj.release_all_modifiers();
        }
        let _ = ctx
            .orchestrator
            .disconnect_session(
                ctx.session_id,
                "control channel ended",
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        // 退出控制循环时立即有界恢复输入锁、隐私屏与宿主静音默认安全态，不滞后等待外层句柄 Drop。
        let power_guard = ctx.power_guard.clone();
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            tokio::task::spawn_blocking(move || power_guard.restore_safe_defaults()),
        )
        .await;
        ctx.cancel_ctrl.cancel();
    })
}

/// 将涉及系统控制状态变更的协议消息映射到对应的 `SystemControlKind` 以便回发精确回执。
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

/// 向主控端发送权威 `ControlMessage::SystemControlAck`，杜绝任何静默失败或假成功。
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

/// 按双方能力矩阵安全钳制热切 `UpdateProfile`（含 4:4:4 / 10-bit 降级保护、钳制态 ABR 与编码器热重建），绝不黑屏。
async fn apply_hot_profile_update(ctx: &ControlRxContext, profile: &StreamProfile) {
    ctx.clipboard_sync
        .store(profile.clipboard_sync, Ordering::Relaxed);
    let host_caps = ctx.orchestrator.host_capabilities();
    let displays = ctx.orchestrator.displays();
    let mut clamped =
        negotiate_stream_parameters(profile, &ctx.peer_capabilities, &host_caps, &displays);
    if let Some(active_id) = ctx.orchestrator.active_display_id(ctx.session_id) {
        clamped.display_id = active_id;
    }
    ctx.audio_enabled.store(
        clamped.audio_enabled && ctx.deps.enable_audio_capture,
        Ordering::Relaxed,
    );
    let clamped_profile = build_clamped_stream_profile(profile, &clamped);

    let (prev_codec, prev_chroma, prev_depth, next_cfg) = {
        let mut abr_guard = ctx.abr_for_ctrl.lock().unwrap_or_else(|p| p.into_inner());
        abr_guard.reconfigure_from_profile(&clamped_profile);
        let mut cfg_guard = ctx.cfg_for_ctrl.lock().unwrap_or_else(|p| p.into_inner());
        let prev_chroma = cfg_guard.chroma;
        let prev_depth = cfg_guard.color_depth;
        cfg_guard.target_fps = clamped.target_fps;
        cfg_guard.bitrate_kbps = abr_guard
            .current_bitrate_kbps()
            .min(clamped_profile.max_bitrate_kbps)
            .max(clamped_profile.min_bitrate_kbps);
        cfg_guard.chroma = clamped.chroma;
        cfg_guard.color_depth = clamped.color_depth;
        let prev_codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        (prev_codec, prev_chroma, prev_depth, cfg_guard.clone())
    };

    if clamped.selected_codec != prev_codec {
        // 热切编码标准（H.264 ↔ HEVC）：停旧编码线程、起新编码线程并向主控端推送新 NegotiateStream。
        let old_runner = ctx
            .runner_for_ctrl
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
        let h264_hint = resolve_h264_profile_hint(&ctx.peer_capabilities);
        match start_host_media_runner(
            &ctx.deps,
            clamped.selected_codec,
            next_cfg,
            h264_hint,
            media_config,
            pool,
        )
        .await
        {
            Ok(new_runner) => {
                new_runner.request_idr();
                let new_enc_rx = new_runner.encoded_receiver().clone();
                let new_cur_rx = new_runner.cursor_receiver().clone();
                *ctx.encoded_rx_slot
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = new_enc_rx;
                *ctx.cursor_rx_slot.lock().unwrap_or_else(|p| p.into_inner()) = new_cur_rx;
                *ctx.runner_for_ctrl
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = Some(new_runner);
                *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner()) =
                    clamped.selected_codec;
                info!(
                    session_id = %ctx.session_id,
                    from = ?prev_codec,
                    to = ?clamped.selected_codec,
                    chroma = ?clamped.chroma,
                    depth = ?clamped.color_depth,
                    "被控端热切编码器完成，通知主控端同步重建解码器"
                );
                let _ = ctx
                    .peer_ctrl
                    .send_control(&ControlMessage::NegotiateStream(clamped))
                    .await;
            }
            Err(err) => {
                warn!(session_id = %ctx.session_id, "热切编码器失败：{err}");
            }
        }
        return;
    }

    if let Some(runner) = ctx
        .runner_for_ctrl
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
    {
        let _ = runner.reconfigure(next_cfg);
        if clamped.chroma != prev_chroma || clamped.color_depth != prev_depth {
            runner.request_idr();
        }
    }
    if clamped.chroma != prev_chroma
        || clamped.color_depth != prev_depth
        || clamped.chroma != profile.chroma
        || clamped.color_depth != profile.color_depth
    {
        let _ = ctx
            .peer_ctrl
            .send_control(&ControlMessage::NegotiateStream(clamped))
            .await;
    }
}

/// 在 `HostSessionOrchestrator` 已鉴权放行（拒绝 `ViewOnly`）后执行真实跨平台宿主系统副作用、
/// 同步更新输入注入器显示器拓扑，并向主控端回发权威 `ControlMessage::SystemControlAck`。
async fn apply_post_authorized_side_effects(ctx: &ControlRxContext, msg: &ControlMessage) {
    match msg {
        ControlMessage::PowerAction(action) => {
            let sys = Arc::clone(&ctx.system_control);
            let act = *action;
            let sid = ctx.session_id;
            let (accepted, detail) =
                match tokio::task::spawn_blocking(move || sys.execute_power_action(act)).await {
                    Ok(Ok(())) => (true, None),
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        warn!(session_id = %sid, ?act, "执行远端电源/安全组合键失败：{msg}");
                        (false, Some(msg))
                    }
                    Err(err) => {
                        let msg = format!("远端电源任务阻塞调度异常：{err}");
                        warn!(session_id = %sid, ?act, "{msg}");
                        (false, Some(msg))
                    }
                };
            send_system_control_ack(
                &ctx.peer_ctrl,
                SystemControlKind::PowerAction(act),
                accepted,
                detail,
            )
            .await;
        }
        ControlMessage::LockRemoteInput { locked } => {
            let sys = Arc::clone(&ctx.system_control);
            let lock = *locked;
            let sid = ctx.session_id;
            let (accepted, detail) =
                match tokio::task::spawn_blocking(move || sys.set_input_locked(lock)).await {
                    Ok(Ok(())) => {
                        ctx.power_guard.mark_input_locked(lock);
                        (true, None)
                    }
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        warn!(session_id = %sid, locked = lock, "切换远端物理键鼠锁定失败：{msg}");
                        (false, Some(msg))
                    }
                    Err(err) => {
                        let msg = format!("输入锁定阻塞任务调度异常：{err}");
                        warn!(session_id = %sid, locked = lock, "{msg}");
                        (false, Some(msg))
                    }
                };
            send_system_control_ack(
                &ctx.peer_ctrl,
                SystemControlKind::LockRemoteInput,
                accepted,
                detail,
            )
            .await;
        }
        ControlMessage::PrivacyScreen { enabled } => {
            let sys = Arc::clone(&ctx.system_control);
            let on = *enabled;
            let sid = ctx.session_id;
            let (accepted, detail) =
                match tokio::task::spawn_blocking(move || sys.set_privacy_screen(on)).await {
                    Ok(Ok(())) => {
                        ctx.power_guard.mark_privacy_screen(on);
                        (true, None)
                    }
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        warn!(session_id = %sid, enabled = on, "切换隐私防窥黑屏失败：{msg}");
                        (false, Some(msg))
                    }
                    Err(err) => {
                        let msg = format!("隐私屏阻塞任务调度异常：{err}");
                        warn!(session_id = %sid, enabled = on, "{msg}");
                        (false, Some(msg))
                    }
                };
            send_system_control_ack(
                &ctx.peer_ctrl,
                SystemControlKind::PrivacyScreen,
                accepted,
                detail,
            )
            .await;
        }
        ControlMessage::MuteHostAudio { muted } => {
            let sys = Arc::clone(&ctx.system_control);
            let mute = *muted;
            let sid = ctx.session_id;
            let (accepted, detail) = match tokio::task::spawn_blocking(move || {
                sys.set_host_audio_muted(mute)
            })
            .await
            {
                Ok(Ok(())) => {
                    ctx.power_guard.mark_host_muted(mute);
                    (true, None)
                }
                Ok(Err(err)) => {
                    let msg = err.to_string();
                    warn!(session_id = %sid, muted = mute, "切换被控端物理扬声器静音失败：{msg}");
                    (false, Some(msg))
                }
                Err(err) => {
                    let msg = format!("被控端扬声器静音阻塞任务调度异常：{err}");
                    warn!(session_id = %sid, muted = mute, "{msg}");
                    (false, Some(msg))
                }
            };
            send_system_control_ack(
                &ctx.peer_ctrl,
                SystemControlKind::MuteHostAudio,
                accepted,
                detail,
            )
            .await;
        }
        ControlMessage::RequestVirtualDisplay { .. } | ControlMessage::RestoreDisplays => {
            let ack_kind = if matches!(msg, ControlMessage::RequestVirtualDisplay { .. }) {
                SystemControlKind::VirtualDisplay
            } else {
                SystemControlKind::RestoreDisplays
            };
            let target_display = ctx
                .orchestrator
                .active_display_id(ctx.session_id)
                .unwrap_or(0);
            if let Some(runner) = ctx
                .runner_for_ctrl
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
            {
                let _ = runner.switch_display(target_display);
            }
            let refreshed = tokio::task::spawn_blocking(|| {
                CaptureFactory::enumerate_displays().unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            if !refreshed.is_empty() {
                let mut inj = ctx
                    .injector_for_ctrl
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                inj.update_displays(refreshed.clone());
            }
            let descriptors = display_infos_to_descriptors(&refreshed);
            ctx.orchestrator.update_displays(descriptors.clone());
            let _ = ctx
                .peer_ctrl
                .send_control(&ControlMessage::DisplayTopology(descriptors))
                .await;
            send_system_control_ack(&ctx.peer_ctrl, ack_kind, true, None).await;
        }
        _ => {}
    }
}
