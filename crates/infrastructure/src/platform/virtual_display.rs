//! 虚拟显示器核心领域适配模型、`VirtualDisplayDriverBackend` 抽象与 `WindowsDisplayBackend` 生产实现。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::ports::media::{VirtualDisplayHandle, VirtualDisplaySpec};
pub use nndesk_domain::{
    VirtualDisplayControlModel, VirtualDisplayDriverKind, VirtualDisplayMode,
    classify_virtual_driver,
};
use serde::{Deserialize, Serialize};

pub use crate::platform::{
    virtual_display_ccd_restore::*,
    virtual_display_manager::{
        HEADLESS_RECLAIM_GRACE, SystemVirtualDisplayPort, VirtualDisplayReconciler,
    },
    virtual_display_state::*,
    virtual_display_win::{
        OnlineIddInterfaces, evaluate_virtual_display_capability,
        has_reached_min_protocol_adapters, probe_online_idd_interfaces,
    },
};
use crate::{
    error::InfraError,
    platform::{
        virtual_display_ccd::*,
        virtual_display_win::{
            capture_host_topology_snapshot, enumerate_host_display_adapters,
            is_windows_virtual_adapter_usable, wait_for_mtt_adapter_count,
            wait_for_plugged_virtual_adapter,
        },
        win_idd_driver::*,
    },
};

const IDD_ARRIVAL_TIMEOUT: Duration = Duration::from_secs(5);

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
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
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
        let right_x = |e: &DisplayTopologyEntry| {
            e.position_x
                .saturating_add(i32::try_from(e.width).unwrap_or(i32::MAX))
        };
        self.entries
            .iter()
            .filter(|e| {
                e.active && e.width > 0 && !e.device_name.eq_ignore_ascii_case(excluded_device)
            })
            .max_by(|a, b| {
                right_x(a)
                    .cmp(&right_x(b))
                    .then_with(|| b.position_y.cmp(&a.position_y))
            })
            .map(|e| (right_x(e), e.position_y))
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
    /// 返回当前驱动后端的虚拟显示器控制语义模型（默认 `CountBasedPool`）。
    fn control_model(&self) -> VirtualDisplayControlModel {
        VirtualDisplayControlModel::CountBasedPool
    }

    /// 枚举指定显示设备当前驱动支持的所有分辨率 `(width, height)` 列表，供哑显示器识别。
    fn supported_resolutions(&self, _device_name: &str) -> Vec<(u32, u32)> {
        Vec::new()
    }

    /// 枚举当前主机显示适配器列表。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError>;

    /// 采集当前主机显示拓扑基线快照。
    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        let entries = self
            .enumerate_adapters()?
            .into_iter()
            .map(|a| DisplayTopologyEntry {
                device_name: a.device_name,
                device_string: a.device_string,
                device_id: a.device_id,
                active: a.active,
                primary: a.primary,
                detected_virtual_driver: a.detected_virtual_driver,
                ..DisplayTopologyEntry::default()
            })
            .collect();
        Ok(DisplayTopologySnapshot { entries })
    }

    /// 采集会前 `QDC_ONLY_ACTIVE_PATHS` 的原始活跃 CCD 路由与 `(paths, modes)` 缓冲快照（默认返回 `Ok(None)`）。
    fn capture_ccd_topology_snapshot(
        &self,
    ) -> Result<Option<CcdActiveTopologySnapshot>, InfraError> {
        Ok(None)
    }

    /// 恢复此前保存的物理显示拓扑快照。
    fn restore_topology_snapshot(
        &self,
        _snapshot: &DisplayTopologySnapshot,
    ) -> Result<(), InfraError> {
        Ok(())
    }

    /// 结合原始 CCD 缓冲快照执行三级保底物理屏恢复，并保留 `preserved_virtual_devices` 中的活跃虚拟屏。
    fn restore_topology_preserving_virtuals(
        &self,
        snapshot: &DisplayTopologySnapshot,
        _ccd_snapshot: Option<&CcdActiveTopologySnapshot>,
        _preserved_virtual_devices: &[String],
    ) -> Result<(), InfraError> {
        self.restore_topology_snapshot(snapshot)
    }

    /// 专供 `MonitorPowerOff` 真熄屏：将指定虚拟屏置为 `(0, 0)` 主屏、关断所有物理屏信号并保留用户扩展虚拟屏在线。
    fn blank_physical_displays_for_privacy(
        &self,
        _primary_virtual_device: &str,
        _virtual_width: u32,
        _preserved_virtual_devices: &[String],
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

    /// 当计数池驱动（如 MttVDD）PnP 重启导致既有槽位设备名重排时，同步回填 IddCx 控制器槽位设备名（默认无操作）。
    fn rebind_virtual_slot_device(&self, _slot: u8, _device_name: &str) {}

    /// 根据操作系统实时在线虚拟显示设备名同步清理底层陈旧槽位状态（默认无操作）。
    fn sync_live_virtual_devices(&self, _live_devices: &[String]) {}
}

