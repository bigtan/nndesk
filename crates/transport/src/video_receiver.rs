//! Plane 2 视频 GoP 保序 Uni-Stream 接收引擎：监管入站子流读取任务，把完整帧送入按屏分槽的
//! `IncomingVideoQueue`，并驱动各屏幕独立的 `StreamReset` 500ms 周期催促自愈。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex as StdMutex};

use iroh::endpoint::{Connection, RecvStream, VarInt};
use nndesk_application::ports::transport::IncomingVideoFrame;
use nndesk_protocol::{VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader};
use tokio::{sync::Semaphore, task::JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{debug, trace, warn};

pub use crate::video_idr_demand::is_read_exact_stream_reset;
pub use crate::video_incoming_queue::{
    IncomingVideoQueue, MAX_BUFFERED_FRAMES_PER_DISPLAY, MAX_TRACKED_DISPLAYS, VideoRecvEvent,
};
use crate::{
    video_idr_demand::wait_optional_delay,
    video_queue::VideoFrameBacklog,
    video_sender::{IdrNeededCallback, VIDEO_RESET_ERROR_CODE},
};

const MAX_CONCURRENT_VIDEO_RECEIVERS: usize = 16;

/// 单条入站视频 GoP Uni-Stream 读取结束的显式分类结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoGopStreamOutcome {
    /// 对端在完整帧边界正常结束流（EOF）。
    Completed,
    /// 对端发送 `RESET_STREAM` 或在帧头/帧载荷读取中途半截断开，主控端需立即发送 `RequestIdr`。
    StreamReset {
        display_id: Option<u16>,
        partial_frame_seq: Option<u64>,
    },
    /// 收到非法帧头，本地主动拦截丢弃该子流。
    InvalidHeader,
}

/// 后台 Plane 2 视频帧接收循环：通过 `JoinSet` 监管所有入站 Uni-Stream 读取任务，
/// 在检测到 `StreamReset` 时即时通知，并在受影响屏幕未收到关键帧期间按 `500ms` 周期催促 `on_stream_reset` 自愈。
pub async fn run_video_receiver(
    conn: Connection,
    incoming_video: Arc<IncomingVideoQueue>,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    on_stream_reset: IdrNeededCallback,
    shutdown: CancellationToken,
) {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_VIDEO_RECEIVERS));
    let mut active_readers = JoinSet::new();

    loop {
        let queue_wake = incoming_video.notified();
        tokio::pin!(queue_wake);
        queue_wake.as_mut().enable();
        let reminder_delay = incoming_video.next_reset_reminder_delay(std::time::Instant::now());
        let accepted = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            Some(_) = active_readers.join_next(), if !active_readers.is_empty() => continue,
            _ = wait_optional_delay(reminder_delay), if reminder_delay.is_some() => {
                if incoming_video.poll_reset_reminder(std::time::Instant::now()) {
                    on_stream_reset();
                }
                continue;
            }
            _ = &mut queue_wake, if reminder_delay.is_none() => continue,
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
        let reset_cb = Arc::clone(&on_stream_reset);
        let cancel = shutdown.clone();
        active_readers.spawn(async move {
            let _permit = permit;
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                outcome = read_video_gop_stream(recv, Arc::clone(&queue), metrics_backlog) => {
                    if let VideoGopStreamOutcome::StreamReset { display_id, .. } = outcome {
                        queue.record_stream_reset(display_id);
                        reset_cb();
                    }
                }
            }
        });
    }

    active_readers.abort_all();
    while active_readers.join_next().await.is_some() {}
    incoming_video.close();
}

/// 读取单条入站视频 GoP Uni-Stream：循环解码 `[28B 帧头][载荷]` 直至对端正常结束（EOF），
/// 遇到 `ReadError::Reset` 或半截流断开时明确返回 `VideoGopStreamOutcome::StreamReset`！
pub async fn read_video_gop_stream(
    mut recv: RecvStream,
    incoming_video: Arc<IncomingVideoQueue>,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
) -> VideoGopStreamOutcome {
    let mut last_display_id: Option<u16> = None;
    loop {
        let mut header_buf = [0u8; VIDEO_FRAME_HEADER_SIZE];
        if let Err(err) = recv.read_exact(&mut header_buf).await {
            if is_read_exact_stream_reset(&err, true) {
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_received_reset();
                trace!(error = ?err, "入站视频 GoP Uni-Stream 在帧头阶段被 reset 或半截中断");
                return VideoGopStreamOutcome::StreamReset {
                    display_id: last_display_id,
                    partial_frame_seq: None,
                };
            }
            trace!(error = ?err, "入站视频 GoP Uni-Stream 正常结束");
            return VideoGopStreamOutcome::Completed;
        }

        let header = match VideoFrameHeader::decode(&header_buf) {
            Ok(header) => header,
            Err(err) => {
                warn!(error = %err, "收到非法 Plane 2 视频帧头，已丢弃该子流");
                let _ = recv.stop(VarInt::from_u32(VIDEO_RESET_ERROR_CODE));
                return VideoGopStreamOutcome::InvalidHeader;
            }
        };
        last_display_id = Some(header.display_id);

        let mut payload = vec![0u8; header.payload_len as usize];
        if header.payload_len > 0
            && let Err(err) = recv.read_exact(&mut payload).await
        {
            if is_read_exact_stream_reset(&err, false) {
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_received_reset();
                trace!(
                    frame_seq = header.frame_seq,
                    error = ?err,
                    "入站视频 GoP Uni-Stream 在载荷阶段被 reset 或半截断开"
                );
                return VideoGopStreamOutcome::StreamReset {
                    display_id: Some(header.display_id),
                    partial_frame_seq: Some(header.frame_seq),
                };
            }
            return VideoGopStreamOutcome::Completed;
        }

        incoming_video.push(IncomingVideoFrame { header, payload });
    }
}
