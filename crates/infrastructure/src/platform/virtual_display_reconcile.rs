//! 虚拟显示器 Ledger v2 跨进程加载/迁移、实时拓扑对账（`observe_and_sync`）与分类回收执行器。
//!
//! @author kongweiguang

use std::sync::MutexGuard;

use nndesk_application::{
    AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplaySpec},
};
use nndesk_domain::{
    VirtualDisplayDriverKind, VirtualDisplayLifetime, VirtualDisplayMode, classify_virtual_driver,
};

use crate::{
    error::InfraError,
    platform::{
        virtual_display::{DisplayAdapterInfo, idd_slot_handle},
        virtual_display_manager::SystemVirtualDisplayPort,
        virtual_display_state::*,
        win_idd_driver::{IddDriverProtocol, PluggedIddSlot, VirtualDisplayMountMode},
    },
};

/// 根据输入路径解析 Ledger v2 主路径与可选旧版 v1 迁移源路径。
pub(crate) fn resolve_ledger_paths(
    path: std::path::PathBuf,
) -> (std::path::PathBuf, Option<std::path::PathBuf>) {
    if path.file_name().and_then(|n| n.to_str()) == Some(VIRTUAL_DISPLAY_STATE_FILENAME) {
        let v2 = path.with_file_name(VIRTUAL_DISPLAY_LEDGER_FILENAME);
        (v2, Some(path))
    } else {
        let v1 = path
            .parent()
            .map(|p| p.join(VIRTUAL_DISPLAY_STATE_FILENAME));
        (path, v1)
    }
}

/// 校验平台生成的十进制显示编号（过滤合成名与前导零）。
pub(crate) fn valid_device_number(number: &str) -> bool {
    !number.starts_with(['+', '0']) && number.parse::<u32>().is_ok()
}

/// 当 Ledger 文件损坏导致读盘失败但内存正在防窥熄屏时，锁外兜底点亮物理屏并保留所有虚拟屏。
pub(crate) fn relight_from_live_takeover(
    port: &SystemVirtualDisplayPort,
) -> Result<(), InfraError> {
    let (baseline, ccd, preserved) = {
        let rt = port.lock_runtime()?;
        let Some(base) = &rt.ledger.physical_baseline else {
            return Ok(());
        };
        if rt.privacy_takeover_refs == 0 || base.active_physical_count() == 0 {
            return Ok(());
        }
        let devices = rt
            .ledger
            .managed_displays
            .iter()
            .filter(|d| !d.device_name.trim().is_empty())
            .map(|d| d.device_name.clone())
            .collect::<Vec<_>>();
        (
            base.clone(),
            rt.ledger.physical_ccd_baseline.clone(),
            devices,
        )
    };
    port.backend()
        .restore_topology_preserving_virtuals(&baseline, ccd.as_ref(), &preserved)
}

/// 原子持久化当前运行时 Ledger v2 到磁盘并刷新文件时间戳快照。
pub(crate) fn persist_runtime_ledger(port: &SystemVirtualDisplayPort) -> Result<(), InfraError> {
    let Some(ref path) = port.ledger_path else {
        return Ok(());
    };
    {
        let rt = port.lock_runtime()?;
        save_ledger_v2(path, &rt.ledger)?;
    }
    if let Ok(mut rt) = port.lock_runtime() {
        rt.last_disk_stamp = read_ledger_file_stamp(path);
    }
    Ok(())
}

/// 从磁盘加载 Ledger v2，若检测到旧版 v1 `virtual_display_state.json` 则无损迁移并清理 v1 文件。
pub(crate) fn ensure_ledger_loaded_locked(
    port: &SystemVirtualDisplayPort,
    _lock: &MutexGuard<'_, ()>,
) -> Result<(), InfraError> {
    let Some(ref v2_path) = port.ledger_path else {
        return Ok(());
    };
    let disk_v2 = load_ledger_v2(v2_path)?;
    let disk_v1 = match port.legacy_v1_path {
        Some(ref p) => load_legacy_v1_state(p)?,
        None => None,
    };
    let migrated_v1 = disk_v1.is_some();
    if disk_v2.is_some() || disk_v1.is_some() {
        let mut rt = port.lock_runtime()?;
        if let Some(v2) = disk_v2 {
            rt.merge_v2_disk(v2);
        }
        if let Some(v1) = disk_v1 {
            rt.merge_v1_disk(v1);
        }
        rt.last_disk_stamp = read_ledger_file_stamp(v2_path);
    }
    if migrated_v1 {
        persist_runtime_ledger(port)?;
        if let Some(ref p) = port.legacy_v1_path {
            let _ = remove_persisted_file(p);
        }
    }
    Ok(())
}

