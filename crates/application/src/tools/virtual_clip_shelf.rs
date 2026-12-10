//! 发送端本地虚拟文件剪贴板授权货架（`VirtualClipboardShelf`）。
//!
//! 设计原因与约束：
//! - 保留最近 `MAX_VIRTUAL_CLIP_SHELF_SLOTS`（4 次）复制产生的目录树快照，既防止粘贴大文件途中用户再次复制导致前次流中断，
//!   又严格限制对端仅能拉取本机明确供给过的普通文件路径；
//! - 对端发起 `StreamRangeRequest` 时打开源文件前再次通过 `symlink_metadata` 核验非符号链接与普通文件身份，杜绝 TOCTOU 符号链接替换越权。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    fs,
    path::PathBuf,
    sync::{
        Mutex as StdMutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use crate::{
    error::AppError,
    tools::virtual_clip_tree::{
        VIRTUAL_CLIP_ENUM_BUDGET, VirtualClipboardTreeSnapshot,
        enumerate_virtual_clipboard_tree_with_budget,
    },
};

/// 本地剪贴板货架保留的历史批次上限（保留最近 4 次复制，避免粘贴途中再次复制导致前次流中断）。
pub const MAX_VIRTUAL_CLIP_SHELF_SLOTS: usize = 4;

/// 发送端本地虚拟剪贴板授权货架：记录最近 4 次复制快照，防止对端伪造未供给路径越权读取本地文件。
pub struct VirtualClipboardShelf {
    next_offer_id: AtomicU64,
    snapshots: StdMutex<VecDeque<(Vec<PathBuf>, VirtualClipboardTreeSnapshot)>>,
}

impl Default for VirtualClipboardShelf {
    /// 构造默认单调递增 `offer_id` 虚拟剪贴板授权货架。
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualClipboardShelf {
    /// 创建单调递增 `offer_id` 的虚拟剪贴板货架。
    pub fn new() -> Self {
        Self {
            next_offer_id: AtomicU64::new(1),
            snapshots: StdMutex::new(VecDeque::with_capacity(MAX_VIRTUAL_CLIP_SHELF_SLOTS)),
        }
    }

    /// 按默认 `1.5s` 时间预算枚举并登记一批本地复制路径，返回可供广播的目录树快照。
    pub fn offer_paths(&self, paths: &[PathBuf]) -> VirtualClipboardTreeSnapshot {
        self.offer_paths_with_budget(paths, VIRTUAL_CLIP_ENUM_BUDGET)
    }

    /// 使用指定时间预算枚举并登记本地复制路径。
    pub fn offer_paths_with_budget(
        &self,
        paths: &[PathBuf],
        budget: Duration,
    ) -> VirtualClipboardTreeSnapshot {
        let offer_id = self.next_offer_id.fetch_add(1, Ordering::Relaxed);
        let snapshot = enumerate_virtual_clipboard_tree_with_budget(offer_id, paths, budget);
        let mut guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
        guard.push_back((paths.to_vec(), snapshot.clone()));
        while guard.len() > MAX_VIRTUAL_CLIP_SHELF_SLOTS {
            guard.pop_front();
        }
        snapshot
    }

    /// 清空本地货架并返回新一代撤回 `offer_id`（用于发送 `withdrawn = true` 控制消息）。
    pub fn clear_and_withdraw(&self) -> u64 {
        self.snapshots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.next_offer_id.fetch_add(1, Ordering::Relaxed)
    }

    /// 校验对端请求拉流的 `remote_path` 确属已供给的普通文件，且打开前再次核验非符号链接（防 TOCTOU 替换）。
    pub fn authorize_stream_source(
        &self,
        requested_remote_path: &str,
    ) -> Result<PathBuf, AppError> {
        let trimmed = requested_remote_path.trim();
        if trimmed.is_empty() {
            return Err(AppError::PermissionDenied(
                "虚拟剪贴板拉流请求路径不能为空".to_owned(),
            ));
        }
        let matched = {
            let guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
            guard.iter().rev().find_map(|(_, snap)| {
                snap.entries
                    .iter()
                    .find(|e| !e.is_dir && e.remote_path == trimmed)
                    .map(|e| PathBuf::from(&e.remote_path))
            })
        }
        .ok_or_else(|| {
            AppError::PermissionDenied(format!("请求的文件不在当前已供给的剪贴板范围内：{trimmed}"))
        })?;

        let meta = fs::symlink_metadata(&matched).map_err(|err| {
            AppError::NotFound(format!("无法访问已供给的剪贴板源文件 {trimmed}：{err}"))
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(AppError::PermissionDenied(format!(
                "拒绝拉取符号链接或非普通文件：{trimmed}"
            )));
        }
        Ok(matched)
    }
}
