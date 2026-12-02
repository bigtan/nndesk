//! Plane 2 视频零积压调度队列：待发超限或超时即时淘汰旧帧并保护关键帧（IDR），防止 bufferbloat。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use bytes::Bytes;
use nndesk_protocol::{FrameFlags, VideoFrameHeader};

/// 默认视频待发队列上限：最多保留 2 帧，超出即刻丢旧保新。
pub const DEFAULT_MAX_PENDING_VIDEO_FRAMES: usize = 2;
/// 默认单帧视频发送超时预算（毫秒），超时触发流 `reset()` 防止陈旧帧阻塞新帧。
pub const DEFAULT_VIDEO_FRAME_TIMEOUT: Duration = Duration::from_millis(120);

/// Plane 2 视频零积压队列配置。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoQueueConfig {
    pub max_pending_frames: usize,
    pub frame_timeout: Duration,
    pub keyframe_timeout_multiplier: u32,
}

impl Default for VideoQueueConfig {
    /// 返回面向低延迟桌面串流的默认配置（深度 2 帧、120ms 超时、关键帧 2 倍保护预算）。
    fn default() -> Self {
        Self {
            max_pending_frames: DEFAULT_MAX_PENDING_VIDEO_FRAMES,
            frame_timeout: DEFAULT_VIDEO_FRAME_TIMEOUT,
            keyframe_timeout_multiplier: 2,
        }
    }
}

/// Plane 2 视频队列运行期可观测指标，供 ABR 反馈与拥塞测试精确断言。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VideoQueueMetrics {
    pub enqueued_frames: u64,
    pub sent_frames: u64,
    pub dropped_backlog_frames: u64,
    pub dropped_expired_frames: u64,
    pub reset_in_flight_streams: u64,
    pub received_reset_streams: u64,
}

impl VideoQueueMetrics {
    /// 返回发送侧因积压、过期或传输中断而丢弃的视频帧总数，供 ABR 感知拥塞背压。
    pub fn total_send_drops(&self) -> u64 {
        self.dropped_backlog_frames
            .saturating_add(self.dropped_expired_frames)
            .saturating_add(self.reset_in_flight_streams)
    }
}

/// 队列中等待发送的单帧编码视频数据。
#[derive(Clone, Debug)]
pub struct QueuedVideoFrame {
    pub header: VideoFrameHeader,
    pub payload: Bytes,
    pub enqueued_at: Instant,
}

impl QueuedVideoFrame {
    /// 判断该待发帧是否为需要优先保护的 IDR 关键帧。
    pub fn is_keyframe(&self) -> bool {
        (self.header.flags & FrameFlags::KEY_FRAME) != 0
    }
}

/// 严格零积压的视频帧调度队列（纯内存状态机，可在单元与集成测试中确定性验证）。
#[derive(Debug)]
pub struct VideoFrameBacklog {
    config: VideoQueueConfig,
    pending: VecDeque<QueuedVideoFrame>,
    metrics: VideoQueueMetrics,
}

impl VideoFrameBacklog {
    /// 按给定配置创建空视频待发队列，强制上限至少为 1 避免队列失效。
    pub fn new(mut config: VideoQueueConfig) -> Self {
        config.max_pending_frames = config.max_pending_frames.max(1);
        config.keyframe_timeout_multiplier = config.keyframe_timeout_multiplier.max(1);
        Self {
            config,
            pending: VecDeque::with_capacity(config.max_pending_frames + 1),
            metrics: VideoQueueMetrics::default(),
        }
    }

    /// 返回当前队列配置快照。
    pub fn config(&self) -> VideoQueueConfig {
        self.config
    }

    /// 返回当前待发帧数量。
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// 判断当前是否无待发帧。
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// 返回累计调度与丢弃指标快照。
    pub fn metrics(&self) -> VideoQueueMetrics {
        self.metrics
    }

    /// 记录一次成功通过 QUIC Uni-Stream 发送完成的视频帧。
    pub fn record_sent(&mut self) {
        self.metrics.sent_frames = self.metrics.sent_frames.saturating_add(1);
    }

    /// 记录一次在途慢流被 `reset()` 强行中止的事件。
    pub fn record_in_flight_reset(&mut self) {
        self.metrics.reset_in_flight_streams =
            self.metrics.reset_in_flight_streams.saturating_add(1);
    }

