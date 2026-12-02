//! 无头被控端单会话 Plane 0 控制消息分发与 250ms 双向剪贴板防回环发送泵。
//!
//! 关键约束：
//! - 所有涉及宿主状态变更的控制帧（电源、锁屏、键鼠锁定、隐私黑屏、剪贴板写入）必须先通过
//!   `HostSessionOrchestrator::handle_control_message` 权限校验，拒绝 `ViewOnly` 越权；
//! - 剪贴板发送泵每 250ms 轮询 `SystemClipboardPort::poll_changed()`（依赖 `blake3` 摘要抑制远端回环），
//!   并实时响应 `UpdateProfile.clipboard_sync` 动态开关；
//! - 会话控制循环无论正常关闭、对端断线还是取消退出，均会立即兜底解除输入锁定并关闭隐私黑屏。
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
    ControlMessage, HostSessionOrchestrator, ShutdownDeadline,
    ports::{
        media::{EncoderConfig, InputInjector},
        system::ClipboardPort,
        transport::PeerTransport,
    },
};
use nndesk_domain::{AccessMode, SessionId};
use nndesk_infrastructure::{SystemClipboardPort, SystemControlAdapter};
use nndesk_media::HostMediaRunner;
use nndesk_transport::{AbrController, IrohPeerTransport};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::shared_peer::now_unix_us;

/// 被控端本地剪贴板轮询间隔（250ms），兼顾复制同步实时性与低 CPU 占用。
const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// 控制泵退出时兜底恢复安全系统状态（解除键鼠锁定/唤醒隐私屏）的有界超时。
const CONTROL_CLEANUP_TIMEOUT: Duration = Duration::from_millis(500);

/// Plane 0 控制消息接收任务所需聚合参数。
pub(crate) struct ControlRxArgs {
    pub(crate) peer: Arc<IrohPeerTransport>,
    pub(crate) orchestrator: Arc<HostSessionOrchestrator>,
    pub(crate) clipboard: Option<Arc<SystemClipboardPort>>,
    pub(crate) clipboard_sync_enabled: Arc<AtomicBool>,
    pub(crate) system_control: SystemControlAdapter,
    pub(crate) media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub(crate) injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub(crate) abr: Arc<Mutex<AbrController>>,
    pub(crate) active_enc_cfg: Arc<Mutex<EncoderConfig>>,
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

/// 在应用层权限校验通过后，执行对应控制消息的媒体重配、剪贴板写入与真实 Win32 系统控制动作。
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
            args.clipboard_sync_enabled
                .store(profile.clipboard_sync, Ordering::SeqCst);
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
            let action = *action;
            let sid = args.session_id;
            match tokio::task::spawn_blocking(move || control.execute_power_action(action)).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    warn!(session_id = %sid, ?action, "执行远端电源/安全控制动作失败：{err}");
                }
                Err(err) => {
                    warn!(session_id = %sid, ?action, "执行远端电源/安全控制阻塞任务异常：{err}");
                }
            }
        }
        ControlMessage::LockRemoteInput { locked }
            if args.granted_mode == AccessMode::FullControl =>
        {
            let control = args.system_control.clone();
            let locked = *locked;
            let sid = args.session_id;
            match tokio::task::spawn_blocking(move || control.set_remote_input_locked(locked)).await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    warn!(session_id = %sid, locked, "切换远端物理键鼠锁定状态失败：{err}");
                }
                Err(err) => {
                    warn!(session_id = %sid, locked, "切换远端键鼠锁定阻塞任务异常：{err}");
                }
            }
        }
        ControlMessage::PrivacyScreen { enabled }
            if args.granted_mode == AccessMode::FullControl =>
        {
            let control = args.system_control.clone();
            let enabled = *enabled;
            let sid = args.session_id;
            match tokio::task::spawn_blocking(move || control.set_privacy_screen(enabled)).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    warn!(session_id = %sid, enabled, "切换远端隐私黑屏失败：{err}");
                }
                Err(err) => {
                    warn!(session_id = %sid, enabled, "切换远端隐私黑屏阻塞任务异常：{err}");
                }
            }
        }
        ControlMessage::MuteHostAudio { muted } if args.granted_mode == AccessMode::FullControl => {
            let control = args.system_control.clone();
            let muted = *muted;
            let sid = args.session_id;
            match tokio::task::spawn_blocking(move || control.set_host_audio_muted(muted)).await {
                Ok(Ok(_prev)) => {}
                Ok(Err(err)) => {
                    warn!(session_id = %sid, muted, "切换被控端物理扬声器静音失败：{err}");
                }
                Err(err) => {
                    warn!(session_id = %sid, muted, "切换被控端扬声器静音阻塞任务异常：{err}");
                }
            }
        }
        _ => {}
    }
}

/// 在阻塞线程池中有界恢复宿主机安全交互默认态（解除键鼠锁定并关闭隐私黑屏），避免阻塞异步调度器。
pub(crate) async fn restore_system_control_bounded(control: SystemControlAdapter) {
    let task = tokio::task::spawn_blocking(move || control.restore_safe_defaults());
    match tokio::time::timeout(CONTROL_CLEANUP_TIMEOUT, task).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(err))) => warn!("会话退出恢复系统安全控制默认态失败：{err}"),
        Ok(Err(err)) => warn!("会话退出恢复系统安全控制任务异常：{err}"),
        Err(_) => warn!("会话退出恢复系统安全控制超时（500ms），Drop 守卫将继续兜底"),
    }
}