/// 组装携带槽位号、显示模式与设备令牌的 `VirtualDisplayHandle`。
fn make_slot_handle(
    id: u16,
    slot: u8,
    mode: VirtualDisplayMode,
    dev: &str,
) -> VirtualDisplayHandle {
    VirtualDisplayHandle::with_slot_mode(id, slot, mode, format!("slot={slot};device={dev}"))
}

/// 首次插屏和冷启动重试共用设备令牌，编号仅供展示，避免因系统重排而拔错槽位。
pub(super) fn idd_slot_handle(entry: &PluggedIddSlot) -> VirtualDisplayHandle {
    let mode = if entry.mode == VirtualDisplayMountMode::SuperScreenExclusive {
        VirtualDisplayMode::SuperScreenExclusive
    } else {
        VirtualDisplayMode::Extend
    };
    make_slot_handle(
        u16::from(entry.slot) + 1,
        entry.slot,
        mode,
        &entry.device_name,
    )
}

/// 基于真实 Windows IddCx 管道/IOCTL 握手 + 内存态 CCD/GDI (`dwFlags = 0`) 的生产后端。
#[derive(Clone)]
pub struct WindowsDisplayBackend {
    idd_controller: Arc<IddDriverController>,
}

impl std::fmt::Debug for WindowsDisplayBackend {
    /// 格式化 `WindowsDisplayBackend` 调试摘要。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowsDisplayBackend").finish()
    }
}

