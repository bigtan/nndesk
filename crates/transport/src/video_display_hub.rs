//! Plane 2 按 `display_id` 独立分槽的视频发送枢纽。
//!
//! 根因修复（P0 单连接多屏 `SubscribeDisplay` 跨屏互踩）：旧实现所有屏幕共用一个 `VideoFrameBacklog`、
//! 一条在途 `active_gop` 与一个 `SenderIdrDemandState`：
//! - 副屏 IDR 入队会把主屏待发 P 帧当作“被新关键帧替换的旧参考链”整体淘汰；
//! - 副屏慢流超时 `reset()` 会顺手重置主屏正在写的 GoP 流，并把主屏锁进 `skip_deltas_until_idr`；
//! - 副屏关键帧发送成功又会错误解除主屏的 P 帧拦截，让主屏孤立 P 帧继续出网造成花屏。
//!
//! 现在每个屏幕拥有独立的待发队列、独立发送协程（独立 GoP Uni-Stream 与 IDR 需求状态机），
//! 并可通过 `DisplayIdrNeededCallback` 精确只为断链屏幕索要 IDR；退订屏幕时回收其整个槽位。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex as StdMutex, RwLock as StdRwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::endpoint::Connection;
use tokio::{runtime::Handle, sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{
    video_queue::{QueuedVideoFrame, VideoFrameBacklog, VideoQueueConfig, VideoQueueMetrics},
    video_sender::{IdrNeededCallback, run_video_sender_with_flag},
};

/// 按屏幕精确索要 IDR 的回调签名（参数为断链屏幕的 `display_id`）。
pub type DisplayIdrNeededCallback = Arc<dyn Fn(u16) + Send + Sync>;

/// 单连接最多同时维持的发送槽位数；超过时回收最久未入队的槽位，防止异常 `display_id` 泄漏协程。
pub const MAX_SEND_DISPLAY_SLOTS: usize = 16;
/// 屏幕槽位持续无新帧入队超过该时长即自动退役（覆盖切屏后旧 `display_id` 遗留的催促风暴）。
pub const DISPLAY_SLOT_IDLE_RETIRE: Duration = Duration::from_secs(5);

struct DisplaySendSlot {
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    skip_flag: Arc<AtomicBool>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
    last_enqueue_at: Instant,
}

/// 共享的 IDR 回调注册槽：显式按屏回调优先，未注册时回退旧版无参回调（保持旧组合根行为兼容）。
#[derive(Clone, Default)]
pub(crate) struct IdrCallbackSlots {
    pub(crate) legacy: Arc<StdRwLock<Option<IdrNeededCallback>>>,
    pub(crate) per_display: Arc<StdRwLock<Option<DisplayIdrNeededCallback>>>,
}

impl IdrCallbackSlots {
    /// 为指定屏幕派发一次 IDR 需求：优先调用按屏回调，否则回退旧版广播式回调。
    pub(crate) fn fire(&self, display_id: u16) {
        let per_display = self
            .per_display
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(cb) = per_display {
            cb(display_id);
            return;
        }
        let legacy = self
            .legacy
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(cb) = legacy {
            cb();
        }
    }
}

/// 按屏幕分槽的 Plane 2 发送枢纽：惰性为新 `display_id` 创建独立队列与发送协程。
pub(crate) struct VideoSendHub {
    conn: Connection,
    config: VideoQueueConfig,
    runtime: Handle,
    shutdown: CancellationToken,
    callbacks: IdrCallbackSlots,
    slots: StdMutex<HashMap<u16, DisplaySendSlot>>,
    retired_metrics: StdMutex<VideoQueueMetrics>,
    retired_tasks: StdMutex<Vec<JoinHandle<()>>>,
}

impl VideoSendHub {
    /// 创建空发送枢纽；必须在 Tokio 运行时上下文内调用以捕获 `Handle`，
    /// 使同步入队入口即使在阻塞线程中调用也能安全派生发送协程。
    pub(crate) fn new(
        conn: Connection,
        config: VideoQueueConfig,
        shutdown: CancellationToken,
        callbacks: IdrCallbackSlots,
    ) -> Self {
        Self {
            conn,
            config,
            runtime: Handle::current(),
            shutdown,
            callbacks,
            slots: StdMutex::new(HashMap::new()),
            retired_metrics: StdMutex::new(VideoQueueMetrics::default()),
            retired_tasks: StdMutex::new(Vec::new()),
        }
    }

    fn lock_slots(&self) -> std::sync::MutexGuard<'_, HashMap<u16, DisplaySendSlot>> {
        self.slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 为指定屏幕创建独立队列与发送协程（调用方已持有槽位锁）。
    fn spawn_slot(&self, display_id: u16, now: Instant) -> DisplaySendSlot {
        let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(self.config)));
        let video_notify = Arc::new(Notify::new());
        let preempt_notify = Arc::new(Notify::new());
        let skip_flag = Arc::new(AtomicBool::new(false));
        let cancel = self.shutdown.child_token();
        let callbacks = self.callbacks.clone();
        let hook: IdrNeededCallback = Arc::new(move || callbacks.fire(display_id));
        let task = self.runtime.spawn(run_video_sender_with_flag(
            self.conn.clone(),
            Arc::clone(&backlog),
            Arc::clone(&video_notify),
            Arc::clone(&preempt_notify),
            hook,
            Arc::clone(&skip_flag),
            cancel.clone(),
        ));
        debug!(display_id, "Plane 2 为新屏幕创建独立发送槽位");
        DisplaySendSlot {
            backlog,
            video_notify,
            preempt_notify,
            skip_flag,
            cancel,
            task,
            last_enqueue_at: now,
        }
    }

    /// 退役一个槽位：取消其发送协程（协程退出时 `reset()` 在途 GoP 流）、把计数并入退役累计。
    fn retire_slot(&self, display_id: u16, slot: DisplaySendSlot) {
        slot.cancel.cancel();
        slot.video_notify.notify_waiters();
        slot.preempt_notify.notify_waiters();
        let metrics = slot
            .backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .metrics();
        self.retired_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .accumulate(&metrics);
        let mut retired = self
            .retired_tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        retired.retain(|handle| !handle.is_finished());
        retired.push(slot.task);
        debug!(display_id, "Plane 2 屏幕发送槽位已退役");
    }

    /// 将一帧推入其 `display_id` 专属队列并唤醒对应发送协程，返回被淘汰的旧帧序号。
    ///
    /// 入队时顺带回收空闲超过 5 秒的其它槽位，并在槽位数达到上限时回收最久未用槽位。
    pub(crate) fn enqueue(&self, frame: QueuedVideoFrame, is_keepalive: bool) -> Vec<u64> {
        let display_id = frame.header.display_id;
        let now = Instant::now();
        let mut retire: Vec<(u16, DisplaySendSlot)> = Vec::new();
        let evicted = {
            let mut slots = self.lock_slots();
            let idle: Vec<u16> = slots
                .iter()
                .filter(|(id, s)| {
                    **id != display_id
                        && now.saturating_duration_since(s.last_enqueue_at)
                            >= DISPLAY_SLOT_IDLE_RETIRE
                })
                .map(|(id, _)| *id)
                .collect();
            for id in idle {
                if let Some(slot) = slots.remove(&id) {
                    retire.push((id, slot));
                }
            }
            if !slots.contains_key(&display_id) && slots.len() >= MAX_SEND_DISPLAY_SLOTS {
                let lru = slots
                    .iter()
                    .min_by_key(|(_, s)| s.last_enqueue_at)
                    .map(|(id, _)| *id);
                if let Some(id) = lru
                    && let Some(slot) = slots.remove(&id)
                {
                    retire.push((id, slot));
                }
            }
            let slot = slots
                .entry(display_id)
                .or_insert_with(|| self.spawn_slot(display_id, now));
            slot.last_enqueue_at = now;
            let (evicted, should_preempt) = {
                let mut backlog = slot
                    .backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let evicted = backlog.push_with_kind(frame, is_keepalive, now);
                (evicted, backlog.should_preempt_in_flight(false))
            };
            if should_preempt {
                slot.preempt_notify.notify_waiters();
            }
            slot.video_notify.notify_one();
            evicted
        };
        for (id, slot) in retire {
            self.retire_slot(id, slot);
        }
        evicted
    }

    /// 退订屏幕时立即回收其发送槽位（幂等）；返回是否命中已存在槽位。
    pub(crate) fn release_display(&self, display_id: u16) -> bool {
        let removed = self.lock_slots().remove(&display_id);
        match removed {
            Some(slot) => {
                self.retire_slot(display_id, slot);
                true
            }
            None => false,
        }
    }

    /// 返回当前处于“跳过 P 帧等待 IDR”状态的屏幕列表（供回调后置绑定时立即补发消除竞态）。
    pub(crate) fn skipping_displays(&self) -> Vec<u16> {
        let slots = self.lock_slots();
        let mut ids: Vec<u16> = slots
            .iter()
            .filter(|(_, s)| s.skip_flag.load(Ordering::Acquire))
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// 唤醒全部发送协程（回调重新绑定后让其立即重算节流与催促计时）。
    pub(crate) fn wake_all(&self) {
        for slot in self.lock_slots().values() {
            slot.video_notify.notify_one();
        }
    }

    /// 返回当前活跃发送槽位的屏幕列表（升序）。
    pub(crate) fn active_displays(&self) -> Vec<u16> {
        let mut ids: Vec<u16> = self.lock_slots().keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// 返回指定屏幕槽位的指标快照（不存在时为 `None`）。
    pub(crate) fn display_metrics(&self, display_id: u16) -> Option<VideoQueueMetrics> {
        self.lock_slots().get(&display_id).map(|slot| {
            slot.backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .metrics()
        })
    }

    /// 聚合全部活跃槽位与已退役槽位的累计指标，得到连接级单调发送指标。
    pub(crate) fn aggregate_metrics(&self) -> VideoQueueMetrics {
        let mut total = *self
            .retired_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for slot in self.lock_slots().values() {
            let metrics = slot
                .backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .metrics();
            total.accumulate(&metrics);
        }
        total
    }

    /// 关闭时取出全部发送协程句柄（活跃 + 已退役）并唤醒它们尽快退出，交由调用方有界等待。
    pub(crate) fn drain_tasks(&self) -> Vec<JoinHandle<()>> {
        let mut handles: Vec<JoinHandle<()>> = Vec::new();
        for (_, slot) in self.lock_slots().drain() {
            slot.cancel.cancel();
            slot.video_notify.notify_waiters();
            slot.preempt_notify.notify_waiters();
            handles.push(slot.task);
        }
        handles.extend(
            self.retired_tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .drain(..),
        );
        handles
    }

    /// `Drop` 兜底：直接中止全部发送协程，防止上层丢弃连接对象时泄漏任务。
    pub(crate) fn abort_all(&self) {
        for handle in self.drain_tasks() {
            handle.abort();
        }
    }
}
