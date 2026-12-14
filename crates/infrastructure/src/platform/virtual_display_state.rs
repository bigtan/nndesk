//! 宿主机权威虚拟显示器 Ledger v2 持久化模型（`virtual_display_ledger.json`）、v1 遗留状态迁移与运行时状态簿。
//!
//! @author kongweiguang

#[path = "virtual_display_match.rs"]
mod virtual_display_match;
#[path = "virtual_display_restore_tracker.rs"]
mod virtual_display_restore_tracker;

use std::{
    collections::HashMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use nndesk_application::ports::media::VirtualDisplayHandle;
pub use nndesk_domain::{ResidentDisplayConfig, VirtualDisplayLifetime, VirtualDisplayMode};
use serde::{Deserialize, Serialize};
pub use virtual_display_match::{
    format_disp_change_error, parse_windows_display_ordinal, pick_plugged_virtual_adapter,
    probe_from_adapters, rank_usable_virtual_adapters,
    rank_usable_virtual_adapters_with_preference, select_best_display_mode,
};
pub use virtual_display_restore_tracker::{
    DeviceSettingEntry, DisplayRestoreSnapshot, DisplayRestoreTracker, device_name_from_token,
    slot_from_token,
};

pub use crate::platform::virtual_display_topology::{
    TopologyRestoreOp, TopologyRestorePlan, compute_primary_switch_shifts,
    is_device_currently_attached, is_virtual_topology_entry, plan_primary_detach_promotion,
    plan_topology_restore, plan_topology_restore_preserving_virtuals,
};
use crate::{
    error::InfraError,
    platform::{
        virtual_display::DisplayTopologySnapshot,
        virtual_display_ccd_restore::CcdActiveTopologySnapshot,
        win_idd_driver::{IddDriverProtocol, MAX_EXTENDED_VIRTUAL_DISPLAYS, PluggedIddSlot},
    },
    storage::atomic::{atomic_write_file, ensure_regular_or_missing},
};

/// 跨进程权威虚拟显示器账本 v2 文件名。
pub const VIRTUAL_DISPLAY_LEDGER_FILENAME: &str = "virtual_display_ledger.json";

/// 账本 v2 schema 版本号。
pub const VIRTUAL_DISPLAY_LEDGER_SCHEMA_VERSION: u32 = 2;

/// 旧版 v1 跨进程共享虚拟显示器拓扑恢复状态文件名（用于平滑迁移与启动清理）。
pub const VIRTUAL_DISPLAY_STATE_FILENAME: &str = "virtual_display_state.json";

/// 旧版 v1 状态文件 schema 版本号。
pub const VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION: u32 = 1;

const MAX_PERSISTED_STATE_BYTES: u64 = 2 * 1024 * 1024;

/// 构造统一的虚拟显示器状态错误对象。
pub(crate) fn state_err(reason: impl Into<String>) -> InfraError {
    InfraError::VirtualDisplay {
        reason: reason.into(),
    }
}

/// 虚拟显示器槽位的所有权角色（兼容既有测试与内部映射）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayOwnerKind {
    #[default]
    UserManual,
    HeadlessPrimary,
    PrivacyTakeover,
}

/// 账本 v2 中受宿主机追踪的单个虚拟显示器完整元数据。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ManagedVirtualDisplay {
    pub uid: String,
    pub device_name: String,
    pub protocol: IddDriverProtocol,
    pub driver_index: u16,
    pub slot: u8,
    pub lifetime: VirtualDisplayLifetime,
    pub mode: VirtualDisplayMode,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub token: String,
    pub display_id: u16,
    pub headless_primary: bool,
    #[serde(skip)]
    pub seen_live_in_os: bool,
    #[serde(skip)]
    pub loaded_from_disk: bool,
}

impl Default for ManagedVirtualDisplay {
    fn default() -> Self {
        Self {
            uid: String::new(),
            device_name: String::new(),
            protocol: IddDriverProtocol::PreAttachedIdd,
            driver_index: 0,
            slot: 0,
            lifetime: VirtualDisplayLifetime::SessionEphemeral,
            mode: VirtualDisplayMode::Extend,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            token: String::new(),
            display_id: 1,
            headless_primary: false,
            seen_live_in_os: false,
            loaded_from_disk: false,
        }
    }
}

impl ManagedVirtualDisplay {
    /// 转换为上层与驱动后端通用的 `VirtualDisplayHandle`。
    pub fn to_handle(&self) -> VirtualDisplayHandle {
        let token = if !self.token.trim().is_empty() {
            self.token.clone()
        } else if !self.device_name.trim().is_empty() {
            format!("slot={};device={}", self.slot, self.device_name)
        } else {
            format!("slot={}", self.slot)
        };
        VirtualDisplayHandle::with_slot_mode(self.display_id.max(1), self.slot, self.mode, token)
    }

