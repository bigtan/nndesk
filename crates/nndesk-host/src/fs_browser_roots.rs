//! 无头被控端“此电脑”盘符/快捷目录解析与文件排序辅助（`fs_browser` 子模块）。
//!
//! @author kongweiguang

use std::{
    cmp::Ordering as CmpOrdering,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use nndesk_protocol::{RemoteFsEntry, RemoteFsEntryKind};

/// 计算目录浏览器的上级路径：盘符根或系统根返回 `Some("")` 以便跳转回“此电脑”根目录列表。
pub(super) fn compute_parent_path(path: &Path) -> Option<String> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            Some(parent.to_string_lossy().into_owned())
        }
        _ => Some(String::new()),
    }
}

/// 比较两条远端文件项顺序：盘符与文件夹始终排在普通文件之前，同类型按大小写不敏感字典序稳定排序。
pub(super) fn compare_fs_entries(a: &RemoteFsEntry, b: &RemoteFsEntry) -> CmpOrdering {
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

/// 解析用于守卫探测的活跃用户根目录（Windows 服务模式优先真实登录用户轮廓）。
pub(super) fn resolve_guard_probe_home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(profile) =
            nndesk_infrastructure::resolve_active_console_user_known_dirs().and_then(|d| d.profile)
        {
            return profile;
        }
        resolve_user_home_dir().unwrap_or_else(|| PathBuf::from(r"C:\Users\Public"))
    }
    #[cfg(not(windows))]
    {
        resolve_user_home_dir().unwrap_or_else(|| PathBuf::from("."))
    }
}

/// 解析当前交互用户主目录（Windows 优先 `USERPROFILE`，Unix 使用 `HOME`）。
pub(super) fn resolve_user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Ok(profile) = std::env::var("USERPROFILE")
            && !profile.trim().is_empty()
        {
            return Some(PathBuf::from(profile));
        }
        let drive = std::env::var("HOMEDRIVE").ok()?;
        let path = std::env::var("HOMEPATH").ok()?;
        let combined = format!("{drive}{path}");
        (!combined.trim().is_empty()).then(|| PathBuf::from(combined))
    }
    #[cfg(not(windows))]
    {
        std::env::var("HOME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    }
}

/// 在 Windows `LocalSystem` 服务模式下优先基于 `WTSQueryUserToken` + `SHGetKnownFolderPath`
/// 枚举当前真实登录用户的桌面、文档、下载等快捷目录，避免落入 `systemprofile`。
#[cfg(windows)]
pub(super) fn append_known_user_quick_dirs(
    user_dirs: &nndesk_infrastructure::ActiveConsoleUserDirs,
    entries: &mut Vec<RemoteFsEntry>,
) {
    let mut seen = std::collections::HashSet::<String>::new();
    let mut push_dir = |label: &str, path: &Path| {
        if path.is_dir() {
            let path_str = path.to_string_lossy().into_owned();
            if seen.insert(path_str.to_ascii_lowercase()) {
                entries.push(RemoteFsEntry {
                    name: label.to_owned(),
                    path: path_str,
                    kind: RemoteFsEntryKind::Directory,
                    size_bytes: 0,
                    modified_unix_secs: dir_modified_unix_secs(path),
                });
            }
        }
    };
    if let Some(desktop) = user_dirs.desktop.as_deref() {
        push_dir("桌面", desktop);
    }
    if let Some(documents) = user_dirs.documents.as_deref() {
        push_dir("我的文档", documents);
    }
    if let Some(downloads) = user_dirs.downloads.as_deref() {
        push_dir("下载", downloads);
    }
    if let Some(profile) = user_dirs.profile.as_deref() {
        for (label, subdir) in [("图片", "Pictures"), ("视频", "Videos"), ("音乐", "Music")] {
            push_dir(label, &profile.join(subdir));
        }
    }
}

/// 向根目录清单追加真实存在的常用用户快捷目录（桌面、我的文档、下载、图片、视频、音乐）。
pub(super) fn append_quick_dirs(home: &Path, entries: &mut Vec<RemoteFsEntry>) {
    const QUICK_DIRS: &[(&str, &str)] = &[
        ("桌面", "Desktop"),
        ("我的文档", "Documents"),
        ("下载", "Downloads"),
        ("图片", "Pictures"),
        ("视频", "Videos"),
        ("音乐", "Music"),
    ];
    for (display_name, subdir) in QUICK_DIRS {
        let candidate = home.join(subdir);
        if candidate.is_dir() {
            entries.push(RemoteFsEntry {
                name: (*display_name).to_owned(),
                path: candidate.to_string_lossy().into_owned(),
                kind: RemoteFsEntryKind::Directory,
                size_bytes: 0,
                modified_unix_secs: dir_modified_unix_secs(&candidate),
            });
        }
    }
}

/// 读取目录修改时间（秒级 UNIX 时间戳），读取失败时返回 `0` 以避免因元数据权限阻断列表。
pub(super) fn dir_modified_unix_secs(path: &Path) -> i64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|dur| dur.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}
