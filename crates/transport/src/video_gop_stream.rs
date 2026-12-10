//! Plane 2 单条视频 GoP Uni-Stream 的单调字节排空估算器、`ActiveGopStream` 与单槽 `DrainingGopSlot` 状态机。
//!
//! 根因修复要点：
//! 1. **彻底废除全连接 `sent_bytes - lost_bytes` 水位估算**：
//!    旧实现在无线突发丢包时因 `lost_bytes` 激增导致差值单调倒退归零，把后续 P 帧锁死至超时 Reset；
//!    在多屏或并发文件传输时又被其它流字节错误抵扣。现改为严格隔离的单流单调累计写入字节 + 基于 QUIC `cwnd/srtt`
//!    有界速率的连续漏桶排空时间窗估算，对丢包倒退与跨流流量 100% 免疫。
//! 2. **防 4K IDR 雪崩的单槽 `DrainingGopSlot`**：
//!    未入流 P 帧淘汰或写前预算超时时，流内已写完的 IDR 边界 100% 完整；将其迁入单槽 `draining_gop` 保留 `SendStream`
//!    句柄继续传完出画，并在新 IDR 真正出队时裁决（未排空立即 `reset(0x1002)` 斩断旧重传，已排空 `finish()`），
//!    保证每屏幕任何时刻在途 GoP 流严格 `<= 1`。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize},
    },
    time::{Duration, Instant},
};

use iroh::endpoint::{SendStream, VarInt};
use nndesk_domain::TransportPathKind;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{
    video_display_hub::DisplaySlotBackpressureHandle, video_idr_demand::VideoWriteOutcome,
    video_queue::VideoFrameBacklog,
};

/// 单条视频 GoP 流的硬保底排空速率（64 KiB/s ≈ 512 kbps），保证任何极端拥塞下估算水位仍严格随时间单调排空而不死锁。
pub const MIN_GOP_DRAIN_RATE_BYTES_PER_SEC: u64 = 64 * 1024;

const LAN_MIN_DRAIN_BPS: u64 = 4 * 1024 * 1024;
const LAN_MAX_DRAIN_BPS: u64 = 256 * 1024 * 1024;
const WAN_MIN_DRAIN_BPS: u64 = 512 * 1024;
const WAN_MAX_DRAIN_BPS: u64 = 32 * 1024 * 1024;
const RELAY_FAST_MIN_DRAIN_BPS: u64 = 256 * 1024;
const RELAY_FAST_MAX_DRAIN_BPS: u64 = 2 * 1024 * 1024;
const RELAY_MID_MIN_DRAIN_BPS: u64 = 128 * 1024;
const RELAY_MID_MAX_DRAIN_BPS: u64 = 768 * 1024;
const RELAY_SLOW_MIN_DRAIN_BPS: u64 = MIN_GOP_DRAIN_RATE_BYTES_PER_SEC;
const RELAY_SLOW_MAX_DRAIN_BPS: u64 = 384 * 1024;
const BACKPRESSURE_POLL_STEP: Duration = Duration::from_millis(5);

