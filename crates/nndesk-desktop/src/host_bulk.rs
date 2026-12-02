//! 被控端 Plane 3 批量通道处理（文件 BLAKE3 落盘与真实 TCP 端口映射转发）：
//! 强制执行 `AccessMode::FullControl` 与协助文件传输开关门控、Windows 安全文件名校验
//! （阻断盘符相对路径与 ADS 冒号）以及受检落盘错误上报。
//!
//! @author kongweiguang

use std::{
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use nndesk_application::{
    AppError, BulkChannelKind, FileTransferService,
    ports::transport::{BulkStream, PeerTransport},
};
use nndesk_domain::AccessMode;
use nndesk_protocol::{BulkFrame, FileTransferFrame, PortForwardFrame, RemoteTerminalFrame};
use nndesk_transport::IrohPeerTransport;
use tokio::{
    fs::OpenOptions,
    io::{AsyncWriteExt, BufWriter},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::warn;
use uuid::Uuid;

use crate::port_forward_runtime::handle_host_port_forward_stream;

const MAX_SAFE_FILENAME_LEN: usize = 255;
/// 流式文件接收写盘与增量 BLAKE3 校验的分块上限（64 KiB），确保接收 GB 级大文件时堆内存恒定有界。
pub const STREAMING_FILE_CHUNK_BYTES: usize = 64 * 1024;

/// Windows 系统保留设备名，禁止作为落盘文件主名以免触发设备句柄逃逸或写入失败。
const WINDOWS_RESERVED_STEMS: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// 动态解析接收文件目录的回调类型，支持设置页热切接收目录立即生效。
pub type DownloadDirResolver = Arc<dyn Fn() -> PathBuf + Send + Sync>;

/// Plane 3 批量通道接收任务装配参数。
pub struct BulkRxConfig {
    pub peer: Arc<IrohPeerTransport>,
    pub file_transfer: Arc<FileTransferService>,
    pub download_dir_resolver: DownloadDirResolver,
    pub allow_file_transfer: Arc<AtomicBool>,
    pub granted_mode: AccessMode,
    pub cancel: CancellationToken,
}

/// 校验远端传入的文件名仅包含单一普通文件名组件，杜绝路径穿越、Windows 盘符前缀与 NTFS ADS 冒号注入。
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

/// 生成单会话 Plane 3 批量子流接收任务，强制按 `granted_mode` 拦截 `ViewOnly` 的全部宿主写入与隧道请求。
pub fn spawn_bulk_rx_task(cfg: BulkRxConfig) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = cfg.cancel.cancelled() => break,
                res = cfg.peer.accept_bulk_stream() => match res {
                    Ok(Some(pair)) => pair,
                    Ok(None) | Err(_) => break,
                }
            };
            let (kind, stream) = accepted;
            let ft = Arc::clone(&cfg.file_transfer);
            let dir = (cfg.download_dir_resolver)();
            let allow_ft = cfg.allow_file_transfer.load(Ordering::Relaxed);
            let stream_cancel = cfg.cancel.child_token();
            let mode = cfg.granted_mode;
            tokio::spawn(async move {
                handle_bulk_stream(kind, stream, ft, dir, allow_ft, mode, stream_cancel).await;
            });
        }
    })
}

/// 处理单条已接受的 Plane 3 批量流：`ViewOnly` 显式回发拒绝帧，`FullControl` 执行 64 KiB 流式安全落盘或真实 TCP 隧道。
async fn handle_bulk_stream(
    kind: BulkChannelKind,
    stream: Box<dyn BulkStream>,
    _file_transfer: Arc<FileTransferService>,
    download_dir: PathBuf,
    allow_file_transfer: bool,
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
            if !allow_file_transfer {
                if let Ok(Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
                    transfer_id,
                    ..
                }))) = stream.recv_frame().await
                {
                    send_file_reject(
                        &*stream,
                        transfer_id,
                        "被控端安全设置已关闭远程协助文件传输".to_owned(),
                    )
                    .await;
                }
                let _ = stream.close().await;
                return;
            }
            if let Err(err) = receive_file_streaming(&*stream, &download_dir, cancel).await {
                warn!("流式接收 Plane 3 文件传输失败：{err}");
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

/// 64 KiB 分块流式接收 Plane 3 文件：边写临时文件边增量计算 BLAKE3，
/// 仅在长度与摘要均核验通过并原子重命名落盘后才回发最终 `Ack`，彻底杜绝大文件 OOM。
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

    let tmp_path = download_dir.join(format!(".nndesk-incoming-{}.tmp", Uuid::new_v4()));
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp_path)
        .await
        .map_err(|err| AppError::Storage(format!("创建流式接收临时文件失败：{err}")))?;
    let mut writer = BufWriter::with_capacity(STREAMING_FILE_CHUNK_BYTES, file);
    let mut hasher = blake3::Hasher::new();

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
                let actual_hash = *hasher.finalize().as_bytes();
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

/// 向发送端回发 `FileTransferFrame::Reject` 拒绝帧。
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

/// 在 `ViewOnly` 模式下读取首帧并回发明确的协议级拒绝帧，避免对端挂起或静默忽略。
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