    /// 记录一次接收端观察到对端 `reset()` 丢弃旧视频流的事件。
    pub fn record_received_reset(&mut self) {
        self.metrics.received_reset_streams = self.metrics.received_reset_streams.saturating_add(1);
    }

    /// 推入新视频帧并立即执行零积压修剪，返回本次入队被淘汰的旧帧序号列表。
    ///
    /// 策略：
    /// 1. 先清理已超时过期帧；
    /// 2. 若新帧是关键帧（IDR），立即清空队列中所有更旧的非关键帧（新 IDR 已刷新解码参考链）；
    /// 3. 若队列仍超过 `max_pending_frames`，优先淘汰最旧的非关键帧，最大限度保护关键帧；
    /// 4. 仅当队列全为关键帧且超限时才淘汰最旧关键帧。
    pub fn push(&mut self, frame: QueuedVideoFrame, now: Instant) -> Vec<u64> {
        let mut evicted = self.prune_expired(now);
        self.metrics.enqueued_frames = self.metrics.enqueued_frames.saturating_add(1);

        if frame.is_keyframe() {
            let mut retained = VecDeque::with_capacity(self.pending.len() + 1);
            while let Some(existing) = self.pending.pop_front() {
                if existing.is_keyframe() {
                    retained.push_back(existing);
                } else {
                    evicted.push(existing.header.frame_seq);
                    self.metrics.dropped_backlog_frames =
                        self.metrics.dropped_backlog_frames.saturating_add(1);
                }
            }
            self.pending = retained;
        }

        self.pending.push_back(frame);

        while self.pending.len() > self.config.max_pending_frames {
            if let Some(pos) = self.pending.iter().position(|item| !item.is_keyframe()) {
                if let Some(removed) = self.pending.remove(pos) {
                    evicted.push(removed.header.frame_seq);
                    self.metrics.dropped_backlog_frames =
                        self.metrics.dropped_backlog_frames.saturating_add(1);
                }
            } else if let Some(removed) = self.pending.pop_front() {
                evicted.push(removed.header.frame_seq);
                self.metrics.dropped_backlog_frames =
                    self.metrics.dropped_backlog_frames.saturating_add(1);
            }
        }

        evicted
    }

    /// 剔除所有超过发送时效预算的陈旧帧，返回被剔除帧的序号集合。
    pub fn prune_expired(&mut self, now: Instant) -> Vec<u64> {
        let mut expired_seqs = Vec::new();
        let mut retained = VecDeque::with_capacity(self.pending.len());
        while let Some(frame) = self.pending.pop_front() {
            let budget = self.frame_budget(&frame);
            if now.saturating_duration_since(frame.enqueued_at) > budget {
                expired_seqs.push(frame.header.frame_seq);
                self.metrics.dropped_expired_frames =
                    self.metrics.dropped_expired_frames.saturating_add(1);
            } else {
                retained.push_back(frame);
            }
        }
        self.pending = retained;
        expired_seqs
    }

    /// 弹出下一帧应当发送的有效视频帧（弹出前自动清理过期帧）。
    pub fn pop_next(&mut self, now: Instant) -> Option<QueuedVideoFrame> {
        let _ = self.prune_expired(now);
        self.pending.pop_front()
    }

    /// 判断当前待发队列是否已经饱和（需要抢占并 `reset()` 正在慢速发送的旧非关键帧流）。
    pub fn should_preempt_in_flight(&self, in_flight_is_keyframe: bool) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        if !in_flight_is_keyframe {
            // 新关键帧等待发送，或队列已积满待发帧，立即中止慢速旧 P 帧避免 bufferbloat。
            return self.pending.iter().any(QueuedVideoFrame::is_keyframe)
                || self.pending.len() >= self.config.max_pending_frames;
        }
        // 在途本身是关键帧时，只有更新的关键帧到达才抢占。
        self.pending.iter().any(QueuedVideoFrame::is_keyframe)
    }

    /// 计算单帧允许的最大滞留与传输时长预算（关键帧享受倍数保护）。
    pub fn frame_budget(&self, frame: &QueuedVideoFrame) -> Duration {
        if frame.is_keyframe() {
            self.config
                .frame_timeout
                .saturating_mul(self.config.keyframe_timeout_multiplier)
        } else {
            self.config.frame_timeout
        }
    }
}
