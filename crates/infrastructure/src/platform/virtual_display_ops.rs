//! 宿主机虚拟显示器协调器的运行时操作实现：按目标移除、无头兜底、常驻增量协调、晋升与列表标注。
//!
//! @author kongweiguang

use std::sync::MutexGuard;

use nndesk_application::{
    AppError, DisplayDescriptor,
    ports::media::{VirtualDisplayHandle, VirtualDisplaySpec, VirtualDisplayTarget},
};
use nndesk_domain::{VirtualDisplayLifetime, VirtualDisplayMode, classify_virtual_driver};

use crate::platform::{
    virtual_display::{DisplayAdapterInfo, DisplayTopologySnapshot},
    virtual_display_manager::{SystemVirtualDisplayPort, reconcile},
    virtual_display_state::*,
    win_idd_driver::{IddDriverProtocol, MAX_EXTENDED_VIRTUAL_DISPLAYS, VirtualDisplayMountMode},
};

/// 按目标定位条件精确移除单块虚拟显示器；`allow_resident == false` 时拒绝移除常驻屏；
/// 外部自建屏只要非系统唯一活跃屏亦允许手动移除。
pub(crate) fn remove_display_locked(
    port: &SystemVirtualDisplayPort,
    lock: &MutexGuard<'_, ()>,
    target: &VirtualDisplayTarget,
    allow_resident: bool,
) -> Result<(), AppError> {
    reconcile::ensure_ledger_loaded_locked(port, lock)?;
    if target.token.is_none() {
        let _ = reconcile::observe_and_sync_locked(port, lock);
    }

    let matched = resolve_target_entry(port, target)?;
    let Some(entry) = matched else {
        return handle_unmanaged_removal(port, target);
    };

    validate_managed_removal(port, &entry, allow_resident)?;
    let plan = compute_restore_plan(port, &entry)?;
    if let Some(ref base) = plan.baseline {
        port.backend().restore_topology_preserving_virtuals(
            base,
            plan.ccd_baseline.as_ref(),
            &plan.preserved_devices,
        )?;
    }

    let handle = entry.to_handle();
    port.backend().destroy_virtual_display(&handle)?;
    let post_adapters = if entry.protocol == IddDriverProtocol::MttVdd {
        port.backend().enumerate_adapters().unwrap_or_default()
    } else {
        Vec::new()
    };
    let active_mtt: Vec<DisplayAdapterInfo> = post_adapters
        .iter()
        .filter(|a| reconcile::is_active_mtt_adapter(a))
        .cloned()
        .collect();
    let mut rebound_slots = Vec::new();
    {
        let mut rt = port.lock_runtime()?;
        rt.ledger.managed_displays.retain(|d| d.uid != entry.uid);
        rt.in_process_uids.retain(|u| u != &entry.uid);
        rt.ledger.pending_idd_slots.retain(|s| {
            s.slot != entry.slot
                && (entry.device_name.trim().is_empty()
                    || !same_device_identity(&s.device_name, &entry.device_name))
        });
        if !active_mtt.is_empty() {
            rebound_slots =
                reconcile::realign_mtt_managed_devices(&mut rt.ledger, &active_mtt, None);
        }
        if entry.headless_primary {
            rt.headless_session_refs = 0;
        }
        rt.clear_baseline_if_drained();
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
    reconcile::persist_runtime_ledger(port)?;
    Ok(())
}

/// 在已持有 `reconcile_lock` 时按句柄、设备名或显示编号解析受管虚拟屏条目。
fn resolve_target_entry(
    port: &SystemVirtualDisplayPort,
    target: &VirtualDisplayTarget,
) -> Result<Option<ManagedVirtualDisplay>, AppError> {
    let rt = port.lock_runtime()?;
    if let Some(raw_tok) = target.token.as_deref() {
        let tok = raw_tok.trim();
        if tok.is_empty() {
            return Err(AppError::InvalidState(
                "虚拟屏令牌缺少设备身份，请刷新显示器列表后重试".to_owned(),
            ));
        }
        return Ok(rt
            .ledger
            .managed_displays
            .iter()
            .find(|d| d.token == tok)
            .cloned());
    }
    if let Some(dev) = target
        .device_name
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        let mut matches = rt
            .ledger
            .managed_displays
            .iter()
            .filter(|d| same_device_identity(&d.device_name, dev));
        let first = matches.next().cloned();
        if matches.next().is_some() {
            return Err(AppError::InvalidState(format!(
                "多个槽位对应设备 {dev}，请刷新显示器列表后重试"
            )));
        }
        return Ok(first);
    }
    if let Some(id) = target.display_id {
        let mut matches = rt
            .ledger
            .managed_displays
            .iter()
            .filter(|d| d.display_id == id);
        let first = matches.next().cloned();
        if matches.next().is_some() {
            return Err(AppError::InvalidState(format!(
                "多个虚拟显示器匹配编号 #{id}，请按设备名移除"
            )));
        }
        return Ok(first);
    }
    Err(AppError::InvalidState(
        "移除虚拟显示器缺少有效定位参数".to_owned(),
    ))
}

