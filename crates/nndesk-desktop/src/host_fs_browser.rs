//! 桌面内嵌被控端 Plane 3 远端文件浏览器处理器（盘符与常用快捷目录枚举、目录浏览与安全新建目录）。
//!
//! 设计约束：
//! - 严格校验 `AccessMode::FullControl && allow_file_transfer`，观看模式或策略禁用时回发协议级错误帧并关闭流；
//! - 所有文件系统阻塞 I/O 统一下沉至 `tokio::task::spawn_blocking`，避免慢速网络盘卡死 Tokio 异步调度器；
//! - `list_directory_blocking` 与 `create_directory_blocking` 均拒绝 `..` 路径穿越及 Windows 保留设备名。
//!
//! @author kongweiguang

use std::{
    cmp::Ordering as CmpOrdering,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::UNIX_EPOCH,
};

use nndesk_application::ports::transport::BulkStream;
use nndesk_domain::AccessMode;
use nndesk_infrastructure::{FileAccessOperation, HostFileAccessGuard};
use nndesk_protocol::{BulkFrame, FileBrowserFrame, RemoteFsEntry, RemoteFsEntryKind};
use tokio_util::sync::CancellationToken;

use crate::host_bulk::sanitize_safe_file_name;

/// 处理单条 Plane 3 `FileBrowser` 批量流（无显式文件守卫兼容入口）。
pub async fn handle_file_browser_stream(
    stream: Box<dyn BulkStream>,
    granted_mode: AccessMode,
    allow_file_transfer: bool,
    cancel: CancellationToken,
) {
    handle_file_browser_stream_with_guard(stream, granted_mode, allow_file_transfer, None, cancel)
        .await;
}

/// 处理单条 Plane 3 `FileBrowser` 批量流：接入 `HostFileAccessGuard` 区分同账号免密与临时协助，并硬性隔离敏感目录。
pub async fn handle_file_browser_stream_with_guard(
    stream: Box<dyn BulkStream>,
    granted_mode: AccessMode,
    allow_file_transfer: bool,
    file_guard: Option<Arc<HostFileAccessGuard>>,
    cancel: CancellationToken,
) {
    if granted_mode != AccessMode::FullControl {
        reject_file_browser_request(&*stream, "观看模式会话禁止浏览被控端文件系统".to_owned())
            .await;
        let _ = stream.close().await;
        return;
    }
    if file_guard.is_none() && !allow_file_transfer {
        reject_file_browser_request(
            &*stream,
            "被控端安全设置已禁用文件传输与文件浏览".to_owned(),
        )
        .await;
        let _ = stream.close().await;
        return;
    }

    loop {
        let frame = tokio::select! {
            _ = cancel.cancelled() => break,
            res = stream.recv_frame() => match res {
                Ok(Some(frame)) => frame,
                Ok(None) | Err(_) => break,
            }
        };

        let response = match frame {
            BulkFrame::FileBrowser(FileBrowserFrame::ListRoots) => {
                let guard = file_guard.clone();
                match tokio::task::spawn_blocking(move || {
                    list_roots_with_guard_blocking(guard.as_deref())
                })
                .await
                {
                    Ok(resp) => resp,
                    Err(err) => FileBrowserFrame::DirListing {
                        path: String::new(),
                        parent: None,
                        entries: Vec::new(),
                        error: Some(format!("枚举被控端根目录任务异常：{err}")),
                    },
                }
            }
            BulkFrame::FileBrowser(FileBrowserFrame::ListDir { path }) => {
                let target = path.clone();
                let guard = file_guard.clone();
                match tokio::task::spawn_blocking(move || {
                    list_directory_with_guard_blocking(&target, guard.as_deref())
                })
                .await
                {
                    Ok(resp) => resp,
                    Err(err) => FileBrowserFrame::DirListing {
                        path,
                        parent: None,
                        entries: Vec::new(),
                        error: Some(format!("读取被控端目录任务异常：{err}")),
                    },
                }
            }
            BulkFrame::FileBrowser(FileBrowserFrame::CreateDir { parent_path, name }) => {
                let fallback = parent_path.clone();
                let guard = file_guard.clone();
                match tokio::task::spawn_blocking(move || {
                    create_directory_with_guard_blocking(&parent_path, &name, guard.as_deref())
                })
                .await
                {
                    Ok(resp) => resp,
                    Err(err) => FileBrowserFrame::OpResult {
                        ok: false,
                        path: fallback,
                        error: Some(format!("创建被控端目录任务异常：{err}")),
                    },
                }
            }
            _ => break,
        };

        if stream
            .send_frame(&BulkFrame::FileBrowser(response))
            .await
            .is_err()
        {
            break;
        }
    }

    let _ = stream.close().await;
}