    /// 映射为兼容既有测试的 `VirtualDisplayOwnerKind`。
    pub fn owner_kind(&self) -> VirtualDisplayOwnerKind {
        match self.lifetime {
            VirtualDisplayLifetime::PrivacyOverlay => VirtualDisplayOwnerKind::PrivacyTakeover,
            VirtualDisplayLifetime::SessionEphemeral if self.headless_primary => {
                VirtualDisplayOwnerKind::HeadlessPrimary
            }
            _ => VirtualDisplayOwnerKind::UserManual,
        }
    }
}

/// 宿主机权威虚拟显示器 Ledger v2 持久化结构体（`virtual_display_ledger.json`）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VirtualDisplayLedger {
    pub schema_version: u32,
    pub resident_config: ResidentDisplayConfig,
    pub managed_displays: Vec<ManagedVirtualDisplay>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_idd_slots: Vec<PluggedIddSlot>,
    pub physical_baseline: Option<DisplayTopologySnapshot>,
    pub physical_ccd_baseline: Option<CcdActiveTopologySnapshot>,
}

impl Default for VirtualDisplayLedger {
    fn default() -> Self {
        Self {
            schema_version: VIRTUAL_DISPLAY_LEDGER_SCHEMA_VERSION,
            resident_config: ResidentDisplayConfig::default(),
            managed_displays: Vec::new(),
            pending_idd_slots: Vec::new(),
            physical_baseline: None,
            physical_ccd_baseline: None,
        }
    }
}

impl VirtualDisplayLedger {
    /// 判断账本是否处于完全空置且常驻配置为默认的状态（此时可安全移除磁盘文件）。
    pub fn is_empty_and_default(&self) -> bool {
        self.resident_config == ResidentDisplayConfig::default()
            && self.managed_displays.is_empty()
            && self.pending_idd_slots.is_empty()
            && self.physical_baseline.is_none()
            && self.physical_ccd_baseline.is_none()
    }
}

/// 进程内虚拟显示器协调器运行时状态簿。
#[derive(Default)]
pub(crate) struct ReconcilerRuntime {
    pub(crate) ledger: VirtualDisplayLedger,
    pub(crate) in_process_uids: Vec<String>,
    pub(crate) headless_session_refs: usize,
    pub(crate) headless_generation: u64,
    pub(crate) privacy_takeover_refs: usize,
    pub(crate) privacy_reused_uid: Option<String>,
    pub(crate) disk_loaded: bool,
    pub(crate) last_disk_stamp: Option<(std::time::SystemTime, u64)>,
}

impl ReconcilerRuntime {
    /// 解析虚拟显示器句柄对应的有效槽位编号（优先使用复合令牌中的 `slot=N`）。
    pub(crate) fn effective_slot(handle: &VirtualDisplayHandle) -> u8 {
        slot_from_token(&handle.token).unwrap_or(handle.slot)
    }

    /// 导出当前所有非 `External` 受管虚拟屏或全部受管句柄（保持顺序稳定）。
    pub(crate) fn active_handles(&self) -> Vec<VirtualDisplayHandle> {
        self.ledger
            .managed_displays
            .iter()
            .filter(|d| d.lifetime != VirtualDisplayLifetime::External)
            .map(ManagedVirtualDisplay::to_handle)
            .collect()
    }

    /// 判断指定槽位是否已被受管屏或待回收 IddCx 槽位记录占用。
    pub(crate) fn is_slot_occupied(&self, slot: u8) -> bool {
        self.ledger
            .managed_displays
            .iter()
            .any(|d| d.lifetime != VirtualDisplayLifetime::External && d.slot == slot)
            || self
                .ledger
                .pending_idd_slots
                .iter()
                .any(|entry| entry.slot == slot)
    }

    /// 分配下一个未被占用的空闲虚拟显示器槽位编号。
    pub(crate) fn next_free_slot(&self) -> Result<u8, InfraError> {
        if let Some(c) =
            (0..(MAX_EXTENDED_VIRTUAL_DISPLAYS as u8)).find(|&c| !self.is_slot_occupied(c))
        {
            return Ok(c);
        }
        u8::try_from(MAX_EXTENDED_VIRTUAL_DISPLAYS).map_err(|_| state_err("槽位编号溢出"))
    }