/// 处理未在受管账本中命中的移除请求：对非唯一活跃的外部 Windows 设备允许按设备名清理，其余拒绝。
fn handle_unmanaged_removal(
    port: &SystemVirtualDisplayPort,
    target: &VirtualDisplayTarget,
) -> Result<(), AppError> {
    if let Some(tok) = target.token.as_deref().filter(|t| !t.trim().is_empty()) {
        let dev = device_name_from_token(tok).ok_or_else(|| {
            AppError::InvalidState("虚拟屏令牌缺少设备身份，请刷新显示器列表后重试".to_owned())
        })?;
        require_online_virtual_device(port, dev)?;
        return Err(AppError::InvalidState(format!(
            "设备 {dev} 仍在线，但句柄已失效，请刷新显示器列表后重试"
        )));
    }
    if let Some(dev) = target
        .device_name
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        require_online_virtual_device(port, dev)?;
        if crate::platform::mac_virtual_display::parse_cg_display_id(dev).is_some() {
            return Err(AppError::InvalidState(
                "未找到此 macOS 虚拟屏的托管句柄，请刷新显示器列表后重试".to_owned(),
            ));
        }
        if count_live_active_displays(port) <= 1 {
            return Err(AppError::InvalidState(
                "无法移除唯一的活跃显示器，否则系统将失去显示输出".to_owned(),
            ));
        }
        let fallback =
            VirtualDisplayHandle::new(target.display_id.unwrap_or(1), format!("device={dev}"));
        port.backend().destroy_virtual_display(&fallback)?;
        return Ok(());
    }
    Err(AppError::NotFound(format!(
        "未找到匹配的虚拟显示器：{target:?}"
    )))
}

/// 校验当前受管或外部自建虚拟屏是否满足权限与安全保护约束（常驻保护、防窥占用、无头引用与唯活跃屏守卫）。
fn validate_managed_removal(
    port: &SystemVirtualDisplayPort,
    entry: &ManagedVirtualDisplay,
    allow_resident: bool,
) -> Result<(), AppError> {
    {
        let rt = port.lock_runtime()?;
        if entry.lifetime == VirtualDisplayLifetime::Resident && !allow_resident {
            return Err(AppError::PermissionDenied(
                "常驻虚拟显示器受保护，需要显式 allow_resident 才允许移除".to_owned(),
            ));
        }
        if rt.privacy_reused_uid.as_deref() == Some(entry.uid.as_str())
            || (entry.lifetime == VirtualDisplayLifetime::PrivacyOverlay
                && rt.privacy_takeover_refs > 0)
        {
            return Err(AppError::InvalidState(
                "防窥模式正在使用此屏，请先退出防窥模式".to_owned(),
            ));
        }
        if entry.headless_primary && rt.headless_session_refs > 0 {
            return Err(AppError::InvalidState(
                "无头会话正在使用此屏，最后一个会话断开后将自动回收".to_owned(),
            ));
        }
    }
    if entry.lifetime == VirtualDisplayLifetime::External {
        if crate::platform::mac_virtual_display::parse_cg_display_id(&entry.device_name).is_some() {
            return Err(AppError::InvalidState(
                "未找到此 macOS 虚拟屏的托管句柄，请刷新显示器列表后重试".to_owned(),
            ));
        }
        if count_live_active_displays(port) <= 1 {
            return Err(AppError::InvalidState(
                "无法移除唯一的活跃显示器，否则系统将失去显示输出".to_owned(),
            ));
        }
    }
    Ok(())
}

/// 移除虚拟屏前需恢复的物理拓扑基线与需要保留的其余虚拟设备名集合。
struct TopologyRestorePlan {
    baseline: Option<DisplayTopologySnapshot>,
    ccd_baseline: Option<crate::platform::virtual_display_ccd_restore::CcdActiveTopologySnapshot>,
    preserved_devices: Vec<String>,
}

