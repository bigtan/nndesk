//! `IrohPeerTransport` 的 `PeerTransport` 端口实现、Plane 0 未知扩展控制帧容错读取与有界关闭流程。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use bytes::Bytes;
use iroh::endpoint::{ConnectionError, VarInt};
use nndesk_application::{
    AppError,
    executor::ShutdownDeadline,
    ports::transport::{BulkStream, IncomingVideoFrame, PeerConnectionStats, PeerTransport},
};
use nndesk_domain::EndpointIdentity;
use nndesk_protocol::{
    BulkChannelKind, ControlMessage, DatagramPacket, MAX_CONTROL_FRAME_BYTES, VideoFrameHeader,
    encode_control_frame,
};
use tokio::task::JoinHandle;
use tracing::warn;

use crate::{
    bulk_stream::{IrohBulkStream, read_length_prefixed_frame},
    control_decode::{ControlFrameDecode, decode_control_frame_tolerant},
    control_plane::{BULK_STREAM_PRIORITY, await_or_abort_tasks, truncate_utf8_bytes},
    multiplexer::IrohPeerTransport,
};

const CONTROL_CLOSE_FLUSH_BUDGET: Duration = Duration::from_millis(250);
const MAX_CLOSE_REASON_BYTES: usize = 512;

impl Drop for IrohPeerTransport {
    /// 兜底释放后台任务句柄并取消令牌，防止上层直接丢弃连接对象时泄漏协程。
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.control.mark_closed_if_pending();
        self.incoming_video.close();
        self.video_hub.abort_all();
        if let Ok(mut guard) = self.tasks.try_lock() {
            for handle in guard.drain(..) {
                handle.abort();
            }
        }
    }
}

#[async_trait::async_trait]
impl PeerTransport for IrohPeerTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.remote_id.clone()
    }

    fn stats(&self) -> PeerConnectionStats {
        let mut tracker = self
            .stats_tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tracker.sample(&self.conn)
    }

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

    /// 读取下一条已知控制消息：对端新版本末尾追加的未知变体记录 `warn!` 后跳过继续读取，
    /// 绝不因前向扩展炸断整条会话；帧长超限、已知变体畸形与流 EOF 保持原有报错/结束语义。
    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        if !self.control.wait_ready().await? {
            return Ok(None);
        }
        let mut guard = self.control.recv.lock().await;
        let Some(recv) = guard.as_mut() else {
            return Ok(None);
        };
        loop {
            let Some(framed) = read_length_prefixed_frame(recv, MAX_CONTROL_FRAME_BYTES).await?
            else {
                return Ok(None);
            };
            match decode_control_frame_tolerant(&framed)? {
                ControlFrameDecode::Known(msg) => return Ok(Some(msg)),
                ControlFrameDecode::UnknownVariant(tag) => {
                    warn!(
                        variant_tag = tag,
                        frame_bytes = framed.len(),
                        "收到对端新版本扩展的未知 Plane 0 控制消息变体，已安全跳过该帧"
                    );
                }
            }
        }
    }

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

    async fn send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        self.enqueue_video_frame(header, payload, false)
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(self.incoming_video.pop().await)
    }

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

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        let mut rx = self.bulk_rx.lock().await;
        Ok(rx
            .recv()
            .await
            .map(|(kind, stream)| (kind, Box::new(stream) as Box<dyn BulkStream>)))
    }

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

        let reason_bytes = truncate_utf8_bytes(reason, MAX_CLOSE_REASON_BYTES);
        self.conn.close(VarInt::from_u32(0), reason_bytes);

        let mut handles: Vec<JoinHandle<()>> = {
            let mut guard = self.tasks.lock().await;
            std::mem::take(&mut *guard)
        };
        handles.extend(self.video_hub.drain_tasks());
        if await_or_abort_tasks(handles, budget).await {
            return Err(AppError::Timeout("关闭四平面复用后台任务超时".to_owned()));
        }
        Ok(())
    }
}
