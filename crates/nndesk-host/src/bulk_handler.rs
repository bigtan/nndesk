//! 无头被控端 Plane 3 批量通道处理器：
//! - 强制执行 `AccessMode::FullControl` 门控与 Windows 安全文件名防穿越/防 ADS 校验；
//! - 64 KiB 分块流式文件接收 + 增量 BLAKE3 校验 + 同目录临时文件原子落盘（杜绝 GB 级大文件 OOM）；
//! - 真实全双工 TCP 端口映射转发（`TcpStream::connect` + 双向分块桥接，彻底消除假 Ack 桩）。
//!
//! @author kongweiguang

use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use nndesk_application::{
    AppError, BulkChannelKind, FileTransferService,
    ports::transport::{BulkStream, PeerTransport},
};
use nndesk_domain::{AccessMode, PortProtocol};
use nndesk_protocol::{BulkFrame, FileTransferFrame, PortForwardFrame, RemoteTerminalFrame};
use nndesk_transport::IrohPeerTransport;
use tokio::{
    fs::OpenOptions,
    io::{AsyncReadExt, AsyncWriteExt, BufWriter},
    net::TcpStream,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::streaming_blake3::StreamingBlake3Hasher;

const MAX_SAFE_FILENAME_LEN: usize = 255;
/// 流式文件接收写盘与增量哈希的分块上限（64 KiB），确保接收 GB 级大文件时堆内存恒定有界。
pub const STREAMING_FILE_CHUNK_BYTES: usize = 64 * 1024;
/// 端口映射建立目标 TCP 连接的有界超时。
const PORT_FORWARD_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// 端口映射单次 TCP 读取载荷块大小（32 KiB）。
const PORT_FORWARD_CHUNK_BYTES: usize = 32 * 1024;

/// Windows 系统保留设备名列表，禁止远端文件传输以此命名落盘。
const WINDOWS_RESERVED_STEMS: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// 校验远端传入文件名仅包含单一普通文件名组件，拦截目录穿越、Windows 盘符前缀与 NTFS ADS 冒号。
pub fn sanitize_safe_file_name(file_name: &str) -> Result<String, AppError> {
    if file_name.is_empty()
        || file_name.len() > MAX_SAFE_FILENAME_LEN
        || file_name.trim().is_empty()
        || file_name == "."
        || file_name == ".."
    {
        return Err(AppError::PermissionDenied(
            "非法或空文件名被拒绝".to_owned(),
        ));
    }
    if file_name.ends_with(' ') || file_name.ends_with('.') {
        return Err(AppError::PermissionDenied(format!(
            "文件名不得以空格或点号结尾：{file_name}"
        )));
    }
    if file_name.chars().any(|ch| {
        ch.is_control() || matches!(ch, ':' | '<' | '>' | '"' | '/' | '\\' | '|' | '?' | '*')
    }) {
        return Err(AppError::PermissionDenied(format!(
            "文件名包含非法或平台保留字符：{file_name}"
        )));
    }

    let mut components = Path::new(file_name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(normal)), None) if normal.to_str() == Some(file_name) => {}
        _ => {
            return Err(AppError::PermissionDenied(format!(
                "文件名必须为单一普通路径组件：{file_name}"
            )));
        }
    }

    let stem = file_name
        .split('.')
        .next()
        .unwrap_or(file_name)
        .to_ascii_uppercase();
    if WINDOWS_RESERVED_STEMS.contains(&stem.as_str()) {
        return Err(AppError::PermissionDenied(format!(
            "文件名命中系统保留设备名：{file_name}"
        )));
    }
    Ok(file_name.to_owned())
}

/// 生成单会话 Plane 3 批量子流接收循环，`ViewOnly` 模式显式拒绝一切写入与隧道请求。
pub fn spawn_bulk_rx_task(
    peer: Arc<IrohPeerTransport>,
    file_transfer: Arc<FileTransferService>,
    download_dir: PathBuf,
    granted_mode: AccessMode,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = cancel.cancelled() => break,
                res = peer.accept_bulk_stream() => match res {
                    Ok(Some(pair)) => pair,
                    Ok(None) | Err(_) => break,
                }
            };
            let (kind, stream) = accepted;
            let ft = Arc::clone(&file_transfer);
            let dir = download_dir.clone();
            let stream_cancel = cancel.child_token();
            tokio::spawn(async move {
                handle_bulk_stream(kind, stream, ft, dir, granted_mode, stream_cancel).await;
            });
        }
    })
}

