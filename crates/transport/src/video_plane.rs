//! Plane 2 视频独立 Uni-Stream 后台发送与接收引擎。
//!
//! 发送侧结合 `VideoFrameBacklog` 在超时或新帧积压抢占时调用 `SendStream::reset()` 弃旧保新；
//! 接收侧通过 `JoinSet` 受管并发消费每帧独立流，对发送端主动 `reset()` 优雅静默跳过，绝不中断连接或泄漏协程。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use bytes::Bytes;
use iroh::endpoint::{
    Connection, ReadError, ReadExactError, RecvStream, SendStream, StoppedError, VarInt,
};
use nndesk_application::ports::transport::IncomingVideoFrame;
use nndesk_domain::TransportPathKind;
use nndesk_protocol::{FrameFlags, VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader};
use tokio::{
    sync::{Notify, Semaphore},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, trace, warn};

use crate::{stats::inspect_connection_path, video_queue::VideoFrameBacklog};

pub(crate) const VIDEO_KEYFRAME_PRIORITY: i32 = 50;
pub(crate) const VIDEO_DELTA_PRIORITY: i32 = 30;
pub(crate) const VIDEO_RESET_ERROR_CODE: u32 = 0x1002;

const MAX_CONCURRENT_VIDEO_RECEIVERS: usize = 16;
const MAX_BUFFERED_INCOMING_VIDEO_FRAMES: usize = 4;

struct IncomingVideoState {
    frames: VecDeque<IncomingVideoFrame>,
    closed: bool,
}

/// 接收端有界视频帧缓冲队列：满队时优先淘汰最旧非关键帧，防止慢消费导致内存与延迟膨胀。
pub(crate) struct IncomingVideoQueue {
    state: StdMutex<IncomingVideoState>,
    notify: Notify,
}

impl IncomingVideoQueue {
    /// 创建空的有界入站视频帧队列。
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: StdMutex::new(IncomingVideoState {
                frames: VecDeque::with_capacity(MAX_BUFFERED_INCOMING_VIDEO_FRAMES + 1),
                closed: false,
            }),
            notify: Notify::new(),
        })
    }

    /// 推入完整解码输入帧，并在队满或新关键帧到达时主动修剪过期非关键帧。
    pub(crate) fn push(&self, frame: IncomingVideoFrame) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.closed {
            return;
        }
        let is_keyframe = (frame.header.flags & FrameFlags::KEY_FRAME) != 0;
        if is_keyframe {
            state
                .frames
                .retain(|existing| (existing.header.flags & FrameFlags::KEY_FRAME) != 0);
        }
        state.frames.push_back(frame);
        while state.frames.len() > MAX_BUFFERED_INCOMING_VIDEO_FRAMES {
            if let Some(pos) = state
                .frames
                .iter()
                .position(|existing| (existing.header.flags & FrameFlags::KEY_FRAME) == 0)
            {
                let _ = state.frames.remove(pos);
            } else {
                let _ = state.frames.pop_front();
            }
        }
        drop(state);
        self.notify.notify_one();
    }

    /// 标记入站队列关闭并唤醒所有已注册的等待者。
    pub(crate) fn close(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.closed = true;
        drop(state);
        self.notify.notify_waiters();
    }

    /// 等待并弹出下一帧视频包；加锁检查前先 `enable()` 注册 waiter，彻底消除 `notify_waiters` 唤醒丢失死锁。
    pub(crate) async fn pop(&self) -> Option<IncomingVideoFrame> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // 必须在读取 `closed` 之前将 waiter 注册到链表，确保并发 `close()` 绝不会丢通知。
            notified.as_mut().enable();
            {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(frame) = state.frames.pop_front() {
                    return Some(frame);
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

/// 单帧视频流发送阶段所需上下文，聚合抢占通知、时效预算与取消令牌避免过长参数列表。
pub struct VideoWriteGuard<'a> {
    pub budget: Duration,
    pub is_keyframe: bool,
    pub backlog: &'a Arc<StdMutex<VideoFrameBacklog>>,
    pub preempt_notify: &'a Arc<Notify>,
    pub shutdown: &'a CancellationToken,
}

/// 单帧视频受控写入结果：用于驱动发送循环记录成功、`reset()` 弃旧或连接退出。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoWriteOutcome {
    Sent,
    Reset,
    ConnectionClosed,
}