/// 根据当前活跃路径类型、微秒精度 RTT、QUIC `cwnd` 与并发活跃屏幕数计算单条视频 GoP 流的有效排空速率（字节/秒）。
///
/// 设计原因与约束：
/// - 仅依赖严格正值的 `cwnd / srtt` 与路径档位边界，彻底消除 `lost_bytes` 减法造成的负增量倒退锁死；
/// - 多屏幕并发发送时按 `active_display_slots` 均分链路排空预算，消除多屏互抢发送窗口导致的跨屏串扰。
pub fn estimate_gop_drain_rate_bps(
    path: TransportPathKind,
    rtt: Duration,
    cwnd_bytes: Option<u64>,
    active_display_slots: usize,
) -> u64 {
    let rtt_ms = rtt.as_millis();
    let (floor_bps, ceiling_bps) = match path {
        TransportPathKind::DirectLan => (LAN_MIN_DRAIN_BPS, LAN_MAX_DRAIN_BPS),
        TransportPathKind::DirectWan => (WAN_MIN_DRAIN_BPS, WAN_MAX_DRAIN_BPS),
        TransportPathKind::Relay | TransportPathKind::Connecting => {
            if rtt_ms >= 400 {
                (RELAY_SLOW_MIN_DRAIN_BPS, RELAY_SLOW_MAX_DRAIN_BPS)
            } else if rtt_ms >= 150 {
                (RELAY_MID_MIN_DRAIN_BPS, RELAY_MID_MAX_DRAIN_BPS)
            } else {
                (RELAY_FAST_MIN_DRAIN_BPS, RELAY_FAST_MAX_DRAIN_BPS)
            }
        }
    };

    let raw_link_bps = match cwnd_bytes {
        Some(cwnd) if cwnd > 0 && !rtt.is_zero() => {
            let srtt_secs = rtt.as_secs_f64().max(0.000_5);
            let bdp_bps = (cwnd as f64) / srtt_secs;
            if bdp_bps >= ceiling_bps as f64 {
                ceiling_bps
            } else {
                (bdp_bps as u64).clamp(floor_bps, ceiling_bps)
            }
        }
        _ => floor_bps.saturating_mul(2).min(ceiling_bps),
    };

    let divisor = u64::try_from(active_display_slots.max(1)).unwrap_or(1);
    (raw_link_bps / divisor).max(MIN_GOP_DRAIN_RATE_BYTES_PER_SEC)
}

/// 旧 GoP 流被裁决结束时的动作分类（供单测与指标精确区分优雅 `FIN` 与 `RESET_STREAM(0x1002)`）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DrainingGopAdjudication {
    /// 流内所有完整帧均已按预算排空，调用 `finish()` 发送正常 `FIN` EOF。
    FinishGracefully,
    /// 流已发生半帧写入损坏，或新 IDR 到来时旧流仍有未排空重传残余，立即调用 `reset(0x1002)` 斩断。
    ResetImmediate,
}

/// 根据流是否半帧损坏以及当前剩余未排空字节数，纯确定性地裁决 GoP 流终止方式。
pub const fn decide_gop_termination(
    is_mid_frame_corrupted: bool,
    estimated_unsent_bytes: u64,
) -> DrainingGopAdjudication {
    if is_mid_frame_corrupted || estimated_unsent_bytes > 0 {
        DrainingGopAdjudication::ResetImmediate
    } else {
        DrainingGopAdjudication::FinishGracefully
    }
}

/// 单条视频 GoP 流纯内存单调字节与连续速率排空估算器（无 I/O 依赖，支持确定性回归测试）。
#[derive(Clone, Debug)]
pub struct GopStreamEstimator {
    total_written_bytes: u64,
    backlog_bytes_f64: f64,
    last_accounted_at: Instant,
    frames_written: u64,
    has_complete_keyframe: bool,
}

impl GopStreamEstimator {
    /// 在流创建时刻初始化空估算器。
    pub fn new(now: Instant) -> Self {
        Self {
            total_written_bytes: 0,
            backlog_bytes_f64: 0.0,
            last_accounted_at: now,
            frames_written: 0,
            has_complete_keyframe: false,
        }
    }

    /// 返回本条 GoP 流自打开以来累计完整写入的总字节数（严格单调递增，不受其它流影响）。
    pub fn total_written_bytes(&self) -> u64 {
        self.total_written_bytes
    }

    /// 返回本条 GoP 流已完整写入的帧数（用于判断流是否包含至少一帧边界完整的数据）。
    pub fn frames_written(&self) -> u64 {
        self.frames_written
    }

    /// 返回本条 GoP 流是否已成功完整写入至少一帧 IDR 关键帧。
    pub fn has_complete_keyframe(&self) -> bool {
        self.has_complete_keyframe
    }

    /// 将内部连续漏桶推进至 `now`，保留亚毫秒浮点精度避免高频轮询截断归零。
    pub fn advance_to(&mut self, now: Instant, drain_rate_bps: u64) {
        let elapsed_secs = now
            .saturating_duration_since(self.last_accounted_at)
            .as_secs_f64();
        if elapsed_secs > 0.0 {
            let rate = drain_rate_bps.max(MIN_GOP_DRAIN_RATE_BYTES_PER_SEC) as f64;
            self.backlog_bytes_f64 = (self.backlog_bytes_f64 - elapsed_secs * rate).max(0.0);
            self.last_accounted_at = now;
        }
    }