/// 处理单条已接受的 Plane 3 批量流。
async fn handle_bulk_stream(
    kind: BulkChannelKind,
    stream: Box<dyn BulkStream>,
    _file_transfer: Arc<FileTransferService>,
    download_dir: PathBuf,
    granted_mode: AccessMode,
    cancel: CancellationToken,
) {
    if granted_mode != AccessMode::FullControl {
        reject_view_only_bulk_stream(kind, &*stream).await;
        let _ = stream.close().await;
        return;
    }

    match kind {
        BulkChannelKind::FileTransfer => {
            if let Err(err) = receive_file_streaming(&*stream, &download_dir, cancel.clone()).await
            {
                warn!("接收 Plane 3 流式文件传输失败：{err}");
            }
            let _ = stream.close().await;
        }
        BulkChannelKind::PortForward => {
            handle_host_port_forward_stream(stream, cancel).await;
        }
        BulkChannelKind::RemoteTerminal => {
            if let Ok(Some(BulkFrame::RemoteTerminal(RemoteTerminalFrame::Open {
                terminal_id,
                ..
            }))) = stream.recv_frame().await
            {
                let _ = stream
                    .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Exit {
                        terminal_id,
                        exit_code: -1,
                    }))
                    .await;
            }
            let _ = stream.close().await;
        }
    }
}

/// 64 KiB 分块流式接收 Plane 3 文件：先审安全文件名再开临时文件边写边增量计算 BLAKE3，
/// 仅在长度与 BLAKE3 全部核验通过并原子重命名落盘后才向发送端回发最终 `Ack`，彻底消除大文件 OOM。
pub async fn receive_file_streaming(
    stream: &dyn BulkStream,
    download_dir: &Path,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    let (transfer_id, raw_file_name, total_bytes, expected_hash) = match tokio::select! {
        _ = cancel.cancelled() => return Err(AppError::Cancelled("会话已取消".to_owned())),
        res = stream.recv_frame() => res?,
    } {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id,
            file_name,
            total_bytes,
            blake3_hash,
            ..
        })) => (transfer_id, file_name, total_bytes, blake3_hash),
        other => {
            return Err(AppError::Transport(format!(
                "期望 FileTransferFrame::Offer，收到 {other:?}"
            )));
        }
    };

    let safe_name = match sanitize_safe_file_name(&raw_file_name) {
        Ok(name) => name,
        Err(err) => {
            send_file_reject(stream, transfer_id, err.to_string()).await;
            return Err(err);
        }
    };

    tokio::fs::create_dir_all(download_dir)
        .await
        .map_err(|err| AppError::Storage(format!("创建接收目录失败：{err}")))?;
    let dest_path = download_dir.join(&safe_name);
    if dest_path.parent() != Some(download_dir) {
        let err = AppError::PermissionDenied(format!("目标文件路径越出下载目录：{safe_name}"));
        send_file_reject(stream, transfer_id, err.to_string()).await;
        return Err(err);
    }

    let tmp_path = download_dir.join(format!(".nndesk-host-recv-{}.tmp", Uuid::new_v4()));
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp_path)
        .await
        .map_err(|err| AppError::Storage(format!("创建流式接收临时文件失败：{err}")))?;
    let mut writer = BufWriter::with_capacity(STREAMING_FILE_CHUNK_BYTES, file);
    let mut hasher = StreamingBlake3Hasher::new();

    if let Err(err) = stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id,
            resume_offset: 0,
        }))
        .await
    {
        drop(writer);
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(err);
    }

    let mut received_bytes = 0u64;
    let outcome: Result<(), AppError> = loop {
        let next_frame = tokio::select! {
            _ = cancel.cancelled() => {
                break Err(AppError::Cancelled("文件接收因会话结束被取消".to_owned()));
            }
            res = stream.recv_frame() => match res {
                Ok(Some(frame)) => frame,
                Ok(None) => {
                    break Err(AppError::Transport("文件传输流在完成前意外中断".to_owned()));
                }
                Err(err) => break Err(err),
            }
        };

        match next_frame {
            BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id: id,
                offset,
                data,
            }) if id == transfer_id => {
                let end_offset = offset.checked_add(data.len() as u64);
                if offset != received_bytes || end_offset.is_none_or(|end| end > total_bytes) {
                    let reason = "收到乱序或超出声明总长度的非法文件分块".to_owned();
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Transport(reason));
                }
                // 按 64 KiB 切片流式写入 `BufWriter` 并同步增量更新 BLAKE3，避免大块突发占用。
                let mut write_err = None;
                for piece in data.chunks(STREAMING_FILE_CHUNK_BYTES) {
                    if let Err(err) = writer.write_all(piece).await {
                        write_err = Some(err);
                        break;
                    }
                    hasher.update(piece);
                }
                if let Some(err) = write_err {
                    let reason = format!("流式写入临时文件失败：{err}");
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Storage(reason));
                }
                received_bytes = end_offset.expect("checked end offset");
            }
            BulkFrame::FileTransfer(FileTransferFrame::Complete {
                transfer_id: id,
                blake3_hash: complete_hash,
            }) if id == transfer_id => {
                if received_bytes != total_bytes {
                    let reason =
                        format!("接收文件字节数不完整：期望 {total_bytes}，实际 {received_bytes}");
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Transport(reason));
                }
                let actual_hash = hasher.finalize();
                if actual_hash != expected_hash || complete_hash != expected_hash {
                    let reason = "接收文件增量 BLAKE3 完整性校验不匹配".to_owned();
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Transport(reason));
                }
                if let Err(err) = writer.flush().await {
                    let reason = format!("冲刷接收文件缓冲失败：{err}");
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Storage(reason));
                }
                if let Err(err) = writer.get_ref().sync_data().await {
                    let reason = format!("同步接收文件至磁盘失败：{err}");
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Storage(reason));
                }
                break Ok(());
            }
            BulkFrame::FileTransfer(FileTransferFrame::Cancel { reason, .. }) => {
                break Err(AppError::Cancelled(reason));
            }
            other => {
                let reason = format!("收到非预期文件传输帧：{other:?}");
                send_file_reject(stream, transfer_id, reason.clone()).await;
                break Err(AppError::Transport(reason));
            }
        }
    };

    // Windows 要求先释放文件句柄再执行原子重命名或删除清理。
    drop(writer);
    if let Err(err) = outcome {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(err);
    }

    if let Err(err) = tokio::fs::rename(&tmp_path, &dest_path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        let reason = format!("原子重命名接收文件失败：{err}");
        send_file_reject(stream, transfer_id, reason.clone()).await;
        return Err(AppError::Storage(reason));
    }

    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Ack {
            transfer_id,
            next_offset: total_bytes,
        }))
        .await?;
    Ok(dest_path)
}