    /// 统计当前所有受管非 `External` 虚拟显示器数量（用于槽位配额校验）。
    pub(crate) fn managed_non_external_count(&self) -> usize {
        self.ledger
            .managed_displays
            .iter()
            .filter(|d| d.lifetime != VirtualDisplayLifetime::External)
            .count()
    }

    /// 收集当前所有需要向 CCD 保留的非 `PrivacyOverlay` 虚拟屏设备名列表。
    pub(crate) fn collect_non_privacy_virtual_devices(&self) -> Vec<String> {
        self.ledger
            .managed_displays
            .iter()
            .filter(|d| d.lifetime != VirtualDisplayLifetime::PrivacyOverlay)
            .filter(|d| !d.device_name.trim().is_empty())
            .map(|d| d.device_name.clone())
            .collect()
    }

    /// 查找首个匹配指定生命周期的受管条目。
    pub(crate) fn find_by_lifetime(
        &self,
        lifetime: VirtualDisplayLifetime,
    ) -> Option<&ManagedVirtualDisplay> {
        self.ledger
            .managed_displays
            .iter()
            .find(|d| d.lifetime == lifetime)
    }

    /// 查找首个无头专用临时屏条目。
    pub(crate) fn find_headless_primary(&self) -> Option<&ManagedVirtualDisplay> {
        self.ledger
            .managed_displays
            .iter()
            .find(|d| d.lifetime == VirtualDisplayLifetime::SessionEphemeral && d.headless_primary)
    }

    /// 当全部非 `External` 受管屏与遗留槽位均已清空时重置基线快照与会话引用计数。
    pub(crate) fn clear_baseline_if_drained(&mut self) {
        let has_managed = self
            .ledger
            .managed_displays
            .iter()
            .any(|d| d.lifetime != VirtualDisplayLifetime::External);
        if !has_managed && self.ledger.pending_idd_slots.is_empty() {
            self.in_process_uids.clear();
            self.ledger.physical_baseline = None;
            self.ledger.physical_ccd_baseline = None;
            self.headless_session_refs = 0;
            self.privacy_takeover_refs = 0;
            self.privacy_reused_uid = None;
        }
    }

    /// 将磁盘读取到的 Ledger v2 合并进运行时状态（仅在首次加载或合并跨进程状态时补入缺失条目）。
    pub(crate) fn merge_v2_disk(&mut self, disk: VirtualDisplayLedger) {
        if !self.disk_loaded && self.ledger.resident_config == ResidentDisplayConfig::default() {
            self.ledger.resident_config = disk.resident_config;
        }
        if self.ledger.physical_baseline.is_none() {
            self.ledger.physical_baseline = disk.physical_baseline;
        }
        if self.ledger.physical_ccd_baseline.is_none() {
            self.ledger.physical_ccd_baseline = disk.physical_ccd_baseline;
        }
        for mut item in disk.managed_displays {
            let exists = self.ledger.managed_displays.iter().any(|cur| {
                (!item.uid.is_empty() && cur.uid == item.uid)
                    || (!item.token.is_empty() && cur.token == item.token)
                    || (!item.device_name.is_empty()
                        && same_device_identity(&cur.device_name, &item.device_name))
            });
            if !exists {
                item.loaded_from_disk = true;
                self.ledger.managed_displays.push(item);
            }
        }
        for idd in disk.pending_idd_slots {
            if !self.ledger.pending_idd_slots.iter().any(|s| {
                s.slot == idd.slot && same_device_identity(&s.device_name, &idd.device_name)
            }) {
                self.ledger.pending_idd_slots.push(idd);
            }
        }
        self.disk_loaded = true;
    }

    /// 跨进程磁盘快照变更同步：以最新持久化的 `disk` 替换非本进程独占的受管列表并刷新待回收槽位。
    pub(crate) fn sync_from_cross_process_disk(&mut self, disk: VirtualDisplayLedger) {
        let mut next_displays: Vec<ManagedVirtualDisplay> = disk
            .managed_displays
            .into_iter()
            .map(|mut item| {
                item.loaded_from_disk = true;
                item
            })
            .collect();
        for local in &self.ledger.managed_displays {
            if local.lifetime == VirtualDisplayLifetime::External {
                let exists = next_displays.iter().any(|d| {
                    !local.device_name.trim().is_empty()
                        && same_device_identity(&d.device_name, &local.device_name)
                });
                if !exists {
                    next_displays.push(local.clone());
                }
            }
        }
        self.ledger.resident_config = disk.resident_config;
        self.ledger.managed_displays = next_displays;
        self.ledger.pending_idd_slots = disk.pending_idd_slots;
        if disk.physical_baseline.is_some() {
            self.ledger.physical_baseline = disk.physical_baseline;
        } else if self
            .ledger
            .managed_displays
            .iter()
            .all(|d| d.lifetime == VirtualDisplayLifetime::External)
            && self.ledger.pending_idd_slots.is_empty()
        {
            self.ledger.physical_baseline = None;
        }
        if disk.physical_ccd_baseline.is_some() {
            self.ledger.physical_ccd_baseline = disk.physical_ccd_baseline;
        } else if self.ledger.physical_baseline.is_none() {
            self.ledger.physical_ccd_baseline = None;
        }
        self.in_process_uids
            .retain(|u| self.ledger.managed_displays.iter().any(|d| &d.uid == u));
        self.disk_loaded = true;
    }