    /// 只读估算在 `now` 时刻本条流尚未排空出网的字节数（随时间严格单调递减至 `0`）。
    pub fn estimated_unsent_bytes(&self, now: Instant, drain_rate_bps: u64) -> u64 {
        let elapsed_secs = now
            .saturating_duration_since(self.last_accounted_at)
            .as_secs_f64();
        let rate = drain_rate_bps.max(MIN_GOP_DRAIN_RATE_BYTES_PER_SEC) as f64;
        let rem = (self.backlog_bytes_f64 - elapsed_secs * rate).max(0.0);
        if rem < 0.5 { 0 } else { rem.ceil() as u64 }
    }

    /// 判断本条流已写入的完整帧是否已按当前速率全部排空。
    pub fn is_drained(&self, now: Instant, drain_rate_bps: u64) -> bool {
        self.estimated_unsent_bytes(now, drain_rate_bps) == 0
    }

    /// 估算本条流完全排空至 `0` 还需等待的剩余时长（已排空时返回 `None`）。
    pub fn remaining_drain_delay(&self, now: Instant, drain_rate_bps: u64) -> Option<Duration> {
        let unsent = self.estimated_unsent_bytes(now, drain_rate_bps);
        if unsent == 0 {
            return None;
        }
        let rate = drain_rate_bps.max(MIN_GOP_DRAIN_RATE_BYTES_PER_SEC) as f64;
        let secs = ((unsent as f64) / rate).clamp(0.001, 10.0);
        Some(Duration::from_secs_f64(secs))
    }

    /// 在单帧 `[28B 帧头 + 载荷]` 完整写入 `SendStream` 后累加单流水位。
    pub fn record_written(
        &mut self,
        bytes: usize,
        is_keyframe: bool,
        now: Instant,
        drain_rate_bps: u64,
    ) {
        self.advance_to(now, drain_rate_bps);
        self.total_written_bytes = self.total_written_bytes.saturating_add(bytes as u64);
        self.backlog_bytes_f64 += bytes as f64;
        self.frames_written = self.frames_written.saturating_add(1);
        if is_keyframe {
            self.has_complete_keyframe = true;
        }
    }
}

/// 持有真实 QUIC `SendStream` 句柄的活跃或排空中视频 GoP 流。
pub(crate) struct ActiveGopStream {
    pub(crate) send: SendStream,
    pub(crate) estimator: GopStreamEstimator,
}

impl ActiveGopStream {
    /// 绑定新打开的 QUIC Uni-Stream 并启动单流排空估算器。
    pub(crate) fn new(send: SendStream, now: Instant) -> Self {
        Self {
            send,
            estimator: GopStreamEstimator::new(now),
        }
    }

    /// 估算当前单流尚未排空出网的字节数。
    pub(crate) fn estimated_unsent_bytes(&self, now: Instant, drain_rate_bps: u64) -> u64 {
        self.estimator.estimated_unsent_bytes(now, drain_rate_bps)
    }

    /// 记录一帧完整写入当前 GoP 流。
    pub(crate) fn record_written(
        &mut self,
        bytes: usize,
        is_keyframe: bool,
        now: Instant,
        drain_rate_bps: u64,
    ) {
        self.estimator
            .record_written(bytes, is_keyframe, now, drain_rate_bps);
    }

    /// 当新 IDR 出队接替本流时执行最终裁决：已排空则 `finish()`，仍有在途残余则立即 `reset(code)` 斩断僵尸重传。
    pub(crate) fn adjudicate_on_new_keyframe(
        mut self,
        now: Instant,
        drain_rate_bps: u64,
        code: VarInt,
    ) -> DrainingGopAdjudication {
        let unsent = self.estimated_unsent_bytes(now, drain_rate_bps);
        match decide_gop_termination(false, unsent) {
            DrainingGopAdjudication::FinishGracefully => {
                let _ = self.send.finish();
                DrainingGopAdjudication::FinishGracefully
            }
            DrainingGopAdjudication::ResetImmediate => {
                let _ = self.send.reset(code);
                DrainingGopAdjudication::ResetImmediate
            }
        }
    }