/// 被控端处理单条 Plane 3 `PortForward` 批量流：真实连接目标 TCP 服务并全双工桥接载荷。
pub async fn handle_host_port_forward_stream(
    stream: Box<dyn BulkStream>,
    cancel: CancellationToken,
) {
    let Ok(Some(BulkFrame::PortForward(PortForwardFrame::Open {
        stream_id,
        protocol,
        target_host,
        target_port,
        ..
    }))) = stream.recv_frame().await
    else {
        let _ = stream.close().await;
        return;
    };

    if protocol != PortProtocol::Tcp {
        let _ = stream
            .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                stream_id,
                accepted: false,
                reason: Some("被控端当前仅支持 TCP 端口映射协议".to_owned()),
            }))
            .await;
        let _ = stream.close().await;
        return;
    }

    let connect_res = tokio::time::timeout(
        PORT_FORWARD_CONNECT_TIMEOUT,
        TcpStream::connect((target_host.as_str(), target_port)),
    )
    .await;

    let tcp = match connect_res {
        Ok(Ok(tcp)) => tcp,
        Ok(Err(err)) => {
            let _ = stream
                .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                    stream_id,
                    accepted: false,
                    reason: Some(format!(
                        "被控端连接目标 {target_host}:{target_port} 失败：{err}"
                    )),
                }))
                .await;
            let _ = stream.close().await;
            return;
        }
        Err(_) => {
            let _ = stream
                .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                    stream_id,
                    accepted: false,
                    reason: Some(format!("被控端连接目标 {target_host}:{target_port} 超时")),
                }))
                .await;
            let _ = stream.close().await;
            return;
        }
    };

    if stream
        .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
            stream_id,
            accepted: true,
            reason: None,
        }))
        .await
        .is_err()
    {
        let _ = stream.close().await;
        return;
    }

    debug!(stream_id, %target_host, target_port, "无头被控端已建立真实 TCP 端口转发桥接");
    bridge_tcp_and_bulk(tcp, stream, stream_id, cancel).await;
}