/// 后台 Plane 2 视频帧零积压发送循环：每帧独立 Uni-Stream，超时或新帧积压抢占时立即 `reset()`。
pub(crate) async fn run_video_sender(
    conn: Connection,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    shutdown: CancellationToken,
) {
    let reset_code = VarInt::from_u32(VIDEO_RESET_ERROR_CODE);
    loop {
        let wake = video_notify.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();

        let link_snap = inspect_connection_path(&conn);
        let next_frame = {
            let mut guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.update_link_state(
                Duration::from_millis(u64::from(link_snap.rtt_ms)),
                link_snap.path_kind,
            );
            guard.pop_next(Instant::now())
        };

        let Some(frame) = next_frame else {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                _ = wake => continue,
            }
        };

        let is_keyframe = frame.is_keyframe();
        let budget = {
            let guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.frame_budget(&frame)
        };
        let remaining = budget.saturating_sub(frame.enqueued_at.elapsed());
        if remaining.is_zero() {
            let mut guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = guard.prune_expired(Instant::now());
            guard.record_in_flight_reset();
            continue;
        }

        let header_bytes = match frame.header.to_bytes() {
            Ok(bytes) => bytes,
            Err(err) => {
                warn!(error = %err, "视频帧头编码失败，已跳过");
                continue;
            }
        };

        let open_res = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            res = tokio::time::timeout(remaining, conn.open_uni()) => res,
        };
        let mut send = match open_res {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => {
                debug!(error = %err, "打开 Plane 2 视频 Uni-Stream 失败，退出发送循环");
                break;
            }
            Err(_) => {
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_in_flight_reset();
                continue;
            }
        };

        let priority = if is_keyframe {
            VIDEO_KEYFRAME_PRIORITY
        } else {
            VIDEO_DELTA_PRIORITY
        };
        let _ = send.set_priority(priority);

        let write_budget = budget.saturating_sub(frame.enqueued_at.elapsed());
        if write_budget.is_zero() {
            let _ = send.reset(reset_code);
            backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .record_in_flight_reset();
            continue;
        }

        // 在中继、建链中、跨网高 RTT（>= 20ms）或发送关键帧时，严格等待对端 QUIC 确认本帧送达（`send.stopped()`）
        // 再发送下一帧，彻底杜绝将数十条 4K Uni-Stream 塞满 16MiB QUIC 发送窗引发数秒 bufferbloat 并饿死 QNT 打洞信令。
        let await_delivery = is_keyframe
            || matches!(
                link_snap.path_kind,
                TransportPathKind::Relay | TransportPathKind::Connecting
            )
            || link_snap.rtt_ms >= 20;

        let ctx = VideoWriteGuard {
            budget: write_budget,
            is_keyframe,
            backlog: &backlog,
            preempt_notify: &preempt_notify,
            shutdown: &shutdown,
        };
        let outcome = send_single_video_stream(
            &mut send,
            &header_bytes,
            &frame.payload,
            frame.enqueued_at,
            budget,
            await_delivery,
            ctx,
        )
        .await;

        match outcome {
            VideoWriteOutcome::Sent => {
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_sent();
            }
            VideoWriteOutcome::Reset => {
                let _ = send.reset(reset_code);
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_in_flight_reset();
            }
            VideoWriteOutcome::ConnectionClosed => {
                let _ = send.reset(reset_code);
                break;
            }
        }
    }
}

