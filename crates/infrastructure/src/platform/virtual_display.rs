//! 虚拟显示器核心领域适配模型、`VirtualDisplayDriverBackend` 抽象与 `WindowsDisplayBackend` 生产实现。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::ports::media::{VirtualDisplayHandle, VirtualDisplaySpec};
use nndesk_domain::VirtualDisplayMode;
use serde::{Deserialize, Serialize};

pub use crate::platform::{
    virtual_display_manager::SystemVirtualDisplayPort,
    virtual_display_state::{
        TopologyRestoreOp, TopologyRestorePlan, VIRTUAL_DISPLAY_STATE_FILENAME,
        VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION, classify_virtual_driver,
        compute_primary_switch_shifts, device_name_from_token, format_disp_change_error,
        is_device_currently_attached, is_virtual_topology_entry, pick_plugged_virtual_adapter,
        plan_primary_detach_promotion, plan_topology_restore, probe_from_adapters,
        rank_usable_virtual_adapters, rank_usable_virtual_adapters_with_preference,
        select_best_display_mode, slot_from_token, virtual_display_state_path,
    },
    virtual_display_win::{
        OnlineIddInterfaces, evaluate_virtual_display_capability, probe_online_idd_interfaces,
    },
};
use crate::{
    error::InfraError,
    platform::{
        virtual_display_ccd::{
            activate_windows_virtual_adapter, detach_windows_virtual_adapter,
            restore_host_topology_snapshot,
        },
        virtual_display_win::{
            capture_host_topology_snapshot, enumerate_host_display_adapters,
            is_windows_virtual_adapter_usable, wait_for_plugged_virtual_adapter,
        },
        win_idd_driver::{
            IddDriverController, IddDriverProtocol, PluggedIddSlot, VirtualDisplayMountMode,
        },
    },
};

const IDD_ARRIVAL_TIMEOUT: Duration = Duration::from_millis(1200);

/// 识别到的常见虚拟显示器驱动家族分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayDriverKind {
    NndeskIdd,
    SudoVda,
    GameViewerVdd,
    IddSampleOrMttVdd,
    ParsecVdd,
    OrayVdd,
    ThirdPartyVirtualDisplay,
}

impl VirtualDisplayDriverKind {
    /// 返回面向用户提示的驱动名称。
    pub fn display_name(self) -> &'static str {
        match self {
            Self::NndeskIdd => "NNDesk Virtual Display (IddCx)",
            Self::SudoVda => "SudoVDA Virtual Display (SudoMaker)",
            Self::GameViewerVdd => "GameViewer / UU Remote Virtual Display",
            Self::IddSampleOrMttVdd => "Virtual Display Driver (IddCx/MttVDD)",
            Self::ParsecVdd => "Parsec Virtual Display Adapter",
            Self::OrayVdd => "Oray / ToDesk Virtual Display",
            Self::ThirdPartyVirtualDisplay => "第三方虚拟显示器驱动 (Amyuni/Spacedesk)",
        }
    }

    /// 返回跨持久化与 UI 下拉选择器通用的稳定驱动家族标识。
    pub const fn stable_id(self) -> &'static str {
        match self {
            Self::NndeskIdd => "nndesk_idd",
            Self::SudoVda => "sudo_vda",
            Self::IddSampleOrMttVdd => "mtt_vdd",
            Self::ParsecVdd => "parsec_vdd",
            Self::GameViewerVdd => "gameviewer_vdd",
            Self::OrayVdd => "oray_vdd",
            Self::ThirdPartyVirtualDisplay => "third_party_vdd",
        }
    }

    /// 判断当前驱动家族是否匹配给定选择器（支持稳定 ID、协议 ID 或中英文展示名关键字）。
    pub fn matches_selector(self, selector: &str) -> bool {
        let lower = selector.trim().to_ascii_lowercase();
        if lower.is_empty() || lower == "auto" {
            return false;
        }
        if self.stable_id() == lower
            || self.display_name().to_ascii_lowercase().contains(&lower)
            || lower.contains(&self.display_name().to_ascii_lowercase())
        {
            return true;
        }
        match self {
            Self::NndeskIdd => lower.contains("nndesk"),
            Self::SudoVda => lower.contains("sudo"),
            Self::IddSampleOrMttVdd => {
                lower.contains("mtt")
                    || lower.contains("iddsample")
                    || lower.contains("mikethetech")
            }
            Self::ParsecVdd => lower.contains("parsec"),
            Self::GameViewerVdd => lower.contains("gameviewer") || lower.contains("uu"),
            Self::OrayVdd => {
                lower.contains("oray") || lower.contains("todesk") || lower.contains("sunlogin")
            }
            Self::ThirdPartyVirtualDisplay => {
                lower == "amyuni_usbmmidd_v2"
                    || lower.contains("amyuni")
                    || lower.contains("usbmmidd")
                    || lower.contains("spacedesk")
            }
        }
    }

    /// 返回驱动选择优先级（数值越小优先级越高）。
    ///
    /// 设计取舍：将 `SudoVda` 从 `IddSampleOrMttVdd` 中独立出来并排在 `NndeskIdd` 之后、
    /// `IddSampleOrMttVdd` 之前，便于同时安装多套虚拟屏驱动时优先利用原生动态分辨率协议。
    pub fn priority_rank(self) -> u8 {
        match self {
            Self::NndeskIdd => 0,
            Self::SudoVda => 1,
            Self::IddSampleOrMttVdd => 2,
            Self::ParsecVdd => 3,
            Self::GameViewerVdd => 4,
            Self::OrayVdd => 5,
            Self::ThirdPartyVirtualDisplay => 6,
        }
    }
}