    /// 当流内帧写半截超时或连接关闭导致流边界已损坏时，无条件立即 `reset(code)`。
    pub(crate) fn reset_corrupted(mut self, code: VarInt) {
        let _ = self.send.reset(code);
    }
}

/// 单槽排空保活容器：暂存帧边界完整但后续 P 帧已断链的上一代 GoP 流（确保在途救命 IDR 能继续传完出画面，
/// 同时保留 `SendStream` 句柄供新 IDR 到来时随时 `reset(0x1002)`，严格维持单屏在途 GoP 流 `<= 1`）。
#[derive(Default)]
pub(crate) struct DrainingGopSlot {
    inner: Option<ActiveGopStream>,
}

impl DrainingGopSlot {
    /// 创建空的单槽 `draining_gop` 容器。
    pub(crate) fn new() -> Self {
        Self { inner: None }
    }

    /// 将边界完整的 `active_gop` 迁入单槽排空：
    /// - 若该流尚未写入任何完整帧（0 帧空流），直接 `reset` 清理不留空句柄；
    /// - 若槽内已有更早的旧流，先裁决清理旧流再放入新流；
    /// - 若迁入瞬间本流已完全排空，立即 `finish()` 发送 `FIN` 释放对端读取协程。
    pub(crate) fn park_intact(
        &mut self,
        mut active: ActiveGopStream,
        now: Instant,
        drain_rate_bps: u64,
        code: VarInt,
    ) -> Option<DrainingGopAdjudication> {
        let prev_verdict = self.adjudicate_for_new_keyframe(now, drain_rate_bps, code);
        if active.estimator.frames_written() == 0 {
            active.reset_corrupted(code);
            return prev_verdict;
        }
        if active.estimator.is_drained(now, drain_rate_bps) {
            let _ = active.send.finish();
            return prev_verdict;
        }
        self.inner = Some(active);
        prev_verdict
    }

    /// 轮询检查槽内保活的 GoP 流是否已自然排空：一旦排空立即 `finish()` 发送 `FIN`，避免空闲期长期占用接收端流槽。
    pub(crate) fn poll_finish_if_drained(&mut self, now: Instant, drain_rate_bps: u64) {
        let should_finish = self
            .inner
            .as_ref()
            .is_some_and(|gop| gop.estimator.is_drained(now, drain_rate_bps));
        if should_finish && let Some(mut gop) = self.inner.take() {
            let _ = gop.send.finish();
        }
    }

    /// 返回当前保活流距离自然排空完成还需等待的时长（供空队列 `select!` 定时收尾）。
    pub(crate) fn next_drain_delay(&self, now: Instant, drain_rate_bps: u64) -> Option<Duration> {
        self.inner
            .as_ref()
            .and_then(|gop| gop.estimator.remaining_drain_delay(now, drain_rate_bps))
    }

    /// 当新 IDR 真正出队准备开新流时裁决并清空 `draining_gop`：未排空立即 `reset(0x1002)`，已排空 `finish()`。
    pub(crate) fn adjudicate_for_new_keyframe(
        &mut self,
        now: Instant,
        drain_rate_bps: u64,
        code: VarInt,
    ) -> Option<DrainingGopAdjudication> {
        self.inner
            .take()
            .map(|gop| gop.adjudicate_on_new_keyframe(now, drain_rate_bps, code))
    }

    /// 会话关闭退出时立即重置清理残留句柄。
    pub(crate) fn reset_on_shutdown(&mut self, code: VarInt) {
        if let Some(gop) = self.inner.take() {
            gop.reset_corrupted(code);
        }
    }
}

/// 单屏幕发送协程挂载的可选跨层协同钩子（跳过状态原子位、多订阅者背压槽位句柄、并发屏幕计数与共享目标码率）。
pub(crate) struct SenderSlotHooks {
    pub(crate) shared_skip_flag: Arc<AtomicBool>,
    pub(crate) bp_handle: Option<Arc<DisplaySlotBackpressureHandle>>,
    pub(crate) active_slot_count: Arc<AtomicUsize>,
    pub(crate) target_bitrate_kbps: Arc<AtomicU32>,
}