/// 全双工桥接单条 `TcpStream` 与 Plane 3 `BulkStream`，任一端关闭或取消时同步收尾避免半开泄漏。
async fn bridge_tcp_and_bulk(
    tcp: TcpStream,
    bulk: Box<dyn BulkStream>,
    stream_id: u64,
    cancel: CancellationToken,
) {
    let _ = tcp.set_nodelay(true);
    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let bulk: Arc<dyn BulkStream> = Arc::from(bulk);

    let bridge_cancel = cancel.child_token();
    let cancel_tx = bridge_cancel.clone();
    let cancel_rx = bridge_cancel.clone();
    let stop_tx_on_remote_close = bridge_cancel.clone();

    let bulk_tx = Arc::clone(&bulk);
    let to_bulk = tokio::spawn(async move {
        let mut buf = vec![0u8; PORT_FORWARD_CHUNK_BYTES];
        loop {
            let n = tokio::select! {
                _ = cancel_tx.cancelled() => break,
                res = tcp_read.read(&mut buf) => match res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                }
            };
            if bulk_tx
                .send_frame(&BulkFrame::PortForward(PortForwardFrame::Data {
                    stream_id,
                    payload: buf[..n].to_vec(),
                }))
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = bulk_tx
            .send_frame(&BulkFrame::PortForward(PortForwardFrame::Close {
                stream_id,
                reason: None,
            }))
            .await;
    });

    let bulk_rx = Arc::clone(&bulk);
    let from_bulk = tokio::spawn(async move {
        loop {
            let frame = tokio::select! {
                _ = cancel_rx.cancelled() => break,
                res = bulk_rx.recv_frame() => match res {
                    Ok(Some(frame)) => frame,
                    Ok(None) | Err(_) => break,
                }
            };
            match frame {
                BulkFrame::PortForward(PortForwardFrame::Data {
                    stream_id: id,
                    payload,
                }) if id == stream_id => {
                    if tcp_write.write_all(&payload).await.is_err() {
                        break;
                    }
                }
                BulkFrame::PortForward(PortForwardFrame::Close { stream_id: id, .. })
                    if id == stream_id =>
                {
                    break;
                }
                _ => {}
            }
        }
        let _ = tcp_write.shutdown().await;
        // 若远端已主动关闭隧道，通知本地 TCP 读循环尽快退出以免目标服务端长连接挂死。
        stop_tx_on_remote_close.cancel();
    });

    let _ = tokio::join!(to_bulk, from_bulk);
    let _ = bulk.close().await;
}

/// 尽力向发送端回发 `FileTransferFrame::Reject`，避免发送端长时间等待确认。
async fn send_file_reject(
    stream: &dyn BulkStream,
    transfer_id: nndesk_domain::TransferId,
    reason: String,
) {
    let _ = stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
            transfer_id,
            reason,
        }))
        .await;
}

/// 在 `ViewOnly` 模式下读取首帧并回发协议级拒绝帧，避免对端超时挂起。
async fn reject_view_only_bulk_stream(kind: BulkChannelKind, stream: &dyn BulkStream) {
    match kind {
        BulkChannelKind::FileTransfer => {
            if let Ok(Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
                transfer_id, ..
            }))) = stream.recv_frame().await
            {
                let _ = stream
                    .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                        transfer_id,
                        reason: "观看模式会话禁止向被控端上传文件".to_owned(),
                    }))
                    .await;
            }
        }
        BulkChannelKind::PortForward => {
            if let Ok(Some(BulkFrame::PortForward(PortForwardFrame::Open { stream_id, .. }))) =
                stream.recv_frame().await
            {
                let _ = stream
                    .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                        stream_id,
                        accepted: false,
                        reason: Some("观看模式会话禁止建立端口映射隧道".to_owned()),
                    }))
                    .await;
            }
        }
        BulkChannelKind::RemoteTerminal => {
            if let Ok(Some(BulkFrame::RemoteTerminal(RemoteTerminalFrame::Open {
                terminal_id,
                ..
            }))) = stream.recv_frame().await
            {
                let _ = stream
                    .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Exit {
                        terminal_id,
                        exit_code: -1,
                    }))
                    .await;
            }
        }
    }
}