impl Default for WindowsDisplayBackend {
    /// 构造默认 Windows 虚拟显示器驱动后端。
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsDisplayBackend {
    /// 构造默认生产 Windows 虚拟显示器后端。
    pub fn new() -> Self {
        Self::with_idd_controller(Arc::new(IddDriverController::system()))
    }

    /// 注入自定义 `IddDriverController`。
    pub fn with_idd_controller(idd_controller: Arc<IddDriverController>) -> Self {
        Self { idd_controller }
    }

    /// 从实时操作系统枚举结果观测活跃 MttVDD 虚拟屏数量与其余在线屏当前分辨率模式。
    ///
    /// 设计约束：`observed_mtt_count` 统计**当前所有活跃 MttVDD 适配器**（含 `exclude_device`），
    /// 以便上层严格执行 `add => observed + 1`、`remove => observed.saturating_sub(1)`；
    /// `active_modes` 则排除 `exclude_device`，确保删除时只保留仍将存活的虚拟屏模式。
    fn observe_mtt_state(&self, exclude_device: Option<&str>) -> (u8, Vec<(u32, u32, u16)>) {
        let Ok(adapters) = self.enumerate_adapters() else {
            return (0, Vec::new());
        };
        let is_mtt = |a: &DisplayAdapterInfo| {
            a.active
                && a.detected_virtual_driver == Some(VirtualDisplayDriverKind::IddSampleOrMttVdd)
        };
        let observed_count =
            u8::try_from(adapters.iter().filter(|a| is_mtt(a)).count()).unwrap_or(u8::MAX);
        let snap = self.capture_topology_snapshot().ok();
        let mut active_modes = Vec::new();
        for adapter in adapters.into_iter().filter(|a| is_mtt(a)) {
            if exclude_device.is_some_and(|ex| adapter.device_name.eq_ignore_ascii_case(ex)) {
                continue;
            }
            if let Some(entry) = snap.as_ref().and_then(|s| {
                s.entries
                    .iter()
                    .find(|e| e.device_name.eq_ignore_ascii_case(&adapter.device_name))
            }) && entry.width >= 640
                && entry.height >= 480
            {
                active_modes.push((entry.width, entry.height, entry.refresh_hz.clamp(30, 240)));
            }
        }
        (observed_count, active_modes)
    }

    /// 根据当前显示适配器元数据解析孤儿虚拟屏所属的 IddCx 控制协议，并统计同协议下其余所有适配器数（含非活跃）。
    ///
    /// 设计约束：
    /// - 统计包含同协议下的**非活跃与未登记**适配器，确保存在任何其他同协议屏时都不触发 MttVDD 全局 `count=0` 误删；
    /// - Amyuni 未登记孤儿屏无法确定真实槽位号（不一定在 slot 0），因此仅做 CCD 路径分离而不盲关 slot 0。
    fn resolve_untracked_driver_protocol(
        &self,
        device_name: &str,
    ) -> Option<(IddDriverProtocol, usize)> {
        let adapters = self.enumerate_adapters().ok()?;
        let protocol_of = |adapter: &DisplayAdapterInfo| -> Option<IddDriverProtocol> {
            match adapter.detected_virtual_driver {
                Some(VirtualDisplayDriverKind::IddSampleOrMttVdd) => {
                    Some(IddDriverProtocol::MttVdd)
                }
                _ => None,
            }
        };
        let target = adapters
            .iter()
            .find(|item| item.device_name.eq_ignore_ascii_case(device_name))?;
        let protocol = protocol_of(target)?;
        let other_same_protocol_adapters = adapters
            .iter()
            .filter(|item| {
                !item.device_name.eq_ignore_ascii_case(device_name)
                    && protocol_of(item) == Some(protocol)
            })
            .count();
        Some((protocol, other_same_protocol_adapters))
    }
}

impl VirtualDisplayDriverBackend for WindowsDisplayBackend {
    /// 返回 Windows 当前生效虚拟显示驱动的控制语义模型。
    fn control_model(&self) -> VirtualDisplayControlModel {
        self.idd_controller.control_model()
    }

    /// 查询指定 Windows 显示设备当前支持的所有 `(width, height)` 分辨率列表。
    fn supported_resolutions(&self, device_name: &str) -> Vec<(u32, u32)> {
        #[cfg(windows)]
        {
            crate::platform::virtual_display_win::enumerate_supported_modes(device_name)
                .map(|modes| modes.into_iter().map(|m| (m.width, m.height)).collect())
                .unwrap_or_default()
        }
        #[cfg(not(windows))]
        {
            let _ = device_name;
            Vec::new()
        }
    }