/// 操作系统枚举出的单个显示适配器元数据。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisplayAdapterInfo {
    pub device_name: String,
    pub device_string: String,
    pub device_id: String,
    pub active: bool,
    pub primary: bool,
    pub mirroring_driver: bool,
    pub detected_virtual_driver: Option<VirtualDisplayDriverKind>,
}

/// 单个显示器在拓扑快照中的完整几何与模式记录。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayTopologyEntry {
    pub device_name: String,
    pub device_string: String,
    pub device_id: String,
    pub active: bool,
    pub primary: bool,
    pub position_x: i32,
    pub position_y: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub bits_per_pel: u32,
    pub detected_virtual_driver: Option<VirtualDisplayDriverKind>,
}

/// 激活虚拟显示器前采集的完整物理显示拓扑基线快照。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayTopologySnapshot {
    pub entries: Vec<DisplayTopologyEntry>,
}

impl DisplayTopologySnapshot {
    /// 计算现有活跃显示器的最右边界 X 坐标。
    pub fn right_most_active_edge(&self) -> i32 {
        self.entries
            .iter()
            .filter(|entry| entry.active && entry.width > 0)
            .map(|entry| entry.position_x.saturating_add(entry.width as i32))
            .max()
            .unwrap_or(1920)
    }

    /// 计算排除指定设备 `excluded_device` 后其余活跃显示器的最右边缘 `(right_x, top_y)`。
    pub fn right_most_active_edge_excluding(&self, excluded_device: &str) -> (i32, i32) {
        self.entries
            .iter()
            .filter(|entry| {
                entry.active
                    && entry.width > 0
                    && !entry.device_name.eq_ignore_ascii_case(excluded_device)
            })
            .max_by(|a, b| {
                let right_a = a
                    .position_x
                    .saturating_add(i32::try_from(a.width).unwrap_or(i32::MAX));
                let right_b = b
                    .position_x
                    .saturating_add(i32::try_from(b.width).unwrap_or(i32::MAX));
                right_a
                    .cmp(&right_b)
                    .then_with(|| b.position_y.cmp(&a.position_y))
            })
            .map(|entry| {
                let right_x = entry
                    .position_x
                    .saturating_add(i32::try_from(entry.width).unwrap_or(i32::MAX));
                (right_x, entry.position_y)
            })
            .unwrap_or((0, 0))
    }