/// 将帧边界完整的 `active_gop` 迁入单槽 `draining_gop`（绝不直接 `reset` 误杀在途 IDR）。
pub(crate) fn park_intact_active_gop(
    active_gop: &mut Option<ActiveGopStream>,
    draining_gop: &mut DrainingGopSlot,
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    drain_rate_bps: u64,
    reset_code: VarInt,
) {
    if let Some(intact) = active_gop.take()
        && let Some(DrainingGopAdjudication::ResetImmediate) =
            draining_gop.park_intact(intact, Instant::now(), drain_rate_bps, reset_code)
    {
        backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .record_in_flight_reset();
    }
}

/// 记录写前阶段因预算耗尽或队列抢占而丢弃帧的统计指标（区分是否已有更新 IDR 接替）。
pub(crate) fn mark_prewrite_drop_in_backlog(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    was_keyframe: bool,
) -> bool {
    let mut guard = backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let has_newer_kf = if was_keyframe {
        guard.has_pending_keyframe()
    } else {
        guard.should_preempt_awaiting_ack()
    };
    if has_newer_kf {
        guard.record_superseded_by_keyframe();
    } else {
        guard.record_dropped_expired();
    }
    has_newer_kf
}

/// 记录流内写半截发生 `RESET_STREAM` 的统计指标（区分是否已有更新 IDR 接替）。
pub(crate) fn mark_mid_write_reset_in_backlog(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    in_flight_was_keyframe: bool,
) -> bool {
    let mut guard = backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let has_newer_kf = if in_flight_was_keyframe {
        guard.has_pending_keyframe()
    } else {
        guard.should_preempt_awaiting_ack()
    };
    if has_newer_kf {
        guard.record_superseded_by_keyframe();
    } else {
        guard.record_in_flight_reset();
    }
    has_newer_kf
}

/// 写前等待单条 GoP 流排空窗口所需的上下文。
pub(crate) struct GopBudgetWaitCtx<'a> {
    pub(crate) gop: &'a ActiveGopStream,
    pub(crate) drain_rate_bps: u64,
    pub(crate) max_unsent_bytes: u64,
    pub(crate) enqueued_at: Instant,
    pub(crate) budget: Duration,
    pub(crate) backlog: &'a Arc<StdMutex<VideoFrameBacklog>>,
    pub(crate) bp_handle: Option<&'a DisplaySlotBackpressureHandle>,
    pub(crate) preempt_notify: &'a Arc<Notify>,
    pub(crate) shutdown: &'a CancellationToken,
}

/// 在将下一帧增量 P 帧写入 `active_gop` 前等待本流估算未发水位降至 `max_unsent_bytes` 以下；
/// 等待期间实时刷新跨层编码背压滞留水位，若预算耗尽或队列满溢/新 IDR 抢占则返回 `VideoWriteOutcome::Reset`
///（注意此时尚未向流内写入任何字节，上层应将完好的 `active_gop` 迁入 `draining_gop` 而非直接 `reset`）。
pub(crate) async fn wait_for_gop_send_budget(ctx: GopBudgetWaitCtx<'_>) -> VideoWriteOutcome {
    loop {
        let now = Instant::now();
        if ctx.gop.estimated_unsent_bytes(now, ctx.drain_rate_bps) < ctx.max_unsent_bytes {
            return VideoWriteOutcome::Sent;
        }
        if let Some(bp) = ctx.bp_handle {
            let queue_lag = ctx
                .backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .oldest_pending_lag(now);
            let current_frame_lag = now.saturating_duration_since(ctx.enqueued_at);
            bp.report_lag(queue_lag.max(current_frame_lag));
        }

        let preempted = ctx.preempt_notify.notified();
        tokio::pin!(preempted);
        preempted.as_mut().enable();

        let should_preempt = ctx
            .backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .should_preempt_in_flight(false);
        if should_preempt {
            return VideoWriteOutcome::Reset;
        }

        let remaining = ctx.budget.saturating_sub(ctx.enqueued_at.elapsed());
        if remaining.is_zero() {
            return VideoWriteOutcome::Reset;
        }

        tokio::select! {
            biased;
            _ = ctx.shutdown.cancelled() => return VideoWriteOutcome::ConnectionClosed,
            _ = preempted => {}
            _ = tokio::time::sleep(remaining.min(BACKPRESSURE_POLL_STEP)) => {}
        }
    }
}