/// 在单帧超时预算与抢占信号约束下，将 24 字节视频头与载荷写入独立 Uni-Stream 并收尾；
/// 当 `await_delivery == true` 时继续等待对端 QUIC ACK（`send.stopped()`），实现真实网络背压与零缓冲膨胀。
async fn send_single_video_stream(
    send: &mut SendStream,
    header_bytes: &[u8; VIDEO_FRAME_HEADER_SIZE],
    payload: &Bytes,
    enqueued_at: Instant,
    total_budget: Duration,
    await_delivery: bool,
    guard: VideoWriteGuard<'_>,
) -> VideoWriteOutcome {
    let backlog = guard.backlog;
    let preempt_notify = guard.preempt_notify;
    let shutdown = guard.shutdown;

    let write_outcome = {
        let write_fut = async {
            send.write_all(header_bytes).await?;
            send.write_all(payload).await?;
            let _ = send.finish();
            Ok::<(), iroh::endpoint::WriteError>(())
        };
        execute_guarded_video_write(write_fut, guard, |err| {
            matches!(err, iroh::endpoint::WriteError::ConnectionLost(_))
        })
        .await
    };

    if write_outcome != VideoWriteOutcome::Sent || !await_delivery {
        return write_outcome;
    }

    let ack_remaining = total_budget.saturating_sub(enqueued_at.elapsed());
    if ack_remaining.is_zero() {
        return VideoWriteOutcome::Reset;
    }

    await_stream_delivery_ack(send, ack_remaining, backlog, preempt_notify, shutdown).await
}

/// 等待对端确认接收整条视频 Uni-Stream（`SendStream::stopped()`），受剩余帧预算与新 IDR 抢占保护。
///
/// 仅在“已有首帧且队列出现更新的 IDR”或预算耗尽时中止等待，避免普通 P 帧入队误杀正常传输中的帧。
async fn await_stream_delivery_ack(
    send: &mut SendStream,
    remaining_budget: Duration,
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    preempt_notify: &Arc<Notify>,
    shutdown: &CancellationToken,
) -> VideoWriteOutcome {
    let deadline = tokio::time::sleep(remaining_budget);
    tokio::pin!(deadline);
    let stopped_fut = send.stopped();
    tokio::pin!(stopped_fut);

    loop {
        let preempted = preempt_notify.notified();
        tokio::pin!(preempted);
        preempted.as_mut().enable();

        let should_preempt = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .should_preempt_awaiting_ack();
        if should_preempt {
            return VideoWriteOutcome::Reset;
        }

        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return VideoWriteOutcome::ConnectionClosed,
            res = &mut stopped_fut => {
                return match res {
                    Ok(None) => VideoWriteOutcome::Sent,
                    Ok(Some(_stop_code)) => VideoWriteOutcome::Reset,
                    Err(StoppedError::ConnectionLost(_)) => VideoWriteOutcome::ConnectionClosed,
                    Err(_) => VideoWriteOutcome::Reset,
                };
            }
            _ = &mut deadline => return VideoWriteOutcome::Reset,
            _ = preempted => {
                let preempt_now = backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .should_preempt_awaiting_ack();
                if preempt_now {
                    return VideoWriteOutcome::Reset;
                }
            }
        }
    }
}