/// 计算移除某块虚拟屏前是否需要按基线点亮物理显示器并保留其余活跃虚拟屏。
fn compute_restore_plan(
    port: &SystemVirtualDisplayPort,
    entry: &ManagedVirtualDisplay,
) -> Result<TopologyRestorePlan, AppError> {
    let rt = port.lock_runtime()?;
    let remaining_non_ext = rt
        .ledger
        .managed_displays
        .iter()
        .filter(|d| d.uid != entry.uid && d.lifetime != VirtualDisplayLifetime::External)
        .count();
    let remaining_exclusive = rt.ledger.managed_displays.iter().any(|d| {
        d.uid != entry.uid
            && (d.lifetime == VirtualDisplayLifetime::PrivacyOverlay
                || d.mode == VirtualDisplayMode::SuperScreenExclusive)
    });
    let need_restore = rt.ledger.physical_baseline.is_some()
        && (remaining_non_ext == 0
            || ((entry.lifetime == VirtualDisplayLifetime::PrivacyOverlay
                || entry.mode == VirtualDisplayMode::SuperScreenExclusive)
                && !remaining_exclusive));
    let preserved_devices: Vec<String> = rt
        .ledger
        .managed_displays
        .iter()
        .filter(|d| d.uid != entry.uid && !d.device_name.trim().is_empty())
        .map(|d| d.device_name.clone())
        .collect();
    Ok(TopologyRestorePlan {
        baseline: need_restore
            .then(|| rt.ledger.physical_baseline.clone())
            .flatten(),
        ccd_baseline: need_restore
            .then(|| rt.ledger.physical_ccd_baseline.clone())
            .flatten(),
        preserved_devices,
    })
}

/// 核验未受管设备名在实时系统中的在线状态（仅唯一在线虚拟设备允许后续销毁，防止误拆或静默假成功）。
pub(crate) fn require_online_virtual_device(
    port: &SystemVirtualDisplayPort,
    device: &str,
) -> Result<(), AppError> {
    let adapters = port
        .backend()
        .enumerate_adapters()
        .map_err(|err| AppError::InvalidState(format!("无法核验虚拟屏 {device}：{err}")))?;
    let mut matches = adapters
        .iter()
        .filter(|item| same_device_identity(&item.device_name, device));
    let offline = match (matches.next(), matches.next()) {
        (Some(adapter), None) if adapter.detected_virtual_driver.is_some() => {
            if adapter.active {
                return Ok(());
            }
            true
        }
        (Some(_), _) => false,
        (None, _) => {
            device
                .to_ascii_uppercase()
                .strip_prefix(r"\\.\DISPLAY")
                .is_some_and(reconcile::valid_device_number)
                || crate::platform::mac_virtual_display::parse_cg_display_id(device).is_some()
        }
    };
    if offline {
        return Err(AppError::NotFound(format!(
            "虚拟显示设备 {device} 已确认离线"
        )));
    }
    Err(AppError::InvalidState(format!(
        "无法确认虚拟屏 {device} 的设备身份，请刷新显示器列表后重试"
    )))
}

/// 统计实时系统活跃显示器总数（用于防止移除唯一活跃 `External` 屏引发黑屏）。
pub(crate) fn count_live_active_displays(port: &SystemVirtualDisplayPort) -> usize {
    if let Ok(adapters) = port.backend().enumerate_adapters()
        && !adapters.is_empty()
    {
        return adapters.iter().filter(|a| a.active).count();
    }
    port.backend()
        .capture_topology_snapshot()
        .map(|s| s.entries.iter().filter(|e| e.active && e.width > 0).count())
        .unwrap_or(0)
}