    /// 枚举当前 Windows 宿主在线显示适配器。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        enumerate_host_display_adapters()
    }
    /// 采集当前 Windows GDI 显示拓扑基线快照。
    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        capture_host_topology_snapshot()
    }
    /// 采集当前 Windows `QDC_ONLY_ACTIVE_PATHS` 原始活跃 CCD 缓冲快照。
    fn capture_ccd_topology_snapshot(
        &self,
    ) -> Result<Option<CcdActiveTopologySnapshot>, InfraError> {
        #[cfg(windows)]
        return capture_active_ccd_topology_snapshot().map(Some);
        #[cfg(not(windows))]
        Ok(None)
    }
    /// 还原此前保存的宿主显示拓扑快照。
    fn restore_topology_snapshot(
        &self,
        snapshot: &DisplayTopologySnapshot,
    ) -> Result<(), InfraError> {
        restore_host_topology_snapshot(snapshot)
    }
    /// 结合原始 CCD 快照三级保底还原物理屏并保留用户扩展虚拟屏在线。
    fn restore_topology_preserving_virtuals(
        &self,
        snap: &DisplayTopologySnapshot,
        ccd: Option<&CcdActiveTopologySnapshot>,
        keep: &[String],
    ) -> Result<(), InfraError> {
        restore_host_topology_with_ccd(snap, ccd, keep)
    }
    /// 将防窥虚拟屏切为主屏并用 CCD 关断全部物理屏信号（保留用户扩展虚拟屏）。
    fn blank_physical_displays_for_privacy(
        &self,
        vdev: &str,
        vw: u32,
        keep: &[String],
    ) -> Result<(), InfraError> {
        blank_physical_displays_keep_virtual_ccd(vdev, vw, keep)
    }
    /// 按规格创建或激活默认槽位 Windows 虚拟显示器。
    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        let mode = if spec.make_primary || spec.mode == VirtualDisplayMode::SuperScreenExclusive {
            VirtualDisplayMountMode::SuperScreenExclusive
        } else {
            VirtualDisplayMountMode::Extended
        };
        self.create_virtual_display_in_slot(spec.slot, spec, mode, &[])
            .map(|(h, _)| h)
    }
    /// 主动插屏从驱动记录派生句柄，使跨进程清理可恢复同一身份，预挂载适配器仍遵循枚举编号。
    fn create_virtual_display_in_slot(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        claimed_devices: &[String],
    ) -> Result<(VirtualDisplayHandle, Option<PluggedIddSlot>), InfraError> {
        let (w, h, hz) = (spec.width, spec.height, spec.refresh_hz);
        let domain_mode = if mode == VirtualDisplayMountMode::SuperScreenExclusive {
            VirtualDisplayMode::SuperScreenExclusive
        } else {
            VirtualDisplayMode::Extend
        };
        let is_unclaimed = |dev: &str| !claimed_devices.iter().any(|c| c.eq_ignore_ascii_case(dev));
        let try_activate = |a: &DisplayAdapterInfo, snap: &DisplayTopologySnapshot| {
            activate_windows_virtual_adapter(a, snap, w, h, hz, mode)
        };
        let preferred_driver = self.idd_controller.preferred_driver();
        if should_try_preattached_preferred_first(preferred_driver.as_deref())
            && let Some(pref) = preferred_driver.as_deref()
            && let Ok(adapters) = self.enumerate_adapters()
        {
            let matching: Vec<_> = rank_usable_virtual_adapters_with_preference(
                &adapters,
                is_windows_virtual_adapter_usable,
                Some(pref),
            )
            .into_iter()
            .filter(|(_, item)| {
                item.detected_virtual_driver
                    .is_some_and(|k| k.matches_selector(pref))
                    && is_unclaimed(&item.device_name)
            })
            .collect();
            if !matching.is_empty()
                && let Ok(snapshot) = self.capture_topology_snapshot()
            {
                for (idx, adapter) in matching {
                    if try_activate(&adapter, &snapshot).is_ok() {
                        let id = u16::try_from(idx.saturating_add(1)).unwrap_or(1);
                        return Ok((
                            make_slot_handle(id, slot, domain_mode, &adapter.device_name),
                            None,
                        ));
                    }
                }
            }
        }

        let (observed_mtt_count, active_mtt_modes) = self.observe_mtt_state(None);
        let plugged_diag = match self.idd_controller.plug_in_slot(
            slot,
            w,
            h,
            hz,
            mode,
            MttObservedState {
                active_count: observed_mtt_count,
                active_modes: &active_mtt_modes,
            },
        ) {
            Ok((protocol, driver_index)) => {
                let min_protocol_adapters = (protocol == IddDriverProtocol::MttVdd).then(|| {
                    usize::from(
                        observed_mtt_count
                            .saturating_add(1)
                            .min(MAX_EXTENDED_VIRTUAL_DISPLAYS as u8),
                    )
                });
                let arrived = wait_for_plugged_virtual_adapter(
                    claimed_devices,
                    Some(protocol.stable_id()),
                    min_protocol_adapters,
                    IDD_ARRIVAL_TIMEOUT,
                );
                let adapter = match arrived {
                    Ok(a) => a,
                    Err(e) => {
                        let (rollback_count, rollback_modes) = self.observe_mtt_state(None);
                        let _ = self.idd_controller.unplug_slot(
                            slot,
                            rollback_count.max(observed_mtt_count.saturating_add(1)),
                            &rollback_modes,
                        );
                        return Err(e);
                    }
                };
                let snapshot = self.capture_topology_snapshot()?;
                if let Err(err) = try_activate(&adapter, &snapshot) {
                    let fallback_ok = (w, h, hz) != (1920, 1080, 60)
                        && activate_windows_virtual_adapter(
                            &adapter, &snapshot, 1920, 1080, 60, mode,
                        )
                        .is_ok();
                    if !fallback_ok {
                        let (rollback_count, rollback_modes) =
                            self.observe_mtt_state(Some(&adapter.device_name));
                        let _ = self.idd_controller.unplug_slot(
                            slot,
                            rollback_count.max(observed_mtt_count.saturating_add(1)),
                            &rollback_modes,
                        );
                        if protocol == IddDriverProtocol::MttVdd && observed_mtt_count > 0 {
                            wait_for_mtt_adapter_count(
                                usize::from(observed_mtt_count),
                                Duration::from_secs(3),
                            );
                        }
                        return Err(err);
                    }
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
                return Ok((idd_slot_handle(&record), Some(record)));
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
        .filter(|(_, item)| is_unclaimed(&item.device_name))
        .collect();
        if usable.is_empty() {
            if let Some(diag) = plugged_diag {
                return Err(diag.into_infra_error());
            }
            return Err(InfraError::VirtualDisplay {
                reason: format!(
                    "未找到可用签名 IddCx 驱动（{}x{}@{}Hz）",
                    spec.width, spec.height, spec.refresh_hz
                ),
            });
        }

        let snapshot = self.capture_topology_snapshot()?;
        let mut errors = Vec::new();
        for (idx, adapter) in usable {
            match try_activate(&adapter, &snapshot) {
                Ok(()) => {
                    let id = u16::try_from(idx.saturating_add(1)).unwrap_or(1);
                    return Ok((
                        make_slot_handle(id, slot, domain_mode, &adapter.device_name),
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

    /// 分离 Windows 虚拟显示路径并通知 IddCx 控制器拔除对应槽位；
    /// 若句柄不含 `slot=`（孤儿/预存在虚拟屏兜底卸载），则按适配器驱动家族同步通知底层 IddCx 下调屏数/拔槽位。
    /// CCD 查询或分离失败时禁止继续写驱动，避免绕过系统的拓扑保护。
    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        let device_name = device_name_from_token(&handle.token);
        let untracked_protocol = if slot_from_token(&handle.token).is_none() {
            device_name.and_then(|dev| self.resolve_untracked_driver_protocol(dev))
        } else {
            None
        };
        let (observed_mtt_count, remaining_mtt_modes) = self.observe_mtt_state(device_name);
        execute_windows_virtual_display_destroy(
            handle,
            untracked_protocol,
            &self.idd_controller,
            observed_mtt_count,
            &remaining_mtt_modes,
            detach_windows_virtual_adapter,
        )?;
        if observed_mtt_count > 1 {
            wait_for_mtt_adapter_count(usize::from(observed_mtt_count - 1), IDD_ARRIVAL_TIMEOUT);
        }
        Ok(())
    }
    /// 批量拔除跨进程持久化的遗留 IddCx 虚拟屏槽位。
    fn unplug_persisted_idd_slots(&self, slots: &[PluggedIddSlot]) -> Result<(), InfraError> {
        let (observed_mtt_count, active_mtt_modes) = self.observe_mtt_state(None);
        self.idd_controller
            .unplug_persisted_slots(slots, observed_mtt_count, &active_mtt_modes)
    }
    /// 更新 IddCx 控制器首选虚拟屏驱动选择器。
    fn set_preferred_driver(&self, preferred: Option<String>) {
        self.idd_controller.set_preferred_driver(preferred);
    }
    /// 当 MttVDD PnP 重启导致设备编号漂移时，同步更新驱动控制器中的槽位设备名绑定。
    fn rebind_virtual_slot_device(&self, slot: u8, device_name: &str) {
        let _ = self
            .idd_controller
            .bind_slot_device_name(slot, device_name.to_owned());
    }
    /// 将当前实时在线的虚拟显示器设备名同步给 IddCx 控制器以清理陈旧槽位记录。
    fn sync_live_virtual_devices(&self, live_devices: &[String]) {
        self.idd_controller.prune_stale_slots(live_devices);
    }
}

/// 分离前核对驱动绑定，分离后按原快照复核，防止 CCD 等待期间复用的槽位被旧请求拔除。
/// 只有明确设备名且 CCD 分离成功后才能写驱动，两个分支都向调用者说明路径已分离的部分失败。
pub fn execute_windows_virtual_display_destroy<F>(
    handle: &VirtualDisplayHandle,
    untracked_protocol: Option<(IddDriverProtocol, usize)>,
    idd_controller: &IddDriverController,
    observed_mtt_count: u8,
    remaining_mtt_modes: &[(u32, u32, u16)],
    detach_adapter: F,
) -> Result<(), InfraError>
where
    F: FnOnce(&str) -> Result<(), InfraError>,
{
    let device_name =
        device_name_from_token(&handle.token).ok_or_else(|| InfraError::VirtualDisplay {
            reason: "缺少显示设备名，无法核验显示路径，已停止卸载".to_owned(),
        })?;
    let slot = slot_from_token(&handle.token);
    let (bindings, _) = idd_controller.active_slots_and_heartbeat();
    if bindings.iter().any(|entry| {
        !entry.device_name.is_empty()
            && (Some(entry.slot) == slot) != entry.device_name.eq_ignore_ascii_case(device_name)
    }) {
        return Err(InfraError::VirtualDisplay {
            reason: "虚拟屏槽位绑定已变化，请刷新显示器列表后重试".to_owned(),
        });
    }
    detach_adapter(device_name)?;
    let result = if let Some(slot) = slot {
        idd_controller.unplug_slot_if(slot, observed_mtt_count, remaining_mtt_modes, |entry| {
            bindings.contains(entry)
        })
    } else if let Some((protocol, other_same_protocol_adapters)) = untracked_protocol {
        if protocol == IddDriverProtocol::MttVdd && observed_mtt_count > 0 {
            idd_controller.unplug_untracked_protocol_observed(
                protocol,
                observed_mtt_count,
                remaining_mtt_modes,
            )
        } else {
            idd_controller.unplug_untracked_protocol(protocol, other_same_protocol_adapters)
        }
    } else {
        Ok(())
    };
    result.map_err(|driver_err| InfraError::VirtualDisplay {
        reason: format!(
            "已分离显示路径，但同步更新底层虚拟屏驱动失败（重启后可能复现）：{driver_err}"
        ),
    })
}

/// 判断给定用户首选虚拟屏驱动选择器是否属于非主动插屏协议的已挂载第三方适配器。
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
