//! Plane 2 接收端按 `display_id` 独立分槽的有界保序视频帧队列与 `StreamReset` 500ms 周期催促自愈状态机。
//!
//! 根因修复（P0 单连接多屏 `SubscribeDisplay` 跨屏互踩）：
//! - 旧实现把全部屏幕的帧放进同一个 6 帧有界窗口，并共享单一 `awaiting_idr_after_reset` / 重排水位：
//!   副屏 IDR 会 `retain(seq >= idr_seq)` 清掉主屏尚未交付的 P 帧，副屏满队溢出会淘汰主屏 P 帧，
//!   副屏关键帧还会把主屏的“等待 IDR”状态清零，导致主屏解码器参考链断裂花屏且不再催促 IDR；
//! - 现在每个 `display_id` 拥有独立的交付水位、缓冲配额、等待 IDR 标记与催促计时器，
//!   仅连接级单调 `frame_seq` 的跨流重排判断保持全局（主机为全部屏幕统一分配连接级序号）。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use nndesk_application::ports::transport::IncomingVideoFrame;
use nndesk_protocol::FrameFlags;
use tokio::sync::Notify;
use tracing::trace;

use crate::video_idr_demand::IDR_STALL_REMINDER_INTERVAL;

/// 单个屏幕允许缓冲的最大入站帧数（与旧版单屏窗口一致，保持单屏行为不变）。
pub const MAX_BUFFERED_FRAMES_PER_DISPLAY: usize = 6;
/// 单连接最多同时跟踪的屏幕槽位数，防止恶意对端伪造海量 `display_id` 撑爆内存。
pub const MAX_TRACKED_DISPLAYS: usize = 16;
/// 某屏幕持续无帧而其它屏幕仍在出帧超过该时长时，视为已被放弃（如切屏/退订），停止对其周期催促。
const ABANDONED_DISPLAY_TIMEOUT: Duration = Duration::from_secs(8);
/// 跨流（如新旧 GoP 切换或旧版对端）轻微乱序到达时的最大重排宽限（8ms）。
const INCOMING_REORDER_GRACE: Duration = Duration::from_millis(8);

/// 主控端从 Plane 2 视频队列消费的强类型接收事件，显式暴露 `StreamReset` 断链信号。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VideoRecvEvent {
    /// 一帧已通过重排校验的完整视频包。
    Frame(IncomingVideoFrame),
    /// 入站 GoP 视频流被对端 `reset()`、半截截断或持续等待 IDR 超时催促（携带受影响屏幕）。
    StreamReset { display_id: Option<u16> },
}

struct BufferedIncomingFrame {
    frame: IncomingVideoFrame,
    arrived_at: Instant,
}

/// 单个屏幕的独立接收状态槽。
#[derive(Default)]
struct DisplayRecvSlot {
    last_delivered_seq: Option<u64>,
    awaiting_idr_after_reset: bool,
    next_reset_reminder_at: Option<Instant>,
    last_frame_at: Option<Instant>,
}

/// 缓冲键：连接级 `frame_seq` 优先排序，`display_id` 兜底防止旧版对端按屏独立计数时序号碰撞覆盖。
type FrameKey = (u64, u16);

struct IncomingVideoState {
    frames: BTreeMap<FrameKey, BufferedIncomingFrame>,
    /// 连接级已交付最大序号，仅用于跨流重排“是否连续”的判断。
    last_delivered_seq: Option<u64>,
    slots: HashMap<u16, DisplayRecvSlot>,
    /// 冷启动首帧尚未读出 28B 帧头即收到 QUIC `RESET_STREAM` 时的无归属等待 IDR 标记與催促计时。
    unattributed_awaiting_idr: bool,
    unattributed_next_reminder_at: Option<Instant>,
    pending_resets: VecDeque<Option<u16>>,
    closed: bool,
}

impl IncomingVideoState {
    /// 判断指定屏幕当前是否已缓冲可立即恢复解码的关键帧。
    fn has_keyframe(&self, display_id: u16) -> bool {
        self.frames
            .iter()
            .any(|((_, d), e)| *d == display_id && is_keyframe(&e.frame))
    }

    /// 统计指定屏幕当前占用的缓冲帧数（总量不超过 `16 × 6`，线性扫描开销可忽略）。
    fn buffered_count(&self, display_id: u16) -> usize {
        self.frames.keys().filter(|(_, d)| *d == display_id).count()
    }