/// 判断显示适配器是否为在线活跃的 MttVDD 计数池虚拟显示器。
pub(crate) fn is_active_mtt_adapter(adapter: &DisplayAdapterInfo) -> bool {
    !adapter.mirroring_driver
        && adapter.active
        && adapter
            .detected_virtual_driver
            .or_else(|| classify_virtual_driver(&adapter.device_string, &adapter.device_id))
            == Some(VirtualDisplayDriverKind::IddSampleOrMttVdd)
}

/// 将既有复合句柄令牌中的 `device=...` 片段原地替换为重排后的真实设备名（绝不凭空伪造 `slot=` 前缀）。
fn rewrite_token_device_name(token: &str, new_device: &str) -> String {
    let mut parts: Vec<String> = token
        .split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| {
            if p.to_ascii_lowercase().starts_with("device=") {
                format!("device={new_device}")
            } else {
                p.to_owned()
            }
        })
        .collect();
    if !parts
        .iter()
        .any(|p| p.to_ascii_lowercase().starts_with("device="))
    {
        parts.push(format!("device={new_device}"));
    }
    parts.join(";")
}

/// 当 MttVDD PnP 重启导致 Windows 重排 `\\.\DISPLAY#` 编号时，将账本中失联的 MttVDD 屏（含已有 `External` 与受管屏）
/// 按确定性槽位顺序原地重绑到剩余未被认领的在线 MttVDD 适配器，防止旧屏与新屏身份互换。
pub(crate) fn realign_mtt_managed_devices(
    ledger: &mut VirtualDisplayLedger,
    live_mtt_adapters: &[DisplayAdapterInfo],
    newly_assigned_device: Option<&str>,
) -> Vec<(u8, String)> {
    let live_names: Vec<String> = live_mtt_adapters
        .iter()
        .filter(|a| is_active_mtt_adapter(a))
        .map(|a| a.device_name.clone())
        .collect();
    if live_names.is_empty() {
        return Vec::new();
    }

    let mut claimed: Vec<String> = Vec::new();
    if let Some(new_dev) = newly_assigned_device
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        claimed.push(new_dev.to_owned());
    }

    let mut drifted_indices: Vec<usize> = Vec::new();
    for (idx, entry) in ledger.managed_displays.iter().enumerate() {
        if entry.protocol != IddDriverProtocol::MttVdd {
            continue;
        }
        let dev = entry.device_name.trim();
        let still_live = !dev.is_empty()
            && !newly_assigned_device.is_some_and(|assigned| same_device_identity(dev, assigned))
            && live_names
                .iter()
                .find(|live| same_device_identity(live, dev))
                .cloned()
                .is_some_and(|matched_live| {
                    if !claimed
                        .iter()
                        .any(|c| same_device_identity(c, &matched_live))
                    {
                        claimed.push(matched_live);
                        true
                    } else {
                        false
                    }
                });
        if !still_live {
            drifted_indices.push(idx);
        }
    }

    if drifted_indices.is_empty() {
        return Vec::new();
    }

    let mut unmatched_live: Vec<String> = live_names
        .into_iter()
        .filter(|live| !claimed.iter().any(|c| same_device_identity(c, live)))
        .collect();
    unmatched_live.sort_by_key(|name| {
        (
            parse_windows_display_ordinal(name).unwrap_or(u32::MAX),
            name.to_ascii_lowercase(),
        )
    });
    if unmatched_live.is_empty() {
        return Vec::new();
    }

    drifted_indices.sort_by_key(|&idx| {
        (
            u8::from(ledger.managed_displays[idx].lifetime == VirtualDisplayLifetime::External),
            ledger.managed_displays[idx].slot,
        )
    });
    let mut rebound = Vec::new();
    let mut live_iter = unmatched_live.into_iter();
    for idx in drifted_indices {
        let Some(new_dev) = live_iter.next() else {
            break;
        };
        let entry = &mut ledger.managed_displays[idx];
        let slot = entry.slot;
        let is_external = entry.lifetime == VirtualDisplayLifetime::External;
        entry.device_name = new_dev.clone();
        entry.token = if is_external {
            format!("external;device={new_dev}")
        } else {
            rewrite_token_device_name(&entry.token, &new_dev)
        };
        entry.seen_live_in_os = true;
        entry.loaded_from_disk = false;
        if !is_external {
            if let Some(pending) = ledger
                .pending_idd_slots
                .iter_mut()
                .find(|s| s.slot == slot && s.protocol == IddDriverProtocol::MttVdd)
            {
                pending.device_name = new_dev.clone();
            }
            rebound.push((slot, new_dev));
        }
    }
    rebound
}