/// 在权限不足或策略禁用时读取首帧并回发对应类型的拒绝响应，避免主控端文件面板超时挂起。
pub(crate) async fn reject_file_browser_request(stream: &dyn BulkStream, reason: String) {
    let Ok(Some(BulkFrame::FileBrowser(req))) = stream.recv_frame().await else {
        return;
    };
    let reply = match req {
        FileBrowserFrame::ListRoots => FileBrowserFrame::DirListing {
            path: String::new(),
            parent: None,
            entries: Vec::new(),
            error: Some(reason),
        },
        FileBrowserFrame::ListDir { path } => FileBrowserFrame::DirListing {
            path,
            parent: None,
            entries: Vec::new(),
            error: Some(reason),
        },
        FileBrowserFrame::CreateDir { parent_path, .. } => FileBrowserFrame::OpResult {
            ok: false,
            path: parent_path,
            error: Some(reason),
        },
        _ => return,
    };
    let _ = stream.send_frame(&BulkFrame::FileBrowser(reply)).await;
}

/// 枚举被控端“此电脑”盘符与真实存在的用户常用快捷目录（兼容无显式守卫调用）。
pub fn list_roots_blocking() -> FileBrowserFrame {
    list_roots_with_guard_blocking(None)
}

/// 枚举被控端“此电脑”盘符与快捷目录；若当前为未开启文件权限的临时协助会话或受限空根集合，直接拒绝枚举。
pub fn list_roots_with_guard_blocking(guard: Option<&HostFileAccessGuard>) -> FileBrowserFrame {
    if let Some(g) = guard
        && let Err(err) = g.check_list_roots_permitted()
    {
        return FileBrowserFrame::DirListing {
            path: String::new(),
            parent: None,
            entries: Vec::new(),
            error: Some(err.to_string()),
        };
    }
    let mut entries = Vec::new();

    #[cfg(windows)]
    {
        if let Some(allowed) = guard.and_then(HostFileAccessGuard::allowed_roots) {
            for root in allowed {
                if guard.is_none_or(|g| g.authorize(root, FileAccessOperation::ListDir).is_ok()) {
                    append_quick_dirs(root, &mut entries);
                    let path_str = root.to_string_lossy().into_owned();
                    if !entries.iter().any(|e| e.path == path_str) {
                        let label = root
                            .file_name()
                            .and_then(|n| n.to_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or("用户目录")
                            .to_owned();
                        entries.push(RemoteFsEntry {
                            name: label,
                            path: path_str,
                            kind: RemoteFsEntryKind::Directory,
                            size_bytes: 0,
                            modified_unix_secs: dir_modified_unix_secs(root),
                        });
                    }
                }
            }
        } else if let Some(home) = dirs::home_dir()
            && guard.is_none_or(|g| g.authorize(&home, FileAccessOperation::ListDir).is_ok())
        {
            append_quick_dirs(&home, &mut entries);
        }
        for letter in b'A'..=b'Z' {
            let root_str = format!("{}:\\", letter as char);
            let root_path = Path::new(&root_str);
            if root_path.exists()
                && guard
                    .is_none_or(|g| g.authorize(root_path, FileAccessOperation::ListDir).is_ok())
            {
                entries.push(RemoteFsEntry {
                    name: root_str.clone(),
                    path: root_str,
                    kind: RemoteFsEntryKind::Drive,
                    size_bytes: 0,
                    modified_unix_secs: 0,
                });
            }
        }
    }

    #[cfg(not(windows))]
    {
        entries.push(RemoteFsEntry {
            name: "/".to_owned(),
            path: "/".to_owned(),
            kind: RemoteFsEntryKind::Drive,
            size_bytes: 0,
            modified_unix_secs: 0,
        });
        if let Some(home) = dirs::home_dir() {
            if home.is_dir() {
                entries.push(RemoteFsEntry {
                    name: "主目录".to_owned(),
                    path: home.to_string_lossy().into_owned(),
                    kind: RemoteFsEntryKind::Directory,
                    size_bytes: 0,
                    modified_unix_secs: dir_modified_unix_secs(&home),
                });
            }
            append_quick_dirs(&home, &mut entries);
        }
    }

    FileBrowserFrame::DirListing {
        path: String::new(),
        parent: None,
        entries,
        error: None,
    }
}

/// 列出指定目录的直接子项（无显式文件守卫兼容入口）。
pub fn list_directory_blocking(raw_path: &str) -> FileBrowserFrame {
    list_directory_with_guard_blocking(raw_path, None)
}

/// 列出指定目录的直接子项并经 `HostFileAccessGuard` 校验目录访问权限（自动隐去黑名单敏感子项）。
pub fn list_directory_with_guard_blocking(
    raw_path: &str,
    file_guard: Option<&HostFileAccessGuard>,
) -> FileBrowserFrame {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return list_roots_with_guard_blocking(file_guard);
    }

    let target = Path::new(trimmed);
    if target
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
        || trimmed.split(['/', '\\']).any(|seg| seg == "..")
    {
        return FileBrowserFrame::DirListing {
            path: trimmed.to_owned(),
            parent: None,
            entries: Vec::new(),
            error: Some("目录路径不得包含相对回溯组件 `..`".to_owned()),
        };
    }
    if let Some(guard) = file_guard
        && let Err(err) = guard.authorize(target, FileAccessOperation::ListDir)
    {
        return FileBrowserFrame::DirListing {
            path: trimmed.to_owned(),
            parent: None,
            entries: Vec::new(),
            error: Some(err.to_string()),
        };
    }

    let parent = compute_parent_path(target);
    let read_dir = match std::fs::read_dir(target) {
        Ok(iter) => iter,
        Err(err) => {
            return FileBrowserFrame::DirListing {
                path: trimmed.to_owned(),
                parent,
                entries: Vec::new(),
                error: Some(format!("无法读取目录 {trimmed}：{err}")),
            };
        }
    };

    let mut entries = Vec::new();
    for entry_res in read_dir {
        let Ok(entry) = entry_res else {
            continue;
        };
        let entry_path = entry.path();
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(_) => match std::fs::symlink_metadata(&entry_path) {
                Ok(meta) => meta,
                Err(_) => continue,
            },
        };
        let is_dir = meta.is_dir();
        if let Some(guard) = file_guard {
            let check_op = if is_dir {
                FileAccessOperation::ListDir
            } else {
                FileAccessOperation::ReadDownload
            };
            if guard.authorize(&entry_path, check_op).is_err() {
                continue;
            }
        }
        let kind = if is_dir {
            RemoteFsEntryKind::Directory
        } else {
            RemoteFsEntryKind::File
        };
        let size_bytes = if is_dir { 0 } else { meta.len() };
        let modified_unix_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|dur| dur.as_secs().min(i64::MAX as u64) as i64)
            .unwrap_or(0);

        entries.push(RemoteFsEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: entry_path.to_string_lossy().into_owned(),
            kind,
            size_bytes,
            modified_unix_secs,
        });
    }

    entries.sort_by(compare_fs_entries);

    FileBrowserFrame::DirListing {
        path: trimmed.to_owned(),
        parent,
        entries,
        error: None,
    }
}

