//! 四平面 QUIC 复用器（`IrohPeerTransport`）：
//! - Plane 0（优先级 100）：最高优可靠控制 Bi-Stream（4 字节长度前缀 + `postcard`）；
//! - Plane 1（QUIC Datagrams）：高频鼠标移动 / Opus 音频 / RTT 探测，不阻塞控制流；
//! - Plane 2（优先级 50/30）：每帧独立 Uni-Stream + 零积压队列（拥塞超限/超时 `reset()` 弃旧保新，优先保护关键帧）；
//! - Plane 3（优先级 -10）：低优独立批量 Bi-Streams（文件传输 / 端口映射 / 远端终端），严禁抢占画面与键鼠。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use bytes::Bytes;
use iroh::endpoint::{Connection, ConnectionError, RecvStream, SendStream, VarInt};
use nndesk_application::{
    AppError,
    executor::ShutdownDeadline,
    ports::transport::{BulkStream, IncomingVideoFrame, PeerConnectionStats, PeerTransport},
};
use nndesk_domain::EndpointIdentity;
use nndesk_protocol::{
    BulkChannelKind, ControlMessage, DatagramPacket, MAX_CONTROL_FRAME_BYTES, ProtocolError,
    VideoFrameHeader, decode_control_frame, encode_control_frame,
};
use tokio::{
    sync::{Mutex, Notify, mpsc, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    bulk_stream::{IrohBulkStream, read_length_prefixed_frame},
    stats::ConnectionStatsTracker,
    video_plane::{IncomingVideoQueue, run_video_receiver, run_video_sender},
    video_queue::{QueuedVideoFrame, VideoFrameBacklog, VideoQueueConfig, VideoQueueMetrics},
};

const STREAM_TAG_CONTROL: u8 = 0x00;

const CONTROL_STREAM_PRIORITY: i32 = 100;
const BULK_STREAM_PRIORITY: i32 = -10;

const INVALID_STREAM_TAG_ERROR_CODE: u32 = 0x1003;
const BULK_OVERLOAD_ERROR_CODE: u32 = 0x1004;
const BULK_ACCEPT_QUEUE_CAPACITY: usize = 32;
const BI_STREAM_TAG_READ_TIMEOUT: Duration = Duration::from_secs(2);
const BULK_ENQUEUE_TIMEOUT: Duration = Duration::from_secs(1);
const CONTROL_CLOSE_FLUSH_BUDGET: Duration = Duration::from_millis(250);
const MAX_CLOSE_REASON_BYTES: usize = 512;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ControlState {
    Pending,
    Ready,
    Closed,
}

struct ControlPlane {
    send: Mutex<Option<SendStream>>,
    recv: Mutex<Option<RecvStream>>,
    ready_tx: watch::Sender<ControlState>,
    ready_rx: watch::Receiver<ControlState>,
}

impl ControlPlane {
    /// 构造尚未完成首条控制流绑定的被动端控制平面。
    fn pending() -> Arc<Self> {
        let (ready_tx, ready_rx) = watch::channel(ControlState::Pending);
        Arc::new(Self {
            send: Mutex::new(None),
            recv: Mutex::new(None),
            ready_tx,
            ready_rx,
        })
    }

    /// 使用主动端已打开的控制流构造立即可用的控制平面。
    fn ready(send: SendStream, recv: RecvStream) -> Arc<Self> {
        let (ready_tx, ready_rx) = watch::channel(ControlState::Ready);
        Arc::new(Self {
            send: Mutex::new(Some(send)),
            recv: Mutex::new(Some(recv)),
            ready_tx,
            ready_rx,
        })
    }

    /// 绑定入站首条控制流并唤醒所有等待中的控制面收发调用。
    async fn attach_incoming(&self, send: SendStream, recv: RecvStream) -> bool {
        if *self.ready_rx.borrow() != ControlState::Pending {
            return false;
        }
        {
            let mut send_guard = self.send.lock().await;
            let mut recv_guard = self.recv.lock().await;
            if send_guard.is_some() || recv_guard.is_some() {
                return false;
            }
            *send_guard = Some(send);
            *recv_guard = Some(recv);
        }
        let _ = self.ready_tx.send(ControlState::Ready);
        true
    }

    /// 仅当控制流尚未建立（`Pending`）时标记关闭以唤醒等待者；
    /// 已进入 `Ready` 的控制流保持可读，确保对端 `CONNECTION_CLOSE` 到达后仍能完整排空接收缓冲中的末条消息。
    fn mark_closed_if_pending(&self) {
        self.ready_tx.send_if_modified(|state| {
            if *state == ControlState::Pending {
                *state = ControlState::Closed;
                true
            } else {
                false
            }
        });
    }

    /// 等待控制流就绪；若连接在控制流建立前关闭则返回 `Ok(false)`。
    async fn wait_ready(&self) -> Result<bool, AppError> {
        let mut rx = self.ready_rx.clone();
        loop {
            let state = *rx.borrow_and_update();
            match state {
                ControlState::Ready => return Ok(true),
                ControlState::Closed => return Ok(false),
                ControlState::Pending => {
                    if rx.changed().await.is_err() {
                        return Ok(false);
                    }
                }
            }
        }
    }
}

/// 基于单条 Iroh `Connection` 的四平面 QUIC 复用传输适配器。
pub struct IrohPeerTransport {
    conn: Connection,
    remote_id: EndpointIdentity,
    control: Arc<ControlPlane>,
    video_backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    incoming_video: Arc<IncomingVideoQueue>,
    bulk_rx: Mutex<mpsc::Receiver<(BulkChannelKind, IrohBulkStream)>>,
    stats_tracker: StdMutex<ConnectionStatsTracker>,
    shutdown: CancellationToken,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl IrohPeerTransport {
    /// 主动端（`connect`）初始化四平面复用器：立即建立高优先级 Plane 0 控制流并写入首字节路由标签。
    pub(crate) async fn from_initiator(
        conn: Connection,
        video_config: VideoQueueConfig,
        deadline: ShutdownDeadline,
    ) -> Result<Self, AppError> {
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return Err(AppError::Timeout(
                "初始化 Plane 0 控制流前已超过截止时间".to_owned(),
            ));
        }
        let (mut send, recv) = tokio::time::timeout(remaining, conn.open_bi())
            .await
            .map_err(|_| AppError::Timeout("打开 Plane 0 控制流超时".to_owned()))?
            .map_err(|err| AppError::Transport(format!("打开 Plane 0 控制流失败：{err}")))?;
        let _ = send.set_priority(CONTROL_STREAM_PRIORITY);
        tokio::time::timeout(
            deadline.remaining().max(Duration::from_millis(50)),
            send.write_all(&[STREAM_TAG_CONTROL]),
        )
        .await
        .map_err(|_| AppError::Timeout("写入 Plane 0 控制流标识超时".to_owned()))?
        .map_err(|err| AppError::Transport(format!("写入 Plane 0 控制流标识失败：{err}")))?;

        let control = ControlPlane::ready(send, recv);
        Self::spawn_with_control(conn, control, video_config)
    }

    /// 被动端（`accept`）初始化四平面复用器：后台分派器自动识别首条控制流与后续批量子流。
    pub(crate) fn from_acceptor(
        conn: Connection,
        video_config: VideoQueueConfig,
    ) -> Result<Self, AppError> {
        let control = ControlPlane::pending();
        Self::spawn_with_control(conn, control, video_config)
    }

    /// 组装四平面状态并拉起后台 Bi-Stream 路由、视频零积压发送与视频接收三个协作任务。
    fn spawn_with_control(
        conn: Connection,
        control: Arc<ControlPlane>,
        video_config: VideoQueueConfig,
    ) -> Result<Self, AppError> {
        let remote_id = EndpointIdentity::parse(conn.remote_id().to_string())?;
        let video_backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(video_config)));
        let video_notify = Arc::new(Notify::new());
        let preempt_notify = Arc::new(Notify::new());
        let incoming_video = IncomingVideoQueue::new();
        let (bulk_tx, bulk_rx) = mpsc::channel(BULK_ACCEPT_QUEUE_CAPACITY);
        let shutdown = CancellationToken::new();

        let bi_task = tokio::spawn(run_bi_stream_router(
            conn.clone(),
            Arc::clone(&control),
            bulk_tx,
            shutdown.clone(),
        ));
        let video_send_task = tokio::spawn(run_video_sender(
            conn.clone(),
            Arc::clone(&video_backlog),
            Arc::clone(&video_notify),
            Arc::clone(&preempt_notify),
            shutdown.clone(),
        ));
        let video_recv_task = tokio::spawn(run_video_receiver(
            conn.clone(),
            Arc::clone(&incoming_video),
            Arc::clone(&video_backlog),
            shutdown.clone(),
        ));

        let stats_tracker = StdMutex::new(ConnectionStatsTracker::new(&conn));
        Ok(Self {
            conn,
            remote_id,
            control,
            video_backlog,
            video_notify,
            preempt_notify,
            incoming_video,
            bulk_rx: Mutex::new(bulk_rx),
            stats_tracker,
            shutdown,
            tasks: Mutex::new(vec![bi_task, video_send_task, video_recv_task]),
        })
    }

    /// 返回 Plane 2 视频零积压队列的实时调度与拥塞丢帧指标，供 ABR 与测试观测。
    pub fn video_queue_metrics(&self) -> VideoQueueMetrics {
        self.video_backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .metrics()
    }

    /// 返回底层 Iroh `Connection` 的只读引用，供上层按需观测原始路径事件或诊断信息。
    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