    /// 去重追加一条待发 `StreamReset` 信号，保证每个屏幕至多挂起一条，队列天然有界。
    fn push_pending_reset(&mut self, display_id: Option<u16>) {
        if !self.pending_resets.contains(&display_id) {
            self.pending_resets.push_back(display_id);
        }
    }

    /// 移除指定屏幕的全部缓冲帧、挂起信号与状态槽（退订或槽位淘汰时调用）。
    fn purge_display(&mut self, display_id: u16) {
        self.frames.retain(|(_, d), _| *d != display_id);
        self.slots.remove(&display_id);
        self.pending_resets.retain(|p| *p != Some(display_id));
    }

    /// 获取（必要时创建）屏幕状态槽：超过上限时淘汰最久未出帧的其它屏幕，确保内存严格有界。
    fn slot_mut(&mut self, display_id: u16) -> &mut DisplayRecvSlot {
        if !self.slots.contains_key(&display_id) && self.slots.len() >= MAX_TRACKED_DISPLAYS {
            let victim = self
                .slots
                .iter()
                .min_by_key(|(_, s)| s.last_frame_at)
                .map(|(id, _)| *id);
            if let Some(victim) = victim {
                self.purge_display(victim);
            }
        }
        self.slots.entry(display_id).or_default()
    }

    /// 将指定屏幕标记为等待全新 IDR，并挂起一条 `StreamReset` 与 `500ms` 催促计时。
    fn mark_awaiting(&mut self, display_id: u16, now: Instant) {
        let slot = self.slot_mut(display_id);
        slot.awaiting_idr_after_reset = true;
        slot.next_reset_reminder_at = Some(now + IDR_STALL_REMINDER_INTERVAL);
        self.push_pending_reset(Some(display_id));
    }
}

fn is_keyframe(frame: &IncomingVideoFrame) -> bool {
    (frame.header.flags & FrameFlags::KEY_FRAME) != 0
}

/// 接收端按屏幕分槽的有界保序视频帧与 `StreamReset` 自愈事件队列。
pub struct IncomingVideoQueue {
    state: StdMutex<IncomingVideoState>,
    notify: Notify,
}

impl IncomingVideoQueue {
    /// 创建空的分槽入站视频帧队列。
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: StdMutex::new(IncomingVideoState {
                frames: BTreeMap::new(),
                last_delivered_seq: None,
                slots: HashMap::new(),
                unattributed_awaiting_idr: false,
                unattributed_next_reminder_at: None,
                pending_resets: VecDeque::new(),
                closed: false,
            }),
            notify: Notify::new(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, IncomingVideoState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 推入完整解码输入帧：仅在**同一屏幕**内执行新 IDR 清旧帧、迟到旧帧丢弃与满队淘汰，
    /// 绝不触碰其它屏幕的缓冲帧、交付水位或等待 IDR 状态。
    pub fn push(&self, frame: IncomingVideoFrame) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        let now = Instant::now();
        let seq = frame.header.frame_seq;
        let display_id = frame.header.display_id;
        let keyframe = is_keyframe(&frame);

        let slot = state.slot_mut(display_id);
        slot.last_frame_at = Some(now);
        let slot_last = slot.last_delivered_seq;
        if keyframe {
            slot.awaiting_idr_after_reset = false;
            slot.next_reset_reminder_at = None;
            state.unattributed_awaiting_idr = false;
            state.unattributed_next_reminder_at = None;
            state
                .pending_resets
                .retain(|p| *p != Some(display_id) && p.is_some());
            if slot_last.is_some_and(|last| seq <= last) {
                // 对端序号回绕/重启：清空本屏旧帧与水位，并放开连接级重排水位。
                state.frames.retain(|(_, d), _| *d != display_id);
                state.slot_mut(display_id).last_delivered_seq = None;
                if state.last_delivered_seq.is_some_and(|last| seq <= last) {
                    state.last_delivered_seq = None;
                }
            } else {
                state
                    .frames
                    .retain(|(s, d), _| *d != display_id || *s >= seq);
            }
        } else if slot_last.is_some_and(|last| seq <= last) {
            trace!(
                frame_seq = seq,
                display_id,
                last_delivered = ?slot_last,
                "丢弃本屏迟到乱序旧视频帧，避免污染解码器参考链"
            );
            return;
        }

        state.frames.insert(
            (seq, display_id),
            BufferedIncomingFrame {
                frame,
                arrived_at: now,
            },
        );

        let mut evicted = false;
        while state.buffered_count(display_id) > MAX_BUFFERED_FRAMES_PER_DISPLAY {
            let victim = state
                .frames
                .iter()
                .find(|((_, d), e)| *d == display_id && !is_keyframe(&e.frame))
                .map(|(k, _)| *k)
                .or_else(|| state.frames.keys().find(|(_, d)| *d == display_id).copied());
            match victim.and_then(|k| state.frames.remove(&k)) {
                Some(_) => evicted = true,
                None => break,
            }
        }
        if evicted && !state.has_keyframe(display_id) {
            state.mark_awaiting(display_id, now);
        }
        drop(state);
        self.notify.notify_waiters();
    }