/// 判断系统既有虚拟屏适配器是否属于本机可控且可收编为 `Resident` 的驱动家族（排除 GameViewer/Oray 等他端驱动）。
fn adapter_eligible_for_resident_adoption(adapter: &DisplayAdapterInfo) -> bool {
    let kind = adapter
        .detected_virtual_driver
        .or_else(|| classify_virtual_driver(&adapter.device_string, &adapter.device_id));
    matches!(
        kind,
        Some(
            VirtualDisplayDriverKind::NndeskIdd
                | VirtualDisplayDriverKind::SudoVda
                | VirtualDisplayDriverKind::IddSampleOrMttVdd
                | VirtualDisplayDriverKind::ParsecVdd
                | VirtualDisplayDriverKind::ThirdPartyVirtualDisplay
        )
    )
}

/// 根据适配器元数据推导对应的 IddCx 控制协议。
fn protocol_from_adapter(adapter: &DisplayAdapterInfo) -> IddDriverProtocol {
    let kind = adapter
        .detected_virtual_driver
        .or_else(|| classify_virtual_driver(&adapter.device_string, &adapter.device_id));
    match kind {
        Some(VirtualDisplayDriverKind::IddSampleOrMttVdd) => IddDriverProtocol::MttVdd,
        Some(VirtualDisplayDriverKind::ParsecVdd) => IddDriverProtocol::ParsecVdd,
        _ => IddDriverProtocol::PreAttachedIdd,
    }
}