impl Drop for IrohPeerTransport {
    /// 兜底释放后台任务句柄并取消令牌，防止上层直接丢弃连接对象时泄漏协程。
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.control.mark_closed_if_pending();
        self.incoming_video.close();
        self.video_notify.notify_waiters();
        self.preempt_notify.notify_waiters();
        if let Ok(mut guard) = self.tasks.try_lock() {
            for handle in guard.drain(..) {
                handle.abort();
            }
        }
    }
}

#[async_trait::async_trait]
impl PeerTransport for IrohPeerTransport {
    /// 返回经 TLS 1.3 证书公钥校验后的对端节点标识。
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.remote_id.clone()
    }

    /// 实时采样当前活跃传输路径类型、RTT、丢包率与上下行吞吐率。
    fn stats(&self) -> PeerConnectionStats {
        let mut tracker = self
            .stats_tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tracker.sample(&self.conn)
    }

    /// Plane 0：发送最高优先级可靠控制消息（4 字节长度前缀 + `postcard`）。
    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        if !self.control.wait_ready().await? {
            return Err(AppError::Transport("Plane 0 控制通道已关闭".to_owned()));
        }
        let encoded = encode_control_frame(message)?;
        let mut guard = self.control.send.lock().await;
        let send = guard
            .as_mut()
            .ok_or_else(|| AppError::Transport("Plane 0 控制发送流不可用".to_owned()))?;
        send.write_all(&encoded)
            .await
            .map_err(|err| AppError::Transport(format!("发送 Plane 0 控制消息失败：{err}")))
    }

    /// Plane 0：接收下一条可靠控制消息；连接正常关闭返回 `Ok(None)`。
    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        if !self.control.wait_ready().await? {
            return Ok(None);
        }
        let mut guard = self.control.recv.lock().await;
        let Some(recv) = guard.as_mut() else {
            return Ok(None);
        };
        let Some(framed) = read_length_prefixed_frame(recv, MAX_CONTROL_FRAME_BYTES).await? else {
            return Ok(None);
        };
        let msg = decode_control_frame(&framed)?;
        Ok(Some(msg))
    }

    /// Plane 1：非阻塞发送超低延迟 QUIC Datagram，绝不阻塞控制流与编码线程。
    async fn send_datagram(&self, packet: &DatagramPacket) -> Result<(), AppError> {
        let encoded = packet.to_bytes()?;
        if let Some(max_size) = self.conn.max_datagram_size()
            && encoded.len() > max_size
        {
            return Err(AppError::Transport(format!(
                "Datagram 长度 {} 超过当前连接 Path MTU 上限 {}",
                encoded.len(),
                max_size
            )));
        }
        self.conn
            .send_datagram(Bytes::from(encoded))
            .map_err(|err| AppError::Transport(format!("发送 Plane 1 Datagram 失败：{err}")))
    }

    /// Plane 1：接收下一条 QUIC Datagram；连接关闭返回 `Ok(None)`。
    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        match self.conn.read_datagram().await {
            Ok(raw) => {
                let packet = DatagramPacket::decode(&raw)?;
                Ok(Some(packet))
            }
            Err(ConnectionError::ApplicationClosed(_) | ConnectionError::LocallyClosed) => Ok(None),
            Err(err) => Err(AppError::Transport(format!(
                "接收 Plane 1 Datagram 失败：{err}"
            ))),
        }
    }

    /// Plane 2：将编码视频帧压入零积压队列并触发独立 Uni-Stream 发送，积压超限时立即淘汰/抢占旧帧。
    async fn send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        header.validate()?;
        if header.payload_len as usize != payload.len() {
            return Err(AppError::Protocol(ProtocolError::InvalidPayload {
                reason: format!(
                    "视频帧头声明长度 {} 与实际载荷长度 {} 不一致",
                    header.payload_len,
                    payload.len()
                ),
            }));
        }
        if self.shutdown.is_cancelled() || self.conn.close_reason().is_some() {
            return Err(AppError::Transport(
                "连接已关闭，无法继续发送视频帧".to_owned(),
            ));
        }

        let frame = QueuedVideoFrame {
            header: *header,
            payload: Bytes::copy_from_slice(payload),
            enqueued_at: Instant::now(),
        };
        let (evicted, should_preempt) = {
            let mut backlog = self
                .video_backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let evicted = backlog.push(frame, Instant::now());
            let should_preempt = backlog.should_preempt_in_flight(false);
            (evicted, should_preempt)
        };
        if !evicted.is_empty() {
            debug!(
                dropped_count = evicted.len(),
                dropped_seqs = ?evicted,
                "Plane 2 视频零积压队列淘汰旧帧"
            );
        }
        if should_preempt {
            self.preempt_notify.notify_waiters();
        }
        self.video_notify.notify_one();
        Ok(())
    }

    /// Plane 2：接收下一帧解码输入视频包；连接关闭且队列排空返回 `Ok(None)`。
    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(self.incoming_video.pop().await)
    }

    /// Plane 3：打开一条低优先级独立 Bi-Stream 并写入业务子通道路由首字节。
    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        let (mut send, recv) = self
            .conn
            .open_bi()
            .await
            .map_err(|err| AppError::Transport(format!("打开 Plane 3 批量子流失败：{err}")))?;
        let _ = send.set_priority(BULK_STREAM_PRIORITY);
        send.write_all(&[kind as u8])
            .await
            .map_err(|err| AppError::Transport(format!("写入 Plane 3 子通道标识失败：{err}")))?;
        Ok(Box::new(IrohBulkStream::new(send, recv)))
    }

    /// Plane 3：接受对端打开的低优先级批量子流；连接关闭返回 `Ok(None)`。
    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        let mut rx = self.bulk_rx.lock().await;
        Ok(rx
            .recv()
            .await
            .map(|(kind, stream)| (kind, Box::new(stream) as Box<dyn BulkStream>)))
    }

    /// 在给定绝对截止时间内优雅关闭连接与全部后台协程，杜绝僵尸任务残留。
    ///
    /// 先在有界短预算内刷空并等待 Plane 0 控制流 FIN 被对端 QUIC 栈确认，再下发 `CONNECTION_CLOSE`，
    /// 确保断开前最后一条控制消息（如 `AuthResult` 拒绝原因、`ReleaseAllModifiers`、`SessionClosing`）
    /// 稳定送达对端而不被 `CONNECTION_CLOSE` 抢跑截断。
    async fn close(&self, reason: &str, deadline: Instant) -> Result<(), AppError> {
        let budget = ShutdownDeadline::at(deadline);
        let flush_deadline =
            ShutdownDeadline::from_timeout(CONTROL_CLOSE_FLUSH_BUDGET).earlier(budget);
        if !flush_deadline.is_expired()
            && let Ok(mut send_guard) =
                tokio::time::timeout(flush_deadline.remaining(), self.control.send.lock()).await
            && let Some(send) = send_guard.as_mut()
        {
            let _ = send.finish();
            let stopped_budget = flush_deadline.remaining();
            if !stopped_budget.is_zero() {
                let _ = tokio::time::timeout(stopped_budget, send.stopped()).await;
            }
        }

        self.shutdown.cancel();
        self.control.mark_closed_if_pending();
        self.incoming_video.close();
        self.video_notify.notify_waiters();
        self.preempt_notify.notify_waiters();

        let reason_bytes = truncate_utf8_bytes(reason, MAX_CLOSE_REASON_BYTES);
        self.conn.close(VarInt::from_u32(0), reason_bytes);

        let handles: Vec<JoinHandle<()>> = {
            let mut guard = self.tasks.lock().await;
            std::mem::take(&mut *guard)
        };
        let mut timed_out = false;
        for handle in handles {
            let abort_handle = handle.abort_handle();
            let remaining = budget.remaining();
            if remaining.is_zero() || timed_out {
                abort_handle.abort();
                continue;
            }
            if tokio::time::timeout(remaining, handle).await.is_err() {
                abort_handle.abort();
                timed_out = true;
            }
        }
        if timed_out {
            return Err(AppError::Timeout("关闭四平面复用后台任务超时".to_owned()));
        }
        Ok(())
    }
}