    /// 将旧版 v1 `PersistedVirtualDisplayState` 迁移并合并进运行时 Ledger v2。
    pub(crate) fn merge_v1_disk(&mut self, disk: PersistedVirtualDisplayState) {
        if disk.active_handles.is_empty() && disk.active_idd_slots.is_empty() {
            return;
        }
        if self.ledger.physical_baseline.is_none() {
            self.ledger.physical_baseline = disk.baseline_snapshot;
        }
        if self.ledger.physical_ccd_baseline.is_none() {
            self.ledger.physical_ccd_baseline = disk.baseline_ccd_snapshot;
        }
        for handle in &disk.active_handles {
            let slot = Self::effective_slot(handle);
            let owner = disk.slot_owners.get(&slot).copied().unwrap_or_default();
            let lifetime = match owner {
                VirtualDisplayOwnerKind::PrivacyTakeover => VirtualDisplayLifetime::PrivacyOverlay,
                VirtualDisplayOwnerKind::HeadlessPrimary | VirtualDisplayOwnerKind::UserManual => {
                    VirtualDisplayLifetime::SessionEphemeral
                }
            };
            let matched_idd = disk.active_idd_slots.iter().find(|s| s.slot == slot);
            let device_name = device_name_from_token(&handle.token)
                .map(str::to_owned)
                .or_else(|| matched_idd.map(|s| s.device_name.clone()))
                .unwrap_or_default();
            let exists = self.ledger.managed_displays.iter().any(|cur| {
                (!handle.token.is_empty() && cur.token == handle.token)
                    || (!device_name.is_empty()
                        && same_device_identity(&cur.device_name, &device_name))
            });
            if !exists {
                self.ledger.managed_displays.push(ManagedVirtualDisplay {
                    uid: format!("migrated-v1-slot-{slot}-{}", handle.display_id),
                    device_name,
                    protocol: matched_idd
                        .map(|s| s.protocol)
                        .unwrap_or(IddDriverProtocol::PreAttachedIdd),
                    driver_index: matched_idd
                        .map(|s| s.driver_index)
                        .unwrap_or(u16::from(slot)),
                    slot,
                    lifetime,
                    mode: handle.mode,
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    token: handle.token.clone(),
                    display_id: handle.display_id,
                    headless_primary: owner == VirtualDisplayOwnerKind::HeadlessPrimary,
                    seen_live_in_os: false,
                    loaded_from_disk: true,
                });
            }
        }
        for idd in disk.active_idd_slots {
            if !self.ledger.pending_idd_slots.iter().any(|s| {
                s.slot == idd.slot && same_device_identity(&s.device_name, &idd.device_name)
            }) {
                self.ledger.pending_idd_slots.push(idd);
            }
        }
    }
}