/// 无物理屏或仅存在低分哑显示器时兜底确保一块高清虚拟显示器；
/// 若宿主机已有 `MttVDD` 既有在线屏，则原地收编为受管 `SessionEphemeral` 屏避免误标 `External` 或重复建屏。
pub(crate) fn ensure_headless_display_locked(
    port: &SystemVirtualDisplayPort,
    lock: &MutexGuard<'_, ()>,
    width: u32,
    height: u32,
    refresh_hz: u16,
) -> Result<Option<VirtualDisplayHandle>, AppError> {
    reconcile::ensure_ledger_loaded_locked(port, lock)?;
    let _ = reconcile::observe_and_sync_locked(port, lock);
    let snap = port.backend().capture_topology_snapshot()?;
    {
        let rt = port.lock_runtime()?;
        if rt.ledger.managed_displays.iter().any(|d| {
            !matches!(
                d.lifetime,
                VirtualDisplayLifetime::PrivacyOverlay | VirtualDisplayLifetime::External
            )
        }) {
            return Ok(None);
        }
    }
    if !snapshot_needs_headless_fallback(port, &snap) {
        return Ok(None);
    }
    let adopted_handle = {
        let mut rt = port.lock_runtime()?;
        if let Some(entry) = rt.ledger.managed_displays.iter_mut().find(|d| {
            d.lifetime == VirtualDisplayLifetime::External
                && d.protocol == IddDriverProtocol::MttVdd
                && !d.device_name.trim().is_empty()
        }) {
            entry.lifetime = VirtualDisplayLifetime::SessionEphemeral;
            entry.headless_primary = true;
            entry.token = format!("device={}", entry.device_name);
            let uid = entry.uid.clone();
            let handle = entry.to_handle();
            if !rt.in_process_uids.iter().any(|existing| existing == &uid) {
                rt.in_process_uids.push(uid);
            }
            Some(handle)
        } else if rt
            .ledger
            .managed_displays
            .iter()
            .any(|d| d.lifetime == VirtualDisplayLifetime::External)
        {
            return Ok(None);
        } else {
            None
        }
    };
    if let Some(handle) = adopted_handle {
        reconcile::persist_runtime_ledger(port)?;
        return Ok(Some(handle));
    }
    let slot = port.lock_runtime()?.next_free_slot()?;
    let spec = VirtualDisplaySpec::super_screen(
        width.max(640),
        height.max(480),
        refresh_hz.clamp(30, 240),
    );
    reconcile::attach_slot_locked(
        port,
        lock,
        reconcile::AttachSlotTarget {
            slot,
            spec,
            mode: VirtualDisplayMountMode::HeadlessPrimary,
            lifetime: VirtualDisplayLifetime::SessionEphemeral,
            headless_primary: true,
        },
    )
    .map(Some)
}

/// 判断给定 `DisplayTopologySnapshot` 中物理屏是否全部为仅支持 `<=1024x1024` 的哑显示器。
fn snapshot_needs_headless_fallback(
    port: &SystemVirtualDisplayPort,
    snap: &DisplayTopologySnapshot,
) -> bool {
    let physicals: Vec<_> = snap
        .entries
        .iter()
        .filter(|e| e.active && e.width > 0 && !is_virtual_topology_entry(e))
        .collect();
    if physicals.is_empty() {
        return true;
    }
    physicals.iter().all(|p| {
        let modes = port.backend().supported_resolutions(&p.device_name);
        nndesk_domain::is_dummy_low_res_only_display(p.width, p.height, &modes)
    })
}

/// 根据当前常驻配置增量协调宿主机上的常驻虚拟显示器集合。
pub(crate) fn reconcile_resident_displays_locked(
    port: &SystemVirtualDisplayPort,
    lock: &MutexGuard<'_, ()>,
) -> Result<(), AppError> {
    reconcile::ensure_ledger_loaded_locked(port, lock)?;
    let _ = reconcile::observe_and_sync_locked(port, lock);

    let (cfg, mut residents) = {
        let rt = port.lock_runtime()?;
        let res: Vec<ManagedVirtualDisplay> = rt
            .ledger
            .managed_displays
            .iter()
            .filter(|d| d.lifetime == VirtualDisplayLifetime::Resident)
            .cloned()
            .collect();
        (rt.ledger.resident_config, res)
    };

    let target_count = if cfg.enabled {
        usize::from(cfg.count).min(MAX_EXTENDED_VIRTUAL_DISPLAYS)
    } else {
        0
    };

    while residents.len() > target_count {
        if count_live_active_displays(port) <= 1 {
            break;
        }
        if let Some(excess) = residents.pop() {
            remove_display_locked(
                port,
                lock,
                &VirtualDisplayTarget::from_handle(&excess.to_handle()),
                true,
            )?;
        }
    }

    while residents.len() < target_count {
        let slot = port.lock_runtime()?.next_free_slot()?;
        let spec = VirtualDisplaySpec::extend(slot, cfg.width, cfg.height, cfg.refresh_hz);
        let handle = reconcile::attach_slot_locked(
            port,
            lock,
            reconcile::AttachSlotTarget {
                slot,
                spec,
                mode: VirtualDisplayMountMode::Extended,
                lifetime: VirtualDisplayLifetime::Resident,
                headless_primary: false,
            },
        )?;
        let created = port
            .lock_runtime()?
            .ledger
            .managed_displays
            .iter()
            .find(|d| d.token == handle.token)
            .cloned();
        if let Some(c) = created {
            residents.push(c);
        } else {
            break;
        }
    }
    reconcile::persist_runtime_ledger(port)?;
    Ok(())
}