/// 后台路由所有入站 Bi-Stream：首字节 `0x00` 交给 Plane 0 控制面，`1/2/3` 分发给 Plane 3 批量子流。
async fn run_bi_stream_router(
    conn: Connection,
    control: Arc<ControlPlane>,
    bulk_tx: mpsc::Sender<(BulkChannelKind, IrohBulkStream)>,
    shutdown: CancellationToken,
) {
    loop {
        let accepted = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            res = conn.accept_bi() => res,
        };
        let (mut send, mut recv) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                debug!(error = %err, "Bi-Stream 接收循环退出");
                break;
            }
        };

        let mut tag = [0u8; 1];
        let read_res = tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                let _ = send.reset(VarInt::from_u32(INVALID_STREAM_TAG_ERROR_CODE));
                break;
            }
            res = tokio::time::timeout(BI_STREAM_TAG_READ_TIMEOUT, recv.read_exact(&mut tag)) => res,
        };
        match read_res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                debug!(error = %err, "读取入站 Bi-Stream 路由标签失败，忽略该子流");
                let _ = send.reset(VarInt::from_u32(INVALID_STREAM_TAG_ERROR_CODE));
                let _ = recv.stop(VarInt::from_u32(INVALID_STREAM_TAG_ERROR_CODE));
                continue;
            }
            Err(_) => {
                warn!("入站半开 Bi-Stream 读取首字节路由标签超时，立即 reset 防止阻塞");
                let _ = send.reset(VarInt::from_u32(INVALID_STREAM_TAG_ERROR_CODE));
                let _ = recv.stop(VarInt::from_u32(INVALID_STREAM_TAG_ERROR_CODE));
                continue;
            }
        }

        if tag[0] == STREAM_TAG_CONTROL {
            let _ = send.set_priority(CONTROL_STREAM_PRIORITY);
            if !control.attach_incoming(send, recv).await {
                warn!("收到重复的 Plane 0 控制流，已忽略");
            }
            continue;
        }

        match BulkChannelKind::from_byte(tag[0]) {
            Ok(kind) => {
                let _ = send.set_priority(BULK_STREAM_PRIORITY);
                let permit = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => {
                        let _ = send.reset(VarInt::from_u32(BULK_OVERLOAD_ERROR_CODE));
                        break;
                    }
                    res = tokio::time::timeout(BULK_ENQUEUE_TIMEOUT, bulk_tx.reserve()) => match res {
                        Ok(Ok(permit)) => permit,
                        Ok(Err(_)) => {
                            let _ = send.reset(VarInt::from_u32(BULK_OVERLOAD_ERROR_CODE));
                            break;
                        }
                        Err(_) => {
                            warn!(?kind, "Plane 3 批量子流接收队列持续满载，立即 reset 拒绝过载子流");
                            let _ = send.reset(VarInt::from_u32(BULK_OVERLOAD_ERROR_CODE));
                            let _ = recv.stop(VarInt::from_u32(BULK_OVERLOAD_ERROR_CODE));
                            continue;
                        }
                    },
                };
                permit.send((kind, IrohBulkStream::new(send, recv)));
            }
            Err(err) => {
                warn!(tag = tag[0], error = %err, "收到未知 Bi-Stream 路由标签，立即 reset");
                let _ = send.reset(VarInt::from_u32(INVALID_STREAM_TAG_ERROR_CODE));
                let _ = recv.stop(VarInt::from_u32(INVALID_STREAM_TAG_ERROR_CODE));
            }
        }
    }
    control.mark_closed_if_pending();
}

/// 按 UTF-8 字符边界安全截断连接关闭原因字节切片，确保可装入单个 QUIC 关闭帧。
fn truncate_utf8_bytes(reason: &str, max_bytes: usize) -> &[u8] {
    if reason.len() <= max_bytes {
        return reason.as_bytes();
    }
    let mut end = max_bytes;
    while end > 0 && !reason.is_char_boundary(end) {
        end -= 1;
    }
    &reason.as_bytes()[..end]
}