    /// 返回快照中活跃的物理主屏设备名（若存在）。
    pub fn primary_physical_device(&self) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| entry.active && entry.primary && !is_virtual_topology_entry(entry))
            .map(|entry| entry.device_name.as_str())
    }

    /// 统计快照中当前活跃的物理显示器数量。
    pub fn active_physical_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.active && entry.width > 0 && !is_virtual_topology_entry(entry))
            .count()
    }
}

/// 虚拟显示器支持的候选显示模式（分辨率、刷新率与色深）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DisplayModeCandidate {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub bits_per_pel: u32,
}

/// 本机显示适配器与虚拟显示器驱动探测结果摘要。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VirtualDisplayProbeReport {
    pub adapters: Vec<DisplayAdapterInfo>,
    pub virtual_drivers: Vec<VirtualDisplayDriverKind>,
}

impl VirtualDisplayProbeReport {
    /// 判断当前系统是否至少识别到一个虚拟显示器驱动。
    pub fn has_virtual_driver(&self) -> bool {
        !self.virtual_drivers.is_empty()
    }
}

/// 超级屏驱动控制与拓扑快照后端抽象。
pub trait VirtualDisplayDriverBackend: Send + Sync {
    /// 枚举当前主机显示适配器列表。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError>;

    /// 采集当前主机显示拓扑基线快照。
    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        let adapters = self.enumerate_adapters()?;
        Ok(DisplayTopologySnapshot {
            entries: adapters
                .into_iter()
                .map(|adapter| DisplayTopologyEntry {
                    device_name: adapter.device_name,
                    device_string: adapter.device_string,
                    device_id: adapter.device_id,
                    active: adapter.active,
                    primary: adapter.primary,
                    position_x: 0,
                    position_y: 0,
                    width: 0,
                    height: 0,
                    refresh_hz: 0,
                    bits_per_pel: 0,
                    detected_virtual_driver: adapter.detected_virtual_driver,
                })
                .collect(),
        })
    }

    /// 恢复此前保存的物理显示拓扑快照。
    fn restore_topology_snapshot(
        &self,
        _snapshot: &DisplayTopologySnapshot,
    ) -> Result<(), InfraError> {
        Ok(())
    }

    /// 调用虚拟显示驱动创建或激活指定规格的虚拟显示器。
    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError>;

    /// 按显式槽位与挂载模式握手挂载虚拟屏，默认委托 `create_virtual_display`。
    fn create_virtual_display_in_slot(
        &self,
        _slot: u8,
        spec: VirtualDisplaySpec,
        _mode: VirtualDisplayMountMode,
        _claimed_devices: &[String],
    ) -> Result<(VirtualDisplayHandle, Option<PluggedIddSlot>), InfraError> {
        let handle = self.create_virtual_display(spec)?;
        Ok((handle, None))
    }

    /// 通过驱动卸载或分离指定虚拟显示器。
    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError>;

    /// 冷启动或全量清理时按持久化槽位表通知 IddCx 驱动彻底拔屏。
    fn unplug_persisted_idd_slots(&self, _slots: &[PluggedIddSlot]) -> Result<(), InfraError> {
        Ok(())
    }

    /// 设置用户首选虚拟显示器驱动标识（`None` 或 `"auto"` 表示自动选择，默认无操作）。
    fn set_preferred_driver(&self, _preferred: Option<String>) {}
}

/// 基于真实 Windows IddCx 管道/IOCTL 握手 + 内存态 CCD/GDI (`dwFlags = 0`) 的生产后端。
#[derive(Clone)]
pub struct WindowsDisplayBackend {
    idd_controller: Arc<IddDriverController>,
}

impl std::fmt::Debug for WindowsDisplayBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowsDisplayBackend").finish()
    }
}