/// 与实时 `enumerate_adapters()` 同步账本状态：更新在线参数、剔除确认消失条目、按常驻配置收编既有系统虚拟屏。
pub(crate) fn observe_and_sync_locked(
    port: &SystemVirtualDisplayPort,
    _lock: &MutexGuard<'_, ()>,
) -> Result<(), InfraError> {
    let adapters = port.backend().enumerate_adapters()?;
    let has_seen_live = port
        .lock_runtime()
        .map(|rt| rt.ledger.managed_displays.iter().any(|d| d.seen_live_in_os))
        .unwrap_or(false);
    if adapters.is_empty() && !port.uses_os_backend && !has_seen_live {
        return Ok(());
    }
    let snap = port.backend().capture_topology_snapshot().ok();
    let active_virtuals: Vec<DisplayAdapterInfo> = adapters
        .into_iter()
        .filter(|a| {
            !a.mirroring_driver
                && a.active
                && (a.detected_virtual_driver.is_some()
                    || classify_virtual_driver(&a.device_string, &a.device_id).is_some())
        })
        .collect();

    let mut dirty = false;
    let rebound_slots;
    {
        let mut rt = port.lock_runtime()?;
        rebound_slots = realign_mtt_managed_devices(&mut rt.ledger, &active_virtuals, None);
        if !rebound_slots.is_empty() {
            dirty = true;
        }
        let uses_os = port.uses_os_backend;
        let before_len = rt.ledger.managed_displays.len();
        rt.ledger.managed_displays.retain_mut(|entry| {
            let found = (!entry.device_name.trim().is_empty())
                .then(|| {
                    active_virtuals
                        .iter()
                        .find(|a| same_device_identity(&entry.device_name, &a.device_name))
                })
                .flatten();
            if let Some(live) = found {
                if !entry.seen_live_in_os || entry.loaded_from_disk {
                    dirty = true;
                }
                entry.seen_live_in_os = true;
                entry.loaded_from_disk = false;
                entry.device_name = live.device_name.clone();
                if let Some(topo) = snap.as_ref().and_then(|s| {
                    s.entries
                        .iter()
                        .find(|e| same_device_identity(&e.device_name, &live.device_name))
                }) && topo.width >= 640
                    && topo.height >= 480
                {
                    entry.width = topo.width;
                    entry.height = topo.height;
                    if topo.refresh_hz >= 30 {
                        entry.refresh_hz = topo.refresh_hz;
                    }
                }
                true
            } else {
                !(uses_os || entry.seen_live_in_os || entry.loaded_from_disk)
            }
        });
        if rt.ledger.managed_displays.len() != before_len {
            dirty = true;
        }
        if uses_os {
            let ledger = &mut rt.ledger;
            let before_idd_len = ledger.pending_idd_slots.len();
            let managed_displays = &ledger.managed_displays;
            ledger.pending_idd_slots.retain(|entry| {
                let dev = entry.device_name.trim();
                if dev.is_empty() {
                    managed_displays.iter().any(|d| {
                        d.lifetime != VirtualDisplayLifetime::External && d.slot == entry.slot
                    })
                } else {
                    active_virtuals
                        .iter()
                        .any(|a| same_device_identity(&a.device_name, dev))
                }
            });
            if ledger.pending_idd_slots.len() != before_idd_len {
                dirty = true;
            }
        }

        let cfg = rt.ledger.resident_config;
        let mut resident_count = rt
            .ledger
            .managed_displays
            .iter()
            .filter(|d| d.lifetime == VirtualDisplayLifetime::Resident)
            .count();
        for adapter in &active_virtuals {
            let already_tracked = rt
                .ledger
                .managed_displays
                .iter()
                .any(|d| same_device_identity(&d.device_name, &adapter.device_name));
            if already_tracked {
                continue;
            }
            let topo_entry = snap.as_ref().and_then(|s| {
                s.entries
                    .iter()
                    .find(|e| same_device_identity(&e.device_name, &adapter.device_name))
            });
            let matches_resident = cfg.enabled
                && resident_count < usize::from(cfg.count)
                && adapter_eligible_for_resident_adoption(adapter)
                && topo_entry.is_none_or(|t| {
                    (t.width == 0 && t.height == 0)
                        || (t.width == cfg.width && t.height == cfg.height)
                });
            let lifetime = if matches_resident {
                resident_count += 1;
                VirtualDisplayLifetime::Resident
            } else {
                VirtualDisplayLifetime::External
            };
            let (width, height, refresh_hz) = match topo_entry {
                Some(t) if t.width >= 640 && t.height >= 480 => (
                    t.width,
                    t.height,
                    if t.refresh_hz >= 30 { t.refresh_hz } else { 60 },
                ),
                _ if lifetime == VirtualDisplayLifetime::Resident => {
                    (cfg.width, cfg.height, cfg.refresh_hz)
                }
                _ => (1920, 1080, 60),
            };
            let slot = rt.next_free_slot().unwrap_or(0);
            let display_id =
                u16::try_from(rt.ledger.managed_displays.len().saturating_add(1)).unwrap_or(1);
            let token = if lifetime == VirtualDisplayLifetime::External {
                format!("external;device={}", adapter.device_name)
            } else {
                format!("device={}", adapter.device_name)
            };
            rt.ledger.managed_displays.push(ManagedVirtualDisplay {
                uid: format!("obs-{}", uuid::Uuid::new_v4()),
                device_name: adapter.device_name.clone(),
                protocol: protocol_from_adapter(adapter),
                driver_index: u16::from(slot),
                slot,
                lifetime,
                mode: VirtualDisplayMode::Extend,
                width,
                height,
                refresh_hz,
                token,
                display_id,
                headless_primary: false,
                seen_live_in_os: true,
                loaded_from_disk: false,
            });
            dirty = true;
        }
        if rt.ledger.managed_displays.is_empty() && rt.ledger.pending_idd_slots.is_empty() {
            rt.clear_baseline_if_drained();
        }
    }
    for (slot, new_dev) in rebound_slots {
        port.backend().rebind_virtual_slot_device(slot, &new_dev);
    }
    let live_names: Vec<String> = active_virtuals
        .iter()
        .map(|a| a.device_name.clone())
        .collect();
    port.backend().sync_live_virtual_devices(&live_names);
    if dirty {
        persist_runtime_ledger(port)?;
    }
    Ok(())
}