/// 在单帧动态预算、队列抢占信号与取消令牌约束下执行任意异步视频写入 Future。
///
/// 每次循环均先 `enable()` 抢占 waiter 再检查 `should_preempt_in_flight`，彻底消除唤醒丢失窗口。
pub async fn execute_guarded_video_write<F, E>(
    write_fut: F,
    guard: VideoWriteGuard<'_>,
    is_connection_lost: impl Fn(&E) -> bool,
) -> VideoWriteOutcome
where
    F: std::future::Future<Output = Result<(), E>>,
{
    let deadline = tokio::time::sleep(guard.budget);
    tokio::pin!(deadline);
    tokio::pin!(write_fut);

    loop {
        let preempted = guard.preempt_notify.notified();
        tokio::pin!(preempted);
        preempted.as_mut().enable();

        let already_preempted = guard
            .backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .should_preempt_in_flight(guard.is_keyframe);
        if already_preempted {
            return VideoWriteOutcome::Reset;
        }

        tokio::select! {
            biased;
            _ = guard.shutdown.cancelled() => return VideoWriteOutcome::ConnectionClosed,
            res = &mut write_fut => {
                return match res {
                    Ok(()) => VideoWriteOutcome::Sent,
                    Err(ref err) if is_connection_lost(err) => {
                        VideoWriteOutcome::ConnectionClosed
                    }
                    Err(_) => VideoWriteOutcome::Reset,
                };
            }
            _ = &mut deadline => return VideoWriteOutcome::Reset,
            _ = preempted => {
                let should_preempt = guard
                    .backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .should_preempt_in_flight(guard.is_keyframe);
                if should_preempt {
                    return VideoWriteOutcome::Reset;
                }
            }
        }
    }
}

/// 后台 Plane 2 视频帧接收循环：通过 `JoinSet` 监管所有入站 Uni-Stream 读取任务，确保关闭零协程残留。
pub(crate) async fn run_video_receiver(
    conn: Connection,
    incoming_video: Arc<IncomingVideoQueue>,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    shutdown: CancellationToken,
) {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_VIDEO_RECEIVERS));
    let mut active_readers = JoinSet::new();

    loop {
        let accepted = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            Some(_) = active_readers.join_next(), if !active_readers.is_empty() => continue,
            res = conn.accept_uni() => res,
        };
        let recv = match accepted {
            Ok(stream) => stream,
            Err(err) => {
                debug!(error = %err, "Plane 2 视频 Uni-Stream 接收循环退出");
                break;
            }
        };

        let permit = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            res = Arc::clone(&permits).acquire_owned() => match res {
                Ok(permit) => permit,
                Err(_) => break,
            },
        };

        let queue = Arc::clone(&incoming_video);
        let metrics_backlog = Arc::clone(&backlog);
        let cancel = shutdown.clone();
        active_readers.spawn(async move {
            let _permit = permit;
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                _ = read_single_video_stream(recv, queue, metrics_backlog) => {}
            }
        });
    }

    active_readers.abort_all();
    while active_readers.join_next().await.is_some() {}
    incoming_video.close();
}

/// 读取单条入站视频 Uni-Stream：校验 24 字节头与载荷，遇到发送端拥塞 `reset()` 时安静丢弃。
async fn read_single_video_stream(
    mut recv: RecvStream,
    incoming_video: Arc<IncomingVideoQueue>,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
) {
    let mut header_buf = [0u8; VIDEO_FRAME_HEADER_SIZE];
    if let Err(err) = recv.read_exact(&mut header_buf).await {
        if matches!(err, ReadExactError::ReadError(ReadError::Reset(_))) {
            backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .record_received_reset();
            trace!("入站视频 Uni-Stream 在帧头阶段被对端 reset 丢弃");
        }
        return;
    }

    let header = match VideoFrameHeader::decode(&header_buf) {
        Ok(header) => header,
        Err(err) => {
            warn!(error = %err, "收到非法 Plane 2 视频帧头，已丢弃该子流");
            let _ = recv.stop(VarInt::from_u32(VIDEO_RESET_ERROR_CODE));
            return;
        }
    };

    let mut payload = vec![0u8; header.payload_len as usize];
    if header.payload_len > 0
        && let Err(err) = recv.read_exact(&mut payload).await
    {
        if matches!(err, ReadExactError::ReadError(ReadError::Reset(_))) {
            backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .record_received_reset();
            trace!(
                frame_seq = header.frame_seq,
                "入站视频 Uni-Stream 在载荷阶段被对端 reset 丢弃"
            );
        }
        return;
    }

    incoming_video.push(IncomingVideoFrame { header, payload });
}