/// 在指定父目录下安全新建子文件夹（无显式文件守卫兼容入口）。
pub fn create_directory_blocking(parent_path: &str, name: &str) -> FileBrowserFrame {
    create_directory_with_guard_blocking(parent_path, name, None)
}

/// 在指定父目录下安全新建子文件夹：严格校验 `HostFileAccessGuard` 写入边界、拒绝 `..` 与保留设备名。
pub fn create_directory_with_guard_blocking(
    parent_path: &str,
    name: &str,
    file_guard: Option<&HostFileAccessGuard>,
) -> FileBrowserFrame {
    let trimmed_parent = parent_path.trim();
    if trimmed_parent.is_empty() {
        return FileBrowserFrame::OpResult {
            ok: false,
            path: String::new(),
            error: Some("父目录路径不能为空".to_owned()),
        };
    }

    let safe_name = match sanitize_safe_file_name(name) {
        Ok(valid) => valid,
        Err(err) => {
            return FileBrowserFrame::OpResult {
                ok: false,
                path: trimmed_parent.to_owned(),
                error: Some(err.to_string()),
            };
        }
    };

    let parent = Path::new(trimmed_parent);
    if parent
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
    {
        return FileBrowserFrame::OpResult {
            ok: false,
            path: trimmed_parent.to_owned(),
            error: Some("父目录路径不得包含相对回溯组件 `..`".to_owned()),
        };
    }
    if !parent.is_dir() {
        return FileBrowserFrame::OpResult {
            ok: false,
            path: trimmed_parent.to_owned(),
            error: Some(format!("目标父目录不存在或非目录：{trimmed_parent}")),
        };
    }

    let target = parent.join(&safe_name);
    if target.parent() != Some(parent) {
        return FileBrowserFrame::OpResult {
            ok: false,
            path: trimmed_parent.to_owned(),
            error: Some(format!("新建目录路径越出父目录：{safe_name}")),
        };
    }
    if let Some(guard) = file_guard
        && let Err(err) = guard.authorize(&target, FileAccessOperation::WriteUpload)
    {
        return FileBrowserFrame::OpResult {
            ok: false,
            path: trimmed_parent.to_owned(),
            error: Some(err.to_string()),
        };
    }

    match std::fs::create_dir(&target) {
        Ok(()) => FileBrowserFrame::OpResult {
            ok: true,
            path: target.to_string_lossy().into_owned(),
            error: None,
        },
        Err(err) => FileBrowserFrame::OpResult {
            ok: false,
            path: target.to_string_lossy().into_owned(),
            error: Some(format!("创建文件夹失败：{err}")),
        },
    }
}