/// 在持有 `reconcile_lock` 期间按生命周期过滤条件执行物理基线恢复与虚拟屏销毁。
pub(crate) fn reclaim_displays_locked(
    port: &SystemVirtualDisplayPort,
    lock: &MutexGuard<'_, ()>,
    include_resident: bool,
) -> Result<(), AppError> {
    if let Err(load_err) = ensure_ledger_loaded_locked(port, lock) {
        relight_from_live_takeover(port).map_err(|restore_err| {
            state_err(format!("{load_err}，物理屏恢复失败，{restore_err}"))
        })?;
        return Err(load_err.into());
    }
    let _ = observe_and_sync_locked(port, lock);

    let (targets, legacy_idds, in_proc_uids, preserved_devices, baseline, ccd_base, should_restore) = {
        let rt = port.lock_runtime()?;
        let targets: Vec<ManagedVirtualDisplay> = rt
            .ledger
            .managed_displays
            .iter()
            .filter(|d| {
                if include_resident {
                    d.lifetime != VirtualDisplayLifetime::External
                } else {
                    matches!(
                        d.lifetime,
                        VirtualDisplayLifetime::PrivacyOverlay
                            | VirtualDisplayLifetime::SessionEphemeral
                    )
                }
            })
            .cloned()
            .collect();
        let target_uids: Vec<&str> = targets.iter().map(|d| d.uid.as_str()).collect();
        let preserved: Vec<String> = rt
            .ledger
            .managed_displays
            .iter()
            .filter(|d| !target_uids.contains(&d.uid.as_str()) && !d.device_name.trim().is_empty())
            .map(|d| d.device_name.clone())
            .collect();
        let kept_slots: Vec<u8> = rt
            .ledger
            .managed_displays
            .iter()
            .filter(|d| {
                !target_uids.contains(&d.uid.as_str())
                    && d.lifetime != VirtualDisplayLifetime::External
            })
            .map(|d| d.slot)
            .collect();
        let pending_idds: Vec<PluggedIddSlot> = rt
            .ledger
            .pending_idd_slots
            .iter()
            .filter(|s| !kept_slots.contains(&s.slot))
            .cloned()
            .collect();
        for entry in &pending_idds {
            for d in &rt.ledger.managed_displays {
                let same_slot = d.slot == entry.slot;
                let same_dev = same_device_identity(&d.device_name, &entry.device_name);
                if same_slot != same_dev {
                    return Err(AppError::InvalidState(format!(
                        "虚拟屏槽位 {} 的设备记录冲突，已停止清理并保留恢复记录",
                        entry.slot
                    )));
                }
            }
        }
        let should_restore = rt.ledger.physical_baseline.is_some()
            && (!targets.is_empty()
                || !pending_idds.is_empty()
                || rt.privacy_takeover_refs > 0
                || rt.privacy_reused_uid.is_some());
        (
            targets,
            pending_idds,
            rt.in_process_uids.clone(),
            preserved,
            rt.ledger.physical_baseline.clone(),
            rt.ledger.physical_ccd_baseline.clone(),
            should_restore,
        )
    };

    let mut failures = Vec::new();
    if should_restore
        && let Some(ref snap) = baseline
        && let Err(err) = port.backend().restore_topology_preserving_virtuals(
            snap,
            ccd_base.as_ref(),
            &preserved_devices,
        )
    {
        failures.push(format!("topology_restore: {err}"));
    }

    let mut destroyed_uids = Vec::new();
    let mut in_proc_destroyed_slots = Vec::new();
    for entry in &targets {
        let handle = entry.to_handle();
        match port.backend().destroy_virtual_display(&handle) {
            Ok(()) => {
                if in_proc_uids.contains(&entry.uid) {
                    in_proc_destroyed_slots.push(entry.slot);
                }
                destroyed_uids.push(entry.uid.clone());
            }
            Err(err) => failures.push(format!("display_id={}: {err}", entry.display_id)),
        }
    }

    let extra_idds: Vec<&PluggedIddSlot> = legacy_idds
        .iter()
        .filter(|idd| !targets.iter().any(|t| t.slot == idd.slot))
        .collect();
    let mut extra_idd_ok = 0usize;
    for entry in &extra_idds {
        let handle = idd_slot_handle(entry);
        match port.backend().destroy_virtual_display(&handle) {
            Ok(()) => extra_idd_ok += 1,
            Err(err) => failures.push(format!("slot={}: {err}", entry.slot)),
        }
    }

    let all_targets_destroyed =
        destroyed_uids.len() == targets.len() && extra_idd_ok == extra_idds.len();
    let rem_cold_idd: Vec<PluggedIddSlot> = legacy_idds
        .iter()
        .filter(|s| !in_proc_destroyed_slots.contains(&s.slot))
        .cloned()
        .collect();
    let batch_completed = all_targets_destroyed
        && (rem_cold_idd.is_empty()
            || port
                .backend()
                .unplug_persisted_idd_slots(&rem_cold_idd)
                .map_err(|e| failures.push(format!("unplug_idd_slots: {e}")))
                .is_ok());

    {
        let mut rt = port.lock_runtime()?;
        rt.ledger
            .managed_displays
            .retain(|d| !destroyed_uids.contains(&d.uid));
        rt.in_process_uids.retain(|u| !destroyed_uids.contains(u));
        if batch_completed {
            let reclaimed_slots: Vec<u8> = legacy_idds.iter().map(|s| s.slot).collect();
            rt.ledger
                .pending_idd_slots
                .retain(|s| !reclaimed_slots.contains(&s.slot));
        } else if !in_proc_destroyed_slots.is_empty() {
            rt.ledger
                .pending_idd_slots
                .retain(|s| !in_proc_destroyed_slots.contains(&s.slot));
        }
        if !rt
            .ledger
            .managed_displays
            .iter()
            .any(|d| d.lifetime == VirtualDisplayLifetime::PrivacyOverlay)
        {
            rt.privacy_takeover_refs = 0;
            rt.privacy_reused_uid = None;
        }
        if rt.find_headless_primary().is_none() {
            rt.headless_session_refs = 0;
        }
        rt.clear_baseline_if_drained();
    }

    if let Err(err) = persist_runtime_ledger(port) {
        failures.push(format!("sync_persisted_ledger: {err}"));
    }

    failures.is_empty().then_some(()).ok_or_else(|| {
        AppError::from(state_err(format!(
            "部分虚拟显示器未完全还原：{}",
            failures.join("；")
        )))
    })
}

