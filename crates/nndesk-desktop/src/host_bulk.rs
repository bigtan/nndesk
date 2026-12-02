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
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::port_forward_runtime::handle_host_port_forward_stream;

const MAX_SAFE_FILENAME_LEN: usize = 255;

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

/// 处理单条已接受的 Plane 3 批量流：`ViewOnly` 显式回发拒绝帧，`FullControl` 执行安全落盘或真实 TCP 隧道。
async fn handle_bulk_stream(
    kind: BulkChannelKind,
    stream: Box<dyn BulkStream>,
    file_transfer: Arc<FileTransferService>,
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
                    let _ = stream
                        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                            transfer_id,
                            reason: "被控端安全设置已关闭远程协助文件传输".to_owned(),
                        }))
                        .await;
                }
                let _ = stream.close().await;
                return;
            }
            let staging_label = download_dir
                .join(format!("recv-{}.bin", uuid::Uuid::new_v4()))
                .to_string_lossy()
                .into_owned();
            match file_transfer.receive_bytes(&*stream, staging_label).await {
                Ok((task, bytes)) => {
                    if let Err(err) =
                        persist_verified_file(&download_dir, &task.file_name, &bytes).await
                    {
                        warn!(
                            file_name = %task.file_name,
                            "拒绝或无法落盘接收到的文件：{err}"
                        );
                    }
                }
                Err(err) => {
                    warn!("接收 Plane 3 文件传输流失败：{err}");
                }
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

/// 先校验安全文件名，再通过同目录临时文件原子写入并重命名，确保目标路径严格位于 `download_dir` 内。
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

    let tmp_path = download_dir.join(format!(".nndesk-incoming-{}.tmp", uuid::Uuid::new_v4()));
    if let Err(err) = tokio::fs::write(&tmp_path, bytes).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(AppError::Storage(format!("写入临时文件失败：{err}")));
    }
    if let Err(err) = tokio::fs::rename(&tmp_path, &dest_path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(AppError::Storage(format!("落盘重命名接收文件失败：{err}")));
    }
    Ok(dest_path)
}