/// 计算目录浏览器的上级路径：盘符根或系统根返回 `Some("")` 以便一键跳转回“此电脑”根目录。
fn compute_parent_path(path: &Path) -> Option<String> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            Some(parent.to_string_lossy().into_owned())
        }
        _ => Some(String::new()),
    }
}

/// 比较两条远端文件项顺序：盘符与文件夹始终排在普通文件之前，同类型按大小写不敏感字典序稳定排序。
fn compare_fs_entries(a: &RemoteFsEntry, b: &RemoteFsEntry) -> CmpOrdering {
    let rank = |kind: RemoteFsEntryKind| match kind {
        RemoteFsEntryKind::Drive => 0u8,
        RemoteFsEntryKind::Directory => 1u8,
        RemoteFsEntryKind::File => 2u8,
    };
    rank(a.kind)
        .cmp(&rank(b.kind))
        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        .then_with(|| a.name.cmp(&b.name))
}

/// 向根目录清单追加真实存在的常用用户快捷目录（优先 `dirs` 平台目录并兜底拼接主目录）。
fn append_quick_dirs(home: &Path, entries: &mut Vec<RemoteFsEntry>) {
    let candidates: [(&str, Option<PathBuf>, &str); 6] = [
        ("桌面", dirs::desktop_dir(), "Desktop"),
        ("我的文档", dirs::document_dir(), "Documents"),
        ("下载", dirs::download_dir(), "Downloads"),
        ("图片", dirs::picture_dir(), "Pictures"),
        ("视频", dirs::video_dir(), "Videos"),
        ("音乐", dirs::audio_dir(), "Music"),
    ];
    for (display_name, resolved, fallback_sub) in candidates {
        let candidate = resolved.unwrap_or_else(|| home.join(fallback_sub));
        if candidate.is_dir() {
            entries.push(RemoteFsEntry {
                name: display_name.to_owned(),
                path: candidate.to_string_lossy().into_owned(),
                kind: RemoteFsEntryKind::Directory,
                size_bytes: 0,
                modified_unix_secs: dir_modified_unix_secs(&candidate),
            });
        }
    }
}

/// 读取目录修改时间（秒级 UNIX 时间戳），读取失败时返回 `0` 避免因权限错误阻断枚举。
fn dir_modified_unix_secs(path: &Path) -> i64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|dur| dur.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}