impl Default for WindowsDisplayBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsDisplayBackend {
    /// 构造默认生产 Windows 虚拟显示器后端。
    pub fn new() -> Self {
        Self {
            idd_controller: Arc::new(IddDriverController::system()),
        }
    }

    /// 注入自定义 `IddDriverController`。
    pub fn with_idd_controller(idd_controller: Arc<IddDriverController>) -> Self {
        Self { idd_controller }
    }
}

impl VirtualDisplayDriverBackend for WindowsDisplayBackend {
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        enumerate_host_display_adapters()
    }

    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        capture_host_topology_snapshot()
    }

    fn restore_topology_snapshot(
        &self,
        snapshot: &DisplayTopologySnapshot,
    ) -> Result<(), InfraError> {
        restore_host_topology_snapshot(snapshot)
    }

    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        let mode = if spec.make_primary || spec.mode == VirtualDisplayMode::SuperScreenExclusive {
            VirtualDisplayMountMode::SuperScreenExclusive
        } else {
            VirtualDisplayMountMode::Extended
        };
        let (handle, _) = self.create_virtual_display_in_slot(spec.slot, spec, mode, &[])?;
        Ok(handle)
    }

    fn create_virtual_display_in_slot(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        claimed_devices: &[String],
    ) -> Result<(VirtualDisplayHandle, Option<PluggedIddSlot>), InfraError> {
        let domain_mode = if mode == VirtualDisplayMountMode::SuperScreenExclusive {
            VirtualDisplayMode::SuperScreenExclusive
        } else {
            VirtualDisplayMode::Extend
        };

        let preferred_driver = self.idd_controller.preferred_driver();
        // 根因修复：当用户明确选择了非主动插屏协议的已挂载第三方虚拟屏驱动（如 GameViewer/UU、Oray/ToDesk、SudoVDA）时，
        // 优先尝试直接激活匹配该偏好的空闲虚拟适配器，避免无视用户偏好先向 MttVDD/Parsec 发送插屏指令。
        if should_try_preattached_preferred_first(preferred_driver.as_deref())
            && let Some(pref) = preferred_driver.as_deref()
            && let Ok(adapters) = self.enumerate_adapters()
        {
            let matching_preattached: Vec<_> = rank_usable_virtual_adapters_with_preference(
                &adapters,
                is_windows_virtual_adapter_usable,
                Some(pref),
            )
            .into_iter()
            .filter(|(_, item)| {
                item.detected_virtual_driver
                    .is_some_and(|kind| kind.matches_selector(pref))
                    && !claimed_devices
                        .iter()
                        .any(|c| c.eq_ignore_ascii_case(&item.device_name))
            })
            .collect();
            if !matching_preattached.is_empty()
                && let Ok(snapshot) = self.capture_topology_snapshot()
            {
                for (idx, adapter) in matching_preattached {
                    if activate_windows_virtual_adapter(
                        &adapter,
                        &snapshot,
                        spec.width,
                        spec.height,
                        spec.refresh_hz,
                        mode,
                    )
                    .is_ok()
                    {
                        return Ok((
                            VirtualDisplayHandle::with_slot_mode(
                                u16::try_from(idx.saturating_add(1)).unwrap_or(1),
                                slot,
                                domain_mode,
                                format!("slot={slot};device={}", adapter.device_name),
                            ),
                            None,
                        ));
                    }
                }
            }
        }

        let plugged_diag = match self.idd_controller.plug_in_slot(
            slot,
            spec.width,
            spec.height,
            spec.refresh_hz,
            mode,
        ) {
            Ok((protocol, driver_index)) => {
                match wait_for_plugged_virtual_adapter(
                    claimed_devices,
                    Some(protocol.stable_id()),
                    IDD_ARRIVAL_TIMEOUT,
                ) {
                    Ok(adapter) => {
                        let snapshot = self.capture_topology_snapshot()?;
                        if let Err(err) = activate_windows_virtual_adapter(
                            &adapter,
                            &snapshot,
                            spec.width,
                            spec.height,
                            spec.refresh_hz,
                            mode,
                        ) {
                            let _ = self.idd_controller.unplug_slot(slot);
                            return Err(err);
                        }
                        let _ = self
                            .idd_controller
                            .bind_slot_device_name(slot, adapter.device_name.clone());
                        let record = PluggedIddSlot {
                            slot,
                            protocol,
                            driver_index,
                            device_name: adapter.device_name.clone(),
                            mode,
                        };
                        let handle = VirtualDisplayHandle::with_slot_mode(
                            u16::from(slot).saturating_add(1),
                            slot,
                            domain_mode,
                            format!("slot={slot};device={}", adapter.device_name),
                        );
                        return Ok((handle, Some(record)));
                    }
                    Err(wait_err) => {
                        let _ = self.idd_controller.unplug_slot(slot);
                        return Err(wait_err);
                    }
                }
            }
            Err(diag) => Some(diag),
        };

        let adapters = self.enumerate_adapters()?;
        let usable: Vec<_> = rank_usable_virtual_adapters_with_preference(
            &adapters,
            is_windows_virtual_adapter_usable,
            preferred_driver.as_deref(),
        )
        .into_iter()
        .filter(|(_, item)| {
            !claimed_devices
                .iter()
                .any(|c| c.eq_ignore_ascii_case(&item.device_name))
        })
        .collect();
        if usable.is_empty() {
            if let Some(diag) = plugged_diag {
                return Err(diag.into_infra_error());
            }
            return Err(InfraError::VirtualDisplay {
                reason: format!(
                    "未找到可用的签名 IddCx 虚拟显示器驱动（请求 {}x{}@{}Hz）",
                    spec.width, spec.height, spec.refresh_hz
                ),
            });
        }

        let snapshot = self.capture_topology_snapshot()?;
        let mut errors = Vec::new();
        for (idx, adapter) in usable {
            match activate_windows_virtual_adapter(
                &adapter,
                &snapshot,
                spec.width,
                spec.height,
                spec.refresh_hz,
                mode,
            ) {
                Ok(()) => {
                    return Ok((
                        VirtualDisplayHandle::with_slot_mode(
                            u16::try_from(idx.saturating_add(1)).unwrap_or(1),
                            slot,
                            domain_mode,
                            format!("slot={slot};device={}", adapter.device_name),
                        ),
                        None,
                    ));
                }
                Err(err) => errors.push(format!("{}: {err}", adapter.device_name)),
            }
        }
        Err(InfraError::VirtualDisplay {
            reason: format!("所有候选虚拟显示器激活失败：{}", errors.join("；")),
        })
    }

    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        let mut detach_err = None;
        if let Some(device_name) = device_name_from_token(&handle.token)
            && let Err(err) = detach_windows_virtual_adapter(device_name)
        {
            detach_err = Some(err);
        }
        if let Some(slot) = slot_from_token(&handle.token) {
            self.idd_controller.unplug_slot(slot)?;
        }
        if let Some(err) = detach_err {
            return Err(err);
        }
        Ok(())
    }

    fn unplug_persisted_idd_slots(&self, slots: &[PluggedIddSlot]) -> Result<(), InfraError> {
        self.idd_controller.unplug_persisted_slots(slots)
    }

    fn set_preferred_driver(&self, preferred: Option<String>) {
        self.idd_controller.set_preferred_driver(preferred);
    }
}

/// 判断给定用户首选虚拟屏驱动选择器是否属于非主动插屏协议的已挂载第三方适配器（需先于主动 IddCx 握手尝试激活）。
pub fn should_try_preattached_preferred_first(preferred: Option<&str>) -> bool {
    let Some(sel) = preferred
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
    else {
        return false;
    };
    IddDriverProtocol::from_selector(sel).is_none()
}

/// 兼容旧名称的宿主显示探测后端别名。
pub type OsProbeOnlyDisplayBackend = WindowsDisplayBackend;
