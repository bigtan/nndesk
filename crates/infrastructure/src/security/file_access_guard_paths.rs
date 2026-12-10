//! 被控端文件访问边界的路径语法校验、规范化解析与跨平台比较键辅助模块（由 `file_access_guard.rs` 复用）。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use super::FileAccessOperation;
use crate::error::InfraError;

/// 跨平台组件级路径包含判定（消除 `C:\Windows` 误拦 `C:\WindowsBackup` 等前缀误伤，兼容 `\\?\` 前缀与 `/` `\`）。
pub fn is_path_within_root(candidate: &Path, root: &Path) -> bool {
    let cand_key = canonical_compare_key(candidate);
    let root_key = canonical_compare_key(root);
    is_key_within_root(&cand_key, &root_key)
}

/// 纯语法层前置路径校验：在触碰任何磁盘或网络解析前拦截 `..`、NUL、Windows UNC/DeviceNS/非磁盘 Verbatim、
/// 驱动器相对路径（如 `C:foo`）与 NTFS 备用数据流（ADS `:`），从源头阻断 SMB/NTLM 凭据外泄与黑名单绕过。
pub(super) fn validate_raw_path_syntax(path: &Path) -> Result<(), InfraError> {
    let raw = path.to_string_lossy();
    if raw.contains('\0') {
        return Err(InfraError::PermissionDenied {
            action: "file_access",
            reason: "路径包含非法空字节，已拒绝访问".to_owned(),
        });
    }
    if path
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
    {
        return Err(InfraError::PermissionDenied {
            action: "file_access",
            reason: "路径包含上级目录穿越片段（..），已拒绝访问".to_owned(),
        });
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        let mut comps = path.components();
        if let Some(Component::Prefix(prefix)) = comps.next() {
            match prefix.kind() {
                Prefix::Disk(_) | Prefix::VerbatimDisk(_) => {
                    if !matches!(comps.next(), Some(Component::RootDir)) {
                        return Err(InfraError::PermissionDenied {
                            action: "file_access",
                            reason: "禁止使用无根目录的驱动器相对路径".to_owned(),
                        });
                    }
                }
                Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _) => {
                    return Err(InfraError::PermissionDenied {
                        action: "file_access",
                        reason: "禁止访问 UNC 网络共享路径（防止 SMB/NTLM 凭据外泄）".to_owned(),
                    });
                }
                Prefix::DeviceNS(_) | Prefix::Verbatim(_) => {
                    return Err(InfraError::PermissionDenied {
                        action: "file_access",
                        reason: "禁止访问 Windows 设备命名空间或非磁盘 Verbatim 路径".to_owned(),
                    });
                }
            }
        } else if raw.starts_with(r"\\") || raw.starts_with("//") {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "禁止访问 UNC 网络共享或设备命名空间路径".to_owned(),
            });
        }
        for comp in path.components() {
            if let Component::Normal(seg) = comp
                && seg.to_string_lossy().contains(':')
            {
                return Err(InfraError::PermissionDenied {
                    action: "file_access",
                    reason: "禁止访问包含 NTFS 备用数据流（:）的路径".to_owned(),
                });
            }
        }
    }
    Ok(())
}

/// 解析目标路径的真实规范路径：
/// - 读与列目录要求目标存在并直接 `fs::canonicalize`（自动解析全部符号链接/联接点）；
/// - 写入时若目标已存在直接 `fs::canonicalize`（拦截覆盖符号链接指向敏感目录），否则向上定位最近已存在
///   祖先目录做 `fs::canonicalize` 并仅拼接普通文件名尾段。
pub(super) fn resolve_canonical_target(
    raw_path: &Path,
    operation: FileAccessOperation,
) -> Result<PathBuf, InfraError> {
    match operation {
        FileAccessOperation::ListDir | FileAccessOperation::ReadDownload => {
            fs::canonicalize(raw_path).map_err(|err| InfraError::PermissionDenied {
                action: "file_access",
                reason: format!("无法解析目标路径（不存在或无访问权限）：{err}"),
            })
        }
        FileAccessOperation::WriteUpload => {
            if raw_path.symlink_metadata().is_ok() {
                return fs::canonicalize(raw_path).map_err(|err| InfraError::PermissionDenied {
                    action: "file_access",
                    reason: format!("无法解析既有写入目标（可能为悬空符号链接）：{err}"),
                });
            }
            let mut tail = Vec::new();
            let mut cursor = raw_path;
            while !cursor.exists() {
                let name = cursor
                    .file_name()
                    .ok_or_else(|| InfraError::PermissionDenied {
                        action: "file_access",
                        reason: "写入目标缺少有效的已存在父目录".to_owned(),
                    })?;
                tail.push(name.to_os_string());
                cursor = cursor
                    .parent()
                    .ok_or_else(|| InfraError::PermissionDenied {
                        action: "file_access",
                        reason: "写入目标路径无有效祖先目录".to_owned(),
                    })?;
            }
            let mut resolved =
                fs::canonicalize(cursor).map_err(|err| InfraError::PermissionDenied {
                    action: "file_access",
                    reason: format!("无法规范化写入父目录：{err}"),
                })?;
            for segment in tail.into_iter().rev() {
                resolved.push(segment);
            }
            Ok(resolved)
        }
    }
}

/// 将根目录清单统一规范化（存在则 `canonicalize`，不存在也保留文本规范键以便预先拉黑尚未创建的目录）。
pub(super) fn normalize_root_list(roots: &[PathBuf]) -> Vec<String> {
    let mut keys = Vec::new();
    for root in roots {
        if root.as_os_str().is_empty() {
            continue;
        }
        let raw_key = canonical_compare_key(root);
        if !raw_key.is_empty() && !keys.contains(&raw_key) {
            keys.push(raw_key);
        }
        if let Ok(canon) = fs::canonicalize(root) {
            let canon_key = canonical_compare_key(&canon);
            if !canon_key.is_empty() && !keys.contains(&canon_key) {
                keys.push(canon_key);
            }
        }
    }
    keys
}

/// 将路径转为跨平台一致的比较键：剥离 Windows `\\?\` 扩展前缀、统一正斜杠、去除尾斜杠，
/// 并在默认大小写不敏感平台（Windows 与 macOS APFS）统一转小写，防大写变体绕过黑名单。
pub(super) fn canonical_compare_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = raw
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!("//{rest}"))
        .or_else(|| raw.strip_prefix(r"\\?\").map(str::to_owned))
        .unwrap_or_else(|| raw.into_owned());
    let unified = stripped.replace('\\', "/");
    let trimmed = if unified.len() > 1 {
        unified.trim_end_matches('/').to_owned()
    } else {
        unified
    };
    #[cfg(any(windows, target_os = "macos"))]
    {
        trimmed.to_ascii_lowercase()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        trimmed
    }
}

/// 按路径段边界判断 `candidate_key` 是否等于或位于 `root_key` 之下。
pub(super) fn is_key_within_root(candidate_key: &str, root_key: &str) -> bool {
    if root_key.is_empty() {
        return false;
    }
    if candidate_key == root_key {
        return true;
    }
    if root_key == "/" {
        return candidate_key.starts_with('/');
    }
    candidate_key
        .strip_prefix(root_key)
        .is_some_and(|rest| rest.starts_with('/'))
}
