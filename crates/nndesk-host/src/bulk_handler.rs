//! 无头被控端 Plane 3 批量通道处理器：强制执行 `AccessMode::FullControl` 门控、
//! Windows 安全文件名防穿越/防 ADS 校验与同目录临时文件原子落盘。
//!
//! @author kongweiguang

use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use nndesk_application::{
    AppError, BulkChannelKind, FileTransferService,
    ports::transport::{BulkStream, PeerTransport},
};
use nndesk_domain::AccessMode;
use nndesk_protocol::{BulkFrame, FileTransferFrame, PortForwardFrame, RemoteTerminalFrame};
use nndesk_transport::IrohPeerTransport;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::warn;

const MAX_SAFE_FILENAME_LEN: usize = 255;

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
            tokio::spawn(async move {
                handle_bulk_stream(kind, stream, ft, dir, granted_mode).await;
            });
        }
    })
}

/// 处理单条已接受的 Plane 3 批量流。
async fn handle_bulk_stream(
    kind: BulkChannelKind,
    stream: Box<dyn BulkStream>,
    file_transfer: Arc<FileTransferService>,
    download_dir: PathBuf,
    granted_mode: AccessMode,
) {
    if granted_mode != AccessMode::FullControl {
        reject_view_only_bulk_stream(kind, &*stream).await;
        let _ = stream.close().await;
        return;
    }

    match kind {
        BulkChannelKind::FileTransfer => {
            let staging_label = download_dir
                .join(format!("recv-{}.bin", uuid::Uuid::new_v4()))
                .to_string_lossy()
                .into_owned();
            match file_transfer.receive_bytes(&*stream, staging_label).await {
                Ok((task, bytes)) => {
                    if let Err(err) =
                        persist_verified_file(&download_dir, &task.file_name, &bytes).await
                    {
                        warn!(file_name = %task.file_name, "拒绝或无法落盘接收文件：{err}");
                    }
                }
                Err(err) => warn!("接收 Plane 3 文件流失败：{err}"),
            }
        }
        BulkChannelKind::PortForward => {
            if let Ok(Some(BulkFrame::PortForward(PortForwardFrame::Open { stream_id, .. }))) =
                stream.recv_frame().await
            {
                let _ = stream
                    .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                        stream_id,
                        accepted: true,
                        reason: None,
                    }))
                    .await;
            }
        }
        BulkChannelKind::RemoteTerminal => {}
    }
    let _ = stream.close().await;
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

/// 校验文件名并通过同目录临时文件原子重命名落盘。
async fn persist_verified_file(
    download_dir: &Path,
    raw_file_name: &str,
    bytes: &[u8],
) -> Result<PathBuf, AppError> {
    let safe_name = sanitize_safe_file_name(raw_file_name)?;
    tokio::fs::create_dir_all(download_dir)
        .await
        .map_err(|err| AppError::Storage(format!("创建接收目录失败：{err}")))?;

    let dest_path = download_dir.join(&safe_name);
    if dest_path.parent() != Some(download_dir) {
        return Err(AppError::PermissionDenied(format!(
            "目标文件路径越出下载目录：{safe_name}"
        )));
    }

    let tmp_path = download_dir.join(format!(".nndesk-host-recv-{}.tmp", uuid::Uuid::new_v4()));
    if let Err(err) = tokio::fs::write(&tmp_path, bytes).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(AppError::Storage(format!("写入临时文件失败：{err}")));
    }
    if let Err(err) = tokio::fs::rename(&tmp_path, &dest_path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(AppError::Storage(format!("重命名接收文件失败：{err}")));
    }
    Ok(dest_path)
}
