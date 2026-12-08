//! 主控端热流重协商、解码器平滑重建与被控端切入高权限系统服务后的自动有界重连辅助模块（`viewer_pumps_control` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{AppError, IdrReason, ShutdownDeadline, StreamNegotiation};
use nndesk_domain::SessionPhase;
use nndesk_media::{
    DEFAULT_FRAME_POOL_MAX_BYTES, DecoderFactory, FrameBufferPool, ViewerMediaRunner,
};
use tracing::{info, warn};

use super::ViewerControlRxArgs;
use crate::{
    viewer_pumps::{VIEWER_DECODE_QUEUE_DEPTH, telemetry::bind_decoder_idr_callback},
    viewer_session::LiveViewerSession,
};

/// 被控端回发“高权限系统服务已就绪，正在自动切换至服务托管并重连…”并主动退出旧宿主交接身份期间，
/// 在独立后台任务中按递增退避有界自动重连（兼顾环回快速交接与生产 1.2s 延迟重启 + `AdoptAndSync` 管道移交窗口）。
///
/// 设计原因、约束与取舍：
/// - 必须在 `spawn_viewer_control_rx` 尾部以独立任务异步发起，避免在 `stop_active_pipelines` 等待旧接收协程句柄时自等待死锁；
/// - 若用户已主动关闭窗口（`SessionPhase::Closed`）或连接已恢复推流（`SessionPhase::Streaming`），立即停止；
/// - 若遇到明确鉴权失败（`AppError::AuthFailed`，如一次性临时验证码已轮换），立即停止重试并刷新界面提示。
pub(super) fn spawn_service_takeover_auto_reconnect(session: Arc<LiveViewerSession>) {
    tokio::spawn(async move {
        const RETRY_DELAYS_MS: [u64; 5] = [350, 1150, 1600, 2200, 2800];
        for delay_ms in RETRY_DELAYS_MS {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            let phase = session.snapshot().phase;
            if matches!(phase, SessionPhase::Closed | SessionPhase::Streaming) {
                return;
            }
            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(6));
            match session
                .reconnect_and_restart("被控端切换至高权限系统服务托管自动重连", deadline)
                .await
            {
                Ok(_) => {
                    info!("被控端切入高权限系统服务托管后主控端自动重连成功");
                    session.notify_all_session_windows();
                    return;
                }
                Err(AppError::AuthFailed(err)) => {
                    warn!("被控端切入系统服务后自动重连需重新鉴权：{err}");
                    session.notify_all_session_windows();
                    return;
                }
                Err(_) => {
                    session.notify_all_session_windows();
                }
            }
        }
    });
}

/// 处理远端下发的最新 `NegotiateStream`：同步权威协商参数并唤醒窗口，若编码标准变化则平滑重建主/副屏解码线程。
pub(super) async fn handle_hot_stream_renegotiation(
    args: &ViewerControlRxArgs,
    next_neg: StreamNegotiation,
) {
    let prev_codec = {
        let mut guard = args
            .active_negotiated
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = guard.selected_codec;
        *guard = next_neg.clone();
        prev
    };
    args.session.audio_enabled.store(
        next_neg.audio_enabled && args.session.enable_audio_playback,
        Ordering::Relaxed,
    );
    if next_neg.width > 0 && next_neg.height > 0 {
        args.session
            .actual_width
            .store(next_neg.width, Ordering::Relaxed);
        args.session
            .actual_height
            .store(next_neg.height, Ordering::Relaxed);
    }
    args.session.sync_profile_from_negotiated(&next_neg);
    let _ = args
        .session
        .orchestrator
        .update_negotiated(args.generation, next_neg.clone());
    args.session.notify_all_session_windows();

    let prefer_hw = args.session.prefer_hardware_decoder();
    let hw_pref_changed = prefer_hw != args.hw_decoder.load(Ordering::Relaxed);
    if next_neg.selected_codec == prev_codec && !hw_pref_changed {
        return;
    }

    drain_and_stop_secondary_decoders(args).await;
    rebuild_viewer_decoder(args, next_neg.selected_codec, prefer_hw).await;
    info!(
        from = ?prev_codec,
        to = ?next_neg.selected_codec,
        is_hw = args.hw_decoder.load(Ordering::Relaxed),
        "主控端已随热协商平滑重建解码器"
    );
}

/// 编码标准或软硬解偏好切换时清空全部从属副屏解码器，使其在收到新编码首帧时按最新参数懒重建。
pub(super) async fn drain_and_stop_secondary_decoders(args: &ViewerControlRxArgs) {
    let stale_secondaries: Vec<ViewerMediaRunner> = args
        .secondary_decoders
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .drain()
        .map(|(_, r)| r)
        .collect();
    for mut runner in stale_secondaries {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = runner.shutdown(stop_deadline);
        })
        .await;
    }
}

/// 在专用阻塞线程中平滑重建主控端主解码运行器，重置参考链守卫并主动请求 IDR。
pub(super) async fn rebuild_viewer_decoder(
    args: &ViewerControlRxArgs,
    codec: nndesk_domain::VideoCodecKind,
    prefer_hw: bool,
) {
    let old_runner = args
        .runner_arc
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
    if args.cancel.is_cancelled() {
        return;
    }

    let rebuilt = tokio::task::spawn_blocking(move || {
        let (backend, decoder) = DecoderFactory::create(codec, prefer_hw)?;
        let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
        let runner = ViewerMediaRunner::spawn(decoder, VIEWER_DECODE_QUEUE_DEPTH, Some(pool))?;
        Ok::<_, AppError>((backend.is_hardware(), runner))
    })
    .await;

    match rebuilt {
        Ok(Ok((is_hw, mut new_runner))) => {
            if args.cancel.is_cancelled() {
                let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = new_runner.shutdown(stop_deadline);
                })
                .await;
                return;
            }
            let new_slot = new_runner.latest_frame_slot();
            bind_decoder_idr_callback(&new_runner, &args.idr_dispatcher, None);
            args.session.bind_latest_slot(new_slot);
            *args.runner_arc.lock().unwrap_or_else(|p| p.into_inner()) = Some(new_runner);
            args.hw_decoder.store(is_hw, Ordering::Relaxed);
            args.reset_recovery_gate.store(true, Ordering::Release);
            args.idr_dispatcher.request(None, IdrReason::DecoderReset);
            for did in args.session.detached_display_ids() {
                args.idr_dispatcher
                    .request(Some(did), IdrReason::DecoderReset);
            }
        }
        Ok(Err(err)) => warn!(?codec, "主控端热重建解码器失败：{err}"),
        Err(err) => warn!(?codec, "主控端热重建解码器任务异常：{err}"),
    }
}
