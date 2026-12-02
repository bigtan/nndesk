//! Plane 3 低优先级批量子流适配器与长度前缀帧读写辅助。
//!
//! 读写双方分别持有独立的 `SendStream` 与 `RecvStream` 异步锁，支持文件传输、端口映射和远端终端全双工并发。
//!
//! @author kongweiguang

use iroh::endpoint::{ReadError, ReadExactError, RecvStream, SendStream};
use nndesk_application::{AppError, ports::transport::BulkStream};
use nndesk_protocol::{
    BulkFrame, MAX_BULK_FRAME_BYTES, ProtocolError, decode_bulk_frame, encode_bulk_frame,
};
use tokio::sync::Mutex;

const LENGTH_PREFIX_BYTES: usize = 4;

/// 基于 Iroh 独立低优先级 Bi-Stream 的 Plane 3 批量子流实现。
pub struct IrohBulkStream {
    send: Mutex<SendStream>,
    recv: Mutex<RecvStream>,
}

impl IrohBulkStream {
    /// 使用已完成路由首字节交换并设置低优先级的双工流构造批量子流句柄。
    pub(crate) fn new(send: SendStream, recv: RecvStream) -> Self {
        Self {
            send: Mutex::new(send),
            recv: Mutex::new(recv),
        }
    }
}

#[async_trait::async_trait]
impl BulkStream for IrohBulkStream {
    /// 将 `BulkFrame` 编码为 4 字节大端长度前缀帧并写入独立发送流。
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        let encoded = encode_bulk_frame(frame)?;
        let mut send = self.send.lock().await;
        send.write_all(&encoded)
            .await
            .map_err(|err| AppError::Transport(format!("发送批量流帧失败：{err}")))
    }

    /// 从独立接收流读取下一条完整 `BulkFrame`；对端优雅关闭返回 `Ok(None)`。
    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        let mut recv = self.recv.lock().await;
        let Some(framed) = read_length_prefixed_frame(&mut recv, MAX_BULK_FRAME_BYTES).await?
        else {
            return Ok(None);
        };
        let frame = decode_bulk_frame(&framed)?;
        Ok(Some(frame))
    }

    /// 优雅结束批量子流的发送半部（重复关闭视为幂等成功）。
    async fn close(&self) -> Result<(), AppError> {
        let mut send = self.send.lock().await;
        let _ = send.finish();
        Ok(())
    }
}

/// 从 QUIC `RecvStream` 安全读取单条 4 字节大端长度前缀帧（返回包含前缀的完整缓冲区）。
///
/// 在分配正文缓冲前强制检查 `max_payload_bytes`，防止恶意长度字段诱发 OOM；
/// 仅在帧边界恰好读到流结束或连接关闭时返回 `Ok(None)`，半包截断严格报错。
pub(crate) async fn read_length_prefixed_frame(
    recv: &mut RecvStream,
    max_payload_bytes: usize,
) -> Result<Option<Vec<u8>>, AppError> {
    let mut prefix = [0u8; LENGTH_PREFIX_BYTES];
    match recv.read_exact(&mut prefix).await {
        Ok(()) => {}
        Err(ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(ReadExactError::FinishedEarly(read)) => {
            return Err(AppError::Protocol(ProtocolError::BufferTooShort {
                expected: LENGTH_PREFIX_BYTES,
                actual: read,
            }));
        }
        Err(ReadExactError::ReadError(err)) => {
            if is_graceful_stream_close(&err) {
                return Ok(None);
            }
            return Err(AppError::Transport(format!("读取流帧长度前缀失败：{err}")));
        }
    }

    let payload_len = u32::from_be_bytes(prefix) as usize;
    if payload_len > max_payload_bytes {
        return Err(AppError::Protocol(ProtocolError::PayloadTooLarge {
            max: max_payload_bytes,
            actual: payload_len,
        }));
    }

    let mut framed = vec![0u8; LENGTH_PREFIX_BYTES + payload_len];
    framed[..LENGTH_PREFIX_BYTES].copy_from_slice(&prefix);
    if payload_len > 0 {
        match recv.read_exact(&mut framed[LENGTH_PREFIX_BYTES..]).await {
            Ok(()) => {}
            Err(ReadExactError::FinishedEarly(read)) => {
                return Err(AppError::Protocol(ProtocolError::BufferTooShort {
                    expected: payload_len,
                    actual: read,
                }));
            }
            Err(ReadExactError::ReadError(err)) => {
                return Err(AppError::Transport(format!("读取流帧载荷失败：{err}")));
            }
        }
    }

    Ok(Some(framed))
}

/// 判断底层 QUIC 读错误是否属于对端或本端正常关闭连接导致的结束信号。
pub(crate) fn is_graceful_stream_close(err: &ReadError) -> bool {
    matches!(
        err,
        ReadError::ConnectionLost(
            iroh::endpoint::ConnectionError::ApplicationClosed(_)
                | iroh::endpoint::ConnectionError::LocallyClosed
        ) | ReadError::ClosedStream
    )
}