    /// 记录一次入站视频 GoP 流被 `reset()` 或半截断开事件：仅将受影响屏幕置为等待 IDR 并开启催促；
    /// 若无法归属屏幕（帧头前即被重置）且存在多个屏幕，只上报一次无归属信号，绝不误伤主屏状态。
    pub fn record_stream_reset(&self, display_id: Option<u16>) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        let target = display_id.or_else(|| {
            if state.slots.len() == 1 {
                state.slots.keys().next().copied()
            } else {
                None
            }
        });
        match target {
            Some(d) => {
                if state.has_keyframe(d) {
                    return;
                }
                state.mark_awaiting(d, Instant::now());
            }
            None => {
                if state.slots.is_empty() {
                    let now = Instant::now();
                    state.unattributed_awaiting_idr = true;
                    state.unattributed_next_reminder_at = Some(now + IDR_STALL_REMINDER_INTERVAL);
                }
                state.push_pending_reset(None);
            }
        }
        drop(state);
        self.notify.notify_waiters();
    }

    /// 返回是否存在任一屏幕因 `StreamReset` 或满队溢出正处于等待全新 IDR 恢复状态。
    pub fn is_awaiting_idr_after_reset(&self) -> bool {
        let state = self.lock();
        !state.closed
            && (state.unattributed_awaiting_idr
                || state.slots.values().any(|s| s.awaiting_idr_after_reset))
    }

    /// 返回指定屏幕是否正处于等待全新 IDR 恢复状态。
    pub fn is_display_awaiting_idr(&self, display_id: u16) -> bool {
        let state = self.lock();
        !state.closed
            && state
                .slots
                .get(&display_id)
                .is_some_and(|s| s.awaiting_idr_after_reset)
    }

    /// 返回指定屏幕当前缓冲的待交付帧数（供多屏隔离回归测试精确断言）。
    pub fn buffered_frames_for(&self, display_id: u16) -> usize {
        self.lock().buffered_count(display_id)
    }

    /// 退订屏幕时清理其全部缓冲帧、挂起信号与状态槽（幂等），避免已退订副屏持续催促 IDR。
    pub fn release_display(&self, display_id: u16) {
        let mut state = self.lock();
        state.purge_display(display_id);
        drop(state);
        self.notify.notify_waiters();
    }

    /// 暴露内部唤醒通知器，供 `run_video_receiver` 在新流重置挂载时即时重算 `500ms` 催促倒计时。
    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    /// 非阻塞原子取出最早挂起的 `StreamReset` 信号。
    pub fn take_stream_reset(&self) -> Option<Option<u16>> {
        self.lock().pending_resets.pop_front()
    }

    /// 计算距离任一屏幕下一次 `500ms` 未收到 IDR 周期催促还需等待的最短时长。
    pub(crate) fn next_reset_reminder_delay(&self, now: Instant) -> Option<Duration> {
        let state = self.lock();
        if state.closed {
            return None;
        }
        let unattributed_due = state
            .unattributed_awaiting_idr
            .then_some(state.unattributed_next_reminder_at)
            .flatten();
        state
            .slots
            .values()
            .filter(|s| s.awaiting_idr_after_reset)
            .filter_map(|s| s.next_reset_reminder_at)
            .chain(unattributed_due)
            .min()
            .map(|due| due.saturating_duration_since(now))
    }

    /// 推进各屏幕独立的 `500ms` 催促计时器：到期屏幕重挂 `StreamReset` 并返回 `true`；
    /// 已缓冲关键帧的屏幕自动解除等待；被放弃的屏幕（其它屏幕持续出帧而它 8 秒无帧）停止催促。
    pub(crate) fn poll_reset_reminder(&self, now: Instant) -> bool {
        let mut state = self.lock();
        if state.closed {
            return false;
        }
        let newest_frame_at = state.slots.values().filter_map(|s| s.last_frame_at).max();
        let awaiting: Vec<u16> = state
            .slots
            .iter()
            .filter(|(_, s)| s.awaiting_idr_after_reset)
            .map(|(id, _)| *id)
            .collect();
        let mut fired = false;
        if state.unattributed_awaiting_idr
            && state
                .unattributed_next_reminder_at
                .is_some_and(|due| now >= due)
        {
            state.unattributed_next_reminder_at = Some(now + IDR_STALL_REMINDER_INTERVAL);
            state.push_pending_reset(None);
            fired = true;
        }
        for display_id in awaiting {
            let has_kf = state.has_keyframe(display_id);
            let Some(slot) = state.slots.get_mut(&display_id) else {
                continue;
            };
            let abandoned = match (newest_frame_at, slot.last_frame_at) {
                (Some(newest), Some(own)) => {
                    newest.saturating_duration_since(own) >= ABANDONED_DISPLAY_TIMEOUT
                }
                _ => false,
            };
            if has_kf || abandoned {
                slot.awaiting_idr_after_reset = false;
                slot.next_reset_reminder_at = None;
                continue;
            }
            if slot.next_reset_reminder_at.is_some_and(|due| now >= due) {
                slot.next_reset_reminder_at = Some(now + IDR_STALL_REMINDER_INTERVAL);
                state.push_pending_reset(Some(display_id));
                fired = true;
            }
        }
        drop(state);
        if fired {
            self.notify.notify_waiters();
        }
        fired
    }

    /// 标记入站队列关闭并唤醒所有已注册的等待者。
    pub fn close(&self) {
        self.lock().closed = true;
        self.notify.notify_waiters();
    }

    /// 等待并弹出下一条强类型接收事件（完整视频帧或 `StreamReset` 信号）。
    pub async fn pop_event(&self) -> Option<VideoRecvEvent> {
        self.pop_internal(true).await
    }

    /// 等待并按序弹出下一帧完整视频包（保持 `PeerTransport::recv_video_frame` 兼容语义）。
    pub async fn pop(&self) -> Option<IncomingVideoFrame> {
        match self.pop_internal(false).await {
            Some(VideoRecvEvent::Frame(frame)) => Some(frame),
            Some(VideoRecvEvent::StreamReset { .. }) | None => None,
        }
    }

    /// 弹出逻辑：先发出尚无关键帧补位的屏幕 `StreamReset`，再按连接级序号交付帧；
    /// 乱序宽限只在本屏缓冲未满时生效，避免副屏积压拖慢主屏交付。
    async fn pop_internal(&self, emit_reset_events: bool) -> Option<VideoRecvEvent> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let wait_for: Option<Duration> = {
                let now = Instant::now();
                let mut state = self.lock();

                if emit_reset_events {
                    while let Some(pending) = state.pending_resets.pop_front() {
                        if pending.is_some_and(|d| state.has_keyframe(d)) {
                            continue;
                        }
                        return Some(VideoRecvEvent::StreamReset {
                            display_id: pending,
                        });
                    }
                }

                let decision = state.frames.first_key_value().map(|(&key, entry)| {
                    let (min_seq, display_id) = key;
                    let in_order = state
                        .last_delivered_seq
                        .is_none_or(|last| min_seq <= last.saturating_add(1));
                    let buffer_full =
                        state.buffered_count(display_id) >= MAX_BUFFERED_FRAMES_PER_DISPLAY;
                    let elapsed = now.saturating_duration_since(entry.arrived_at);
                    let ready = is_keyframe(&entry.frame)
                        || in_order
                        || buffer_full
                        || elapsed >= INCOMING_REORDER_GRACE
                        || state.closed;
                    if ready {
                        (key, None)
                    } else {
                        (key, Some(INCOMING_REORDER_GRACE.saturating_sub(elapsed)))
                    }
                });

                match decision {
                    Some((key, None)) => {
                        if let Some(entry) = state.frames.remove(&key) {
                            let (seq, display_id) = key;
                            state.slot_mut(display_id).last_delivered_seq = Some(seq);
                            state.last_delivered_seq =
                                Some(state.last_delivered_seq.map_or(seq, |last| last.max(seq)));
                            return Some(VideoRecvEvent::Frame(entry.frame));
                        }
                        None
                    }
                    Some((_, Some(delay))) => Some(delay),
                    None => {
                        if state.closed {
                            return None;
                        }
                        None
                    }
                }
            };

            if let Some(delay) = wait_for {
                tokio::select! {
                    biased;
                    _ = notified => {}
                    _ = tokio::time::sleep(delay) => {}
                }
            } else {
                notified.await;
            }
        }
    }
}