/// 挂载指定槽位虚拟显示器的目标参数包。
pub(crate) struct AttachSlotTarget {
    pub(crate) slot: u8,
    pub(crate) spec: VirtualDisplaySpec,
    pub(crate) mode: VirtualDisplayMountMode,
    pub(crate) lifetime: VirtualDisplayLifetime,
    pub(crate) headless_primary: bool,
}

/// 在持有 `reconcile_lock` 期间于指定槽位挂载新虚拟屏并持久化到 Ledger v2。
pub(crate) fn attach_slot_locked(
    port: &SystemVirtualDisplayPort,
    lock: &MutexGuard<'_, ()>,
    target: AttachSlotTarget,
) -> Result<VirtualDisplayHandle, AppError> {
    let AttachSlotTarget {
        slot,
        spec,
        mode,
        lifetime,
        headless_primary,
    } = target;
    if lifetime == VirtualDisplayLifetime::External {
        return Err(AppError::InvalidState(
            "不能主动创建 External 生命周期的虚拟显示器".to_owned(),
        ));
    }
    ensure_ledger_loaded_locked(port, lock)?;
    let live_snapshot = port.backend().capture_topology_snapshot()?;
    let (virt_count, claimed, need_base) = {
        let rt = port.lock_runtime()?;
        if rt.is_slot_occupied(slot) {
            return Err(AppError::Conflict(format!(
                "虚拟屏槽位 {slot} 已被占用，请选择其他槽位"
            )));
        }
        let c: Vec<String> = rt
            .ledger
            .managed_displays
            .iter()
            .filter(|d| !d.device_name.trim().is_empty())
            .map(|d| d.device_name.clone())
            .collect();
        (
            rt.managed_non_external_count(),
            c,
            rt.ledger.physical_baseline.is_none(),
        )
    };
    let live_ccd = need_base
        .then(|| port.backend().capture_ccd_topology_snapshot())
        .transpose()?
        .flatten();
    let qmode = if lifetime == VirtualDisplayLifetime::PrivacyOverlay {
        VirtualDisplayMountMode::SuperScreenExclusive
    } else {
        mode
    };
    crate::platform::win_idd_driver::validate_virtual_slot_quota(
        slot,
        virt_count,
        live_snapshot.active_physical_count(),
        qmode,
    )
    .map_err(crate::platform::win_idd_driver::VirtualDisplayDiagnostic::into_infra_error)?;

    let (mut handle, maybe_idd) = port
        .backend()
        .create_virtual_display_in_slot(slot, spec, mode, &claimed)?;
    handle.slot = slot;
    handle.mode = if qmode == VirtualDisplayMountMode::SuperScreenExclusive {
        VirtualDisplayMode::SuperScreenExclusive
    } else {
        VirtualDisplayMode::Extend
    };
    let dev_name = device_name_from_token(&handle.token)
        .unwrap_or_default()
        .to_owned();
    let is_mtt_protocol = maybe_idd
        .as_ref()
        .is_some_and(|p| p.protocol == IddDriverProtocol::MttVdd)
        || port.lock_runtime().is_ok_and(|rt| {
            rt.ledger.managed_displays.iter().any(|d| {
                d.lifetime != VirtualDisplayLifetime::External
                    && d.protocol == IddDriverProtocol::MttVdd
            })
        });
    let post_adapters = if is_mtt_protocol {
        port.backend().enumerate_adapters().unwrap_or_default()
    } else {
        Vec::new()
    };
    let active_mtt: Vec<DisplayAdapterInfo> = post_adapters
        .iter()
        .filter(|a| is_active_mtt_adapter(a))
        .cloned()
        .collect();
    let uid = format!("vd-{}", uuid::Uuid::new_v4());
    let mut rebound_slots = Vec::new();
    {
        let mut rt = port.lock_runtime()?;
        if need_base && rt.ledger.physical_baseline.is_none() {
            rt.ledger.physical_baseline = Some(live_snapshot);
            rt.ledger.physical_ccd_baseline = live_ccd;
        }
        if !active_mtt.is_empty() {
            rebound_slots = realign_mtt_managed_devices(
                &mut rt.ledger,
                &active_mtt,
                (!dev_name.trim().is_empty()).then_some(dev_name.as_str()),
            );
        }
        if !dev_name.is_empty() {
            rt.ledger.managed_displays.retain(|d| {
                !(d.lifetime == VirtualDisplayLifetime::External
                    && same_device_identity(&d.device_name, &dev_name))
            });
        }
        if let Some(plugged) = maybe_idd.clone() {
            rt.ledger.pending_idd_slots.retain(|s| {
                s.slot != slot
                    && (plugged.device_name.trim().is_empty()
                        || !same_device_identity(&s.device_name, &plugged.device_name))
            });
            rt.ledger.pending_idd_slots.push(plugged);
        }
        rt.ledger.managed_displays.push(ManagedVirtualDisplay {
            uid: uid.clone(),
            device_name: dev_name,
            protocol: maybe_idd
                .as_ref()
                .map(|s| s.protocol)
                .unwrap_or(IddDriverProtocol::PreAttachedIdd),
            driver_index: maybe_idd
                .as_ref()
                .map(|s| s.driver_index)
                .unwrap_or(u16::from(slot)),
            slot,
            lifetime,
            mode: handle.mode,
            width: spec.width,
            height: spec.height,
            refresh_hz: spec.refresh_hz,
            token: handle.token.clone(),
            display_id: handle.display_id,
            headless_primary,
            seen_live_in_os: false,
            loaded_from_disk: false,
        });
        rt.in_process_uids.push(uid);
    }
    for (rslot, rdev) in rebound_slots {
        port.backend().rebind_virtual_slot_device(rslot, &rdev);
    }
    if !post_adapters.is_empty() {
        let live_names: Vec<String> = post_adapters
            .into_iter()
            .filter(|a| {
                !a.mirroring_driver
                    && a.active
                    && (a.detected_virtual_driver.is_some()
                        || classify_virtual_driver(&a.device_string, &a.device_id).is_some())
            })
            .map(|a| a.device_name)
            .collect();
        port.backend().sync_live_virtual_devices(&live_names);
    }
    persist_runtime_ledger(port)?;
    Ok(handle)
}