/// 将当前全部会话期临时虚拟屏晋升为常驻虚拟屏，并回收任何防窥独占屏，返回晋升数量。
pub(crate) fn promote_ephemeral_to_resident_locked(
    port: &SystemVirtualDisplayPort,
    lock: &MutexGuard<'_, ()>,
) -> Result<usize, AppError> {
    reconcile::ensure_ledger_loaded_locked(port, lock)?;
    let (promoted, has_privacy, privacy_targets, preserved, baseline, ccd_base) = {
        let mut rt = port.lock_runtime()?;
        let mut count = 0usize;
        for d in &mut rt.ledger.managed_displays {
            if d.lifetime == VirtualDisplayLifetime::SessionEphemeral {
                d.lifetime = VirtualDisplayLifetime::Resident;
                d.headless_primary = false;
                count += 1;
            }
        }
        let privs: Vec<ManagedVirtualDisplay> = rt
            .ledger
            .managed_displays
            .iter()
            .filter(|d| d.lifetime == VirtualDisplayLifetime::PrivacyOverlay)
            .cloned()
            .collect();
        let kept: Vec<String> = rt
            .ledger
            .managed_displays
            .iter()
            .filter(|d| d.lifetime != VirtualDisplayLifetime::PrivacyOverlay)
            .filter(|d| !d.device_name.trim().is_empty())
            .map(|d| d.device_name.clone())
            .collect();
        let has_priv = !privs.is_empty() || rt.privacy_reused_uid.is_some();
        (
            count,
            has_priv,
            privs,
            kept,
            rt.ledger.physical_baseline.clone(),
            rt.ledger.physical_ccd_baseline.clone(),
        )
    };
    if has_privacy && let Some(ref snap) = baseline {
        port.backend()
            .restore_topology_preserving_virtuals(snap, ccd_base.as_ref(), &preserved)?;
    }
    for p in &privacy_targets {
        port.backend().destroy_virtual_display(&p.to_handle())?;
    }
    {
        let mut rt = port.lock_runtime()?;
        let p_uids: Vec<&str> = privacy_targets.iter().map(|p| p.uid.as_str()).collect();
        rt.ledger
            .managed_displays
            .retain(|d| !p_uids.contains(&d.uid.as_str()));
        rt.privacy_takeover_refs = 0;
        rt.privacy_reused_uid = None;
        rt.headless_session_refs = 0;
    }
    reconcile::persist_runtime_ledger(port)?;
    Ok(promoted)
}

/// 为系统枚举到的显示器列表补充生命周期归属与可移除标志（支持轻量跨进程账本时间戳同步）。
pub(crate) fn annotate_displays_snapshot(
    port: &SystemVirtualDisplayPort,
    displays: &mut [DisplayDescriptor],
) {
    if let Some(ref path) = port.ledger_path {
        let current_stamp = read_ledger_file_stamp(path);
        let stamp_changed = port
            .lock_runtime()
            .map(|rt| rt.last_disk_stamp != current_stamp)
            .unwrap_or(false);
        if stamp_changed {
            match current_stamp {
                Some(_) => {
                    if let Ok(Some(disk)) = load_ledger_v2(path)
                        && let Ok(mut rt) = port.lock_runtime()
                    {
                        rt.sync_from_cross_process_disk(disk);
                        rt.last_disk_stamp = current_stamp;
                    }
                }
                None => {
                    if let Ok(mut rt) = port.lock_runtime()
                        && rt.last_disk_stamp.is_some()
                    {
                        rt.ledger
                            .managed_displays
                            .retain(|d| d.lifetime == VirtualDisplayLifetime::External);
                        rt.ledger.pending_idd_slots.clear();
                        rt.clear_baseline_if_drained();
                        rt.last_disk_stamp = None;
                    }
                }
            }
        }
    }

    let total_displays = displays.len();
    let Ok(rt) = port.lock_runtime() else {
        return;
    };
    for d in displays.iter_mut() {
        if !d.is_virtual {
            d.virtual_lifetime = None;
            d.removable = false;
            continue;
        }
        let matched = rt.ledger.managed_displays.iter().find(|m| {
            (!m.device_name.trim().is_empty() && same_device_identity(&m.device_name, &d.name))
                || (d.name.trim().is_empty() && m.display_id == d.id)
        });
        match matched {
            Some(m) => {
                d.virtual_lifetime = Some(m.lifetime);
                d.removable = match m.lifetime {
                    VirtualDisplayLifetime::External
                    | VirtualDisplayLifetime::Resident
                    | VirtualDisplayLifetime::SessionEphemeral => total_displays > 1,
                    VirtualDisplayLifetime::PrivacyOverlay => true,
                };
            }
            None => {
                d.virtual_lifetime = Some(VirtualDisplayLifetime::External);
                d.removable = total_displays > 1;
            }
        }
    }
}