/// 跨平台设备身份比对：Windows 设备名大小写无关，macOS `cgdisplay:` 比较不可变 `u32` ID。
pub(crate) fn same_device_identity(left: &str, right: &str) -> bool {
    if left.eq_ignore_ascii_case(right) {
        return true;
    }
    match (
        crate::platform::mac_virtual_display::parse_cg_display_id(left),
        crate::platform::mac_virtual_display::parse_cg_display_id(right),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// 旧版 v1 恢复文件数据结构（仅用于向上兼容迁移与清理）。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct PersistedVirtualDisplayState {
    pub(crate) schema_version: u32,
    pub(crate) active_handles: Vec<VirtualDisplayHandle>,
    pub(crate) active_idd_slots: Vec<PluggedIddSlot>,
    pub(crate) slot_owners: HashMap<u8, VirtualDisplayOwnerKind>,
    pub(crate) baseline_snapshot: Option<DisplayTopologySnapshot>,
    pub(crate) baseline_ccd_snapshot: Option<CcdActiveTopologySnapshot>,
}

/// 计算指定配置根目录下 Ledger v2 文件的完整路径（`virtual_display_ledger.json`）。
pub fn virtual_display_ledger_path(config_root: &Path) -> PathBuf {
    config_root.join(VIRTUAL_DISPLAY_LEDGER_FILENAME)
}

/// 计算指定配置根目录下旧版 v1 虚拟显示器状态文件的完整路径（`virtual_display_state.json`）。
pub fn virtual_display_state_path(config_root: &Path) -> PathBuf {
    config_root.join(VIRTUAL_DISPLAY_STATE_FILENAME)
}

/// 从磁盘读取并校验指定 JSON 文件长度与内容。
fn read_bounded_json_str(path: &Path, label: &'static str) -> Result<Option<String>, InfraError> {
    ensure_regular_or_missing(path)?;
    let len = match fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(InfraError::storage_io(label, e)),
    };
    if len > MAX_PERSISTED_STATE_BYTES {
        return Err(state_err(format!("状态文件过大（{len} 字节）")));
    }
    match fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(InfraError::storage_io(label, e)),
    }
}

/// 从磁盘加载 Ledger v2 文件；若路径上仍存旧版 v1 格式则按 v1 解析供兼容迁移。
pub(crate) fn load_ledger_v2(path: &Path) -> Result<Option<VirtualDisplayLedger>, InfraError> {
    let Some(raw) = read_bounded_json_str(path, "读取虚拟显示器账本")? else {
        return Ok(None);
    };
    let parsed: VirtualDisplayLedger =
        serde_json::from_str(&raw).map_err(|e| state_err(format!("解析状态文件失败：{e}")))?;
    if parsed.schema_version != VIRTUAL_DISPLAY_LEDGER_SCHEMA_VERSION {
        return Err(state_err(format!(
            "不支持的账本版本：{}",
            parsed.schema_version
        )));
    }
    Ok(Some(parsed))
}

/// 从磁盘加载旧版 v1 恢复状态文件。
pub(crate) fn load_legacy_v1_state(
    path: &Path,
) -> Result<Option<PersistedVirtualDisplayState>, InfraError> {
    let Some(raw) = read_bounded_json_str(path, "读取旧版虚拟显示器状态")? else {
        return Ok(None);
    };
    let parsed: PersistedVirtualDisplayState =
        serde_json::from_str(&raw).map_err(|e| state_err(format!("解析状态文件失败：{e}")))?;
    if parsed.schema_version != VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION {
        return Err(state_err("不支持的状态版本"));
    }
    Ok(Some(parsed))
}

/// 从 Ledger v2 或旧版 v1 文件中提取崩溃前保存的 CCD 基线快照（供看门狗进程恢复使用）。
#[cfg(windows)]
pub(crate) fn load_saved_ccd_baseline_any(config_root: &Path) -> Option<CcdActiveTopologySnapshot> {
    if let Ok(Some(v2)) = load_ledger_v2(&virtual_display_ledger_path(config_root))
        && v2.physical_ccd_baseline.is_some()
    {
        return v2.physical_ccd_baseline;
    }
    load_legacy_v1_state(&virtual_display_state_path(config_root))
        .ok()
        .flatten()
        .and_then(|v1| v1.baseline_ccd_snapshot)
}

/// 原子持久化 Ledger v2（过滤仅运行时观测的 `External` 外部屏）；当常驻配置为默认且无受管屏与基线时幂等删除文件。
pub(crate) fn save_ledger_v2(path: &Path, ledger: &VirtualDisplayLedger) -> Result<(), InfraError> {
    let mut payload = ledger.clone();
    payload
        .managed_displays
        .retain(|d| d.lifetime != VirtualDisplayLifetime::External);
    if payload.is_empty_and_default() {
        return remove_persisted_file(path);
    }
    payload.schema_version = VIRTUAL_DISPLAY_LEDGER_SCHEMA_VERSION;
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|e| state_err(format!("序列化账本失败：{e}")))?;
    atomic_write_file(path, &bytes)
}

/// 轻量读取 Ledger 文件修改时间戳与字节长度，用于跨进程变更快速检测。
pub(crate) fn read_ledger_file_stamp(path: &Path) -> Option<(std::time::SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    Some((modified, meta.len()))
}

/// 幂等移除指定状态或账本文件。
pub(crate) fn remove_persisted_file(path: &Path) -> Result<(), InfraError> {
    ensure_regular_or_missing(path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(InfraError::storage_io("清理虚拟显示器状态文件", err)),
    }
}
