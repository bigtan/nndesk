//! Windows DXGI/GDI 内存态分辨率切换（`dwFlags = 0`）、双遍枚举 `display_id` 对齐、拒止物理屏“假成功”与分辨率-DPI 记忆联动实现。
//!
//! @author kongweiguang

#[cfg(windows)]
pub(crate) use win_impl::{
    get_scale as get_scale_entry, list_modes as list_modes_entry, restore_all as restore_all_entry,
    set_mode as set_mode_entry, set_scale as set_scale_entry,
};

#[cfg(windows)]
mod win_impl {
    use std::{
        collections::{HashMap, HashSet},
        mem::size_of,
        sync::{Mutex, MutexGuard, OnceLock},
    };

    use nndesk_application::ports::system::DisplayModeDescriptor;
    use nndesk_domain::{
        DISPLAY_MONITOR_ACTIVE_FLAG, DxgiRawOutputMeta, classify_virtual_driver,
        select_two_pass_dxgi_device_names,
    };
    use windows::{
        Win32::Graphics::{
            Dxgi::{
                CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND,
                IDXGIAdapter1, IDXGIFactory1, IDXGIOutput,
            },
            Gdi::{
                CDS_TYPE, ChangeDisplaySettingsExW, DEVMODE_FIELD_FLAGS, DEVMODEW,
                DISP_CHANGE_SUCCESSFUL, DISPLAY_DEVICEW, DM_BITSPERPEL, DM_DISPLAYFREQUENCY,
                DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
                EnumDisplayDevicesW, EnumDisplaySettingsExW,
            },
        },
        core::PCWSTR,
    };

    use crate::{
        error::InfraError,
        platform::{
            virtual_display::{DisplayAdapterInfo, format_disp_change_error},
            virtual_display_win::{
                enumerate_host_display_adapters, enumerate_supported_modes, to_wide_null,
                utf16_null_terminated,
            },
            win_display_ccd_scale::{
                SavedDpiScale, apply_ccd_scale_percent_for_device,
                get_ccd_scale_percent_for_device, persist_dpi_memory_snapshot, with_dpi_memory,
            },
            win_display_mode::{
                DisplayRestoreTracker, PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE,
                filter_and_sort_display_modes, select_closest_physical_mode,
            },
        },
    };

    #[derive(Clone, Copy)]
    struct SavedResolution {
        width: u32,
        height: u32,
        refresh_hz: u32,
        bits_per_pel: u32,
    }

    static RESTORE_REGISTRY: OnceLock<
        Mutex<DisplayRestoreTracker<SavedResolution, SavedDpiScale>>,
    > = OnceLock::new();

    /// 获取全局显示器原始分辨率与 DPI 恢复注册表互斥锁守卫。
    fn lock_restore_registry(
        action: &'static str,
    ) -> Result<
        MutexGuard<'static, DisplayRestoreTracker<SavedResolution, SavedDpiScale>>,
        InfraError,
    > {
        RESTORE_REGISTRY
            .get_or_init(|| Mutex::new(DisplayRestoreTracker::new()))
            .lock()
            .map_err(|_| InfraError::SystemControl {
                action,
                reason: "显示器恢复表锁已中毒".to_owned(),
            })
    }

    /// 综合对照 DXGI 适配器描述、GDI 适配器表与 `0..16` 活跃子监视器条目，精确判断输出是否属于虚拟显示器。
    ///
    /// 设计约束：与 `nndesk-media::capture::win_dxgi_enum` 口径 100% 一致，
    /// 仅采纳带有 `DISPLAY_DEVICE_ACTIVE (0x0000_0001)` 的真实活跃子监视器，防止非活跃残留条目污染拓扑判定。
    fn inspect_dxgi_output_is_virtual(
        device_key: &str,
        device_name_wide: &[u16],
        adapter_desc: &str,
        gdi_adapters: &HashMap<String, DisplayAdapterInfo>,
    ) -> bool {
        if classify_virtual_driver(adapter_desc, "").is_some() {
            return true;
        }
        if let Some(meta) = gdi_adapters.get(device_key)
            && (meta.detected_virtual_driver.is_some()
                || classify_virtual_driver(&meta.device_string, &meta.device_id).is_some())
        {
            return true;
        }

        for mon_idx in 0..16u32 {
            let mut monitor_dev = DISPLAY_DEVICEW {
                cb: size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            // SAFETY: `device_name_wide` 来自 `DXGI_OUTPUT_DESC::DeviceName`（以 NUL 结尾的固定宽字符数组）。
            let ok = unsafe {
                EnumDisplayDevicesW(
                    PCWSTR(device_name_wide.as_ptr()),
                    mon_idx,
                    &mut monitor_dev,
                    0,
                )
                .as_bool()
            };
            if !ok {
                break;
            }
            if (monitor_dev.StateFlags.0 & DISPLAY_MONITOR_ACTIVE_FLAG) != 0 {
                let mon_str = utf16_null_terminated(&monitor_dev.DeviceString);
                let mon_id = utf16_null_terminated(&monitor_dev.DeviceID);
                return classify_virtual_driver(&mon_str, &mon_id).is_some();
            }
        }
        false
    }

    /// 按与 `win_dxgi_enum` 完全一致的双遍枚举规则返回活跃显示输出 `(DeviceName, is_virtual)` 列表。
    ///
    /// 根因对齐说明：
    /// - Pass 0 枚举非软件硬件适配器活跃输出，Pass 1 枚举携带 `DXGI_ADAPTER_FLAG_SOFTWARE` 的虚拟屏适配器活跃输出；
    /// - 排除已有其他活跃输出时的非虚拟纯 `Microsoft Basic Render Driver (0x1414:0x008C)`，并按小写 `DeviceName` 去重，
    ///   确保 IddCx 超级屏/扩展虚拟屏激活时分辨率与 DPI 控制使用的 `display_id` 与抓屏端 1:1 精确对应。
    fn enumerate_dxgi_active_devices() -> Result<Vec<(String, bool)>, InfraError> {
        let gdi_adapters: HashMap<String, DisplayAdapterInfo> = enumerate_host_display_adapters()
            .unwrap_or_default()
            .into_iter()
            .filter(|item| !item.device_name.is_empty())
            .map(|item| (item.device_name.to_ascii_lowercase(), item))
            .collect();
        let mut raw_outputs = Vec::new();
        let mut virtual_map: HashMap<String, bool> = HashMap::new();

        // SAFETY: 只读枚举 DXGI 适配器与已附着桌面的输出设备元数据。
        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().map_err(|err| InfraError::SystemControl {
                    action: "display_mode_switch",
                    reason: format!("CreateDXGIFactory1 失败：{err}"),
                })?;
            let mut adapter_index = 0u32;
            loop {
                let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(adapter_index) {
                    Ok(a) => a,
                    Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(err) => {
                        return Err(InfraError::SystemControl {
                            action: "display_mode_switch",
                            reason: format!("EnumAdapters1 失败：{err}"),
                        });
                    }
                };
                let adesc = adapter
                    .GetDesc1()
                    .map_err(|err| InfraError::SystemControl {
                        action: "display_mode_switch",
                        reason: format!("IDXGIAdapter1::GetDesc1 失败：{err}"),
                    })?;
                let is_software = (adesc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
                let adapter_desc = utf16_null_terminated(&adesc.Description);

                let mut output_index = 0u32;
                loop {
                    let output: IDXGIOutput = match adapter.EnumOutputs(output_index) {
                        Ok(o) => o,
                        Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(err) => {
                            return Err(InfraError::SystemControl {
                                action: "display_mode_switch",
                                reason: format!("EnumOutputs 失败：{err}"),
                            });
                        }
                    };
                    if let Ok(odesc) = output.GetDesc()
                        && odesc.AttachedToDesktop.as_bool()
                    {
                        let device_name = utf16_null_terminated(&odesc.DeviceName);
                        let key = device_name.to_ascii_lowercase();
                        let is_virtual_output = inspect_dxgi_output_is_virtual(
                            &key,
                            &odesc.DeviceName,
                            &adapter_desc,
                            &gdi_adapters,
                        );
                        virtual_map.entry(key).or_insert(is_virtual_output);
                        raw_outputs.push(DxgiRawOutputMeta {
                            device_name,
                            vendor_id: adesc.VendorId,
                            device_id: adesc.DeviceId,
                            adapter_flags: adesc.Flags,
                            adapter_desc: adapter_desc.clone(),
                            is_software_adapter: is_software,
                            is_virtual_output,
                        });
                    }
                    output_index += 1;
                }
                adapter_index += 1;
            }
        }

        let names = select_two_pass_dxgi_device_names(&raw_outputs);
        if names.is_empty() {
            return Err(InfraError::SystemControl {
                action: "display_mode_switch",
                reason: "DXGI 未枚举到任何附着桌面的显示输出".to_owned(),
            });
        }
        Ok(names
            .into_iter()
            .map(|name| {
                let is_virtual = virtual_map
                    .get(&name.to_ascii_lowercase())
                    .copied()
                    .unwrap_or(false);
                (name, is_virtual)
            })
            .collect())
    }

    /// 将 0-based `display_id` 解析为 `(活跃 GDI 设备名, 是否虚拟显示器)`。
    fn resolve_active_device_info(display_id: u16) -> Result<(String, bool), InfraError> {
        if let Ok(dxgi_devices) = enumerate_dxgi_active_devices() {
            if let Some((found, is_virtual)) = dxgi_devices.get(usize::from(display_id))
                && !found.is_empty()
            {
                return Ok((found.clone(), *is_virtual));
            }
            return Err(InfraError::invalid_input(
                "display_id",
                format!(
                    "显示器编号 {display_id} 超出当前活跃显示器数量（共 {} 块）",
                    dxgi_devices.len()
                ),
            ));
        }

        let active: Vec<_> = enumerate_host_display_adapters()?
            .into_iter()
            .filter(|item| item.active && !item.mirroring_driver && !item.device_name.is_empty())
            .collect();
        if let Some(found) = active.get(usize::from(display_id)) {
            let is_virtual = found.detected_virtual_driver.is_some()
                || classify_virtual_driver(&found.device_string, &found.device_id).is_some();
            return Ok((found.device_name.clone(), is_virtual));
        }
        Err(InfraError::invalid_input(
            "display_id",
            format!(
                "显示器编号 {display_id} 超出当前活跃显示器数量（共 {} 块）",
                active.len()
            ),
        ))
    }

    /// 将 0-based `display_id` 解析为活跃 GDI 设备名（如 `\\.\DISPLAY1`）。
    fn resolve_active_device_name(display_id: u16) -> Result<String, InfraError> {
        resolve_active_device_info(display_id).map(|(name, _)| name)
    }

    /// 读取指定 GDI 显示设备的当前分辨率、刷新率与色深快照，供会话结束时精确还原。
    fn read_current_saved_resolution(device_name: &str) -> Result<SavedResolution, InfraError> {
        let wide_name = to_wide_null(device_name);
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `wide_name` 以 NUL 结尾，`dm` 已填充准确 `dmSize`。
        let ok = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(wide_name.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut dm,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        };
        if !ok.as_bool() || dm.dmPelsWidth == 0 || dm.dmPelsHeight == 0 {
            return Err(InfraError::SystemControl {
                action: "set_display_mode",
                reason: format!("无法读取显示器 {device_name} 的当前原始分辨率"),
            });
        }
        Ok(SavedResolution {
            width: dm.dmPelsWidth,
            height: dm.dmPelsHeight,
            refresh_hz: dm.dmDisplayFrequency.max(30),
            bits_per_pel: if dm.dmBitsPerPel >= 16 {
                dm.dmBitsPerPel
            } else {
                32
            },
        })
    }

    /// 枚举指定 `display_id` 支持并经宽高降序过滤去重后的显示模式列表。
    pub(crate) fn list_modes(display_id: u16) -> Result<Vec<DisplayModeDescriptor>, InfraError> {
        let device_name = resolve_active_device_name(display_id)?;
        let raw_modes = enumerate_supported_modes(&device_name)?;
        Ok(filter_and_sort_display_modes(&raw_modes))
    }

    /// 切换指定显示器分辨率与刷新率（`dwFlags = 0`），并在成功后自动联动该分辨率对应的记忆/推荐 DPI。
    pub(crate) fn set_mode(
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<(), InfraError> {
        if width.max(height) < 640 || width.min(height) < 480 {
            return Err(InfraError::invalid_input(
                "resolution",
                format!("目标分辨率 {width}x{height} 过小，拒绝应用"),
            ));
        }
        let (device_name, is_virtual) = resolve_active_device_info(display_id)?;
        let original = read_current_saved_resolution(&device_name)?;
        let pre_switch_dpi = get_ccd_scale_percent_for_device(&device_name)
            .ok()
            .map(|scale_percent| SavedDpiScale { scale_percent });
        let supported = enumerate_supported_modes(&device_name)?;

        let Some(chosen) = select_closest_physical_mode(&supported, width, height, refresh_hz)
        else {
            if is_virtual {
                return Err(InfraError::SystemControl {
                    action: "set_display_mode",
                    reason: format!(
                        "当前虚拟显示器 {device_name} 的驱动模式表不支持 {width}x{height}@{refresh_hz}Hz，请改选该虚拟屏支持的分辨率档位",
                    ),
                });
            }
            return Err(InfraError::Unsupported {
                feature: PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE,
                reason: format!(
                    "物理显示器 {device_name} 的 EDID 不支持目标分辨率 {width}x{height}@{refresh_hz}Hz，请切换至虚拟屏或超级屏模式适配",
                ),
            });
        };

        if (width != original.width || height != original.height)
            && chosen.width == original.width
            && chosen.height == original.height
            && (refresh_hz == 0 || u32::from(refresh_hz) == original.refresh_hz)
        {
            if is_virtual {
                return Err(InfraError::SystemControl {
                    action: "set_display_mode",
                    reason: format!(
                        "当前虚拟显示器 {device_name} 仅支持保持当前 {}x{} 而无法切换至 {width}x{height}",
                        original.width, original.height
                    ),
                });
            }
            return Err(InfraError::Unsupported {
                feature: PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE,
                reason: format!(
                    "物理显示器 {device_name} 仅支持保持当前 {}x{} 而无法贴合目标 {width}x{height}，需启用虚拟屏/超级屏适配",
                    original.width, original.height
                ),
            });
        }

        let rc = apply_volatile_devmode(
            &device_name,
            chosen.width,
            chosen.height,
            u32::from(chosen.refresh_hz.max(30)),
            chosen.bits_per_pel,
        );
        if rc != DISP_CHANGE_SUCCESSFUL.0 {
            return Err(InfraError::SystemControl {
                action: "set_display_mode",
                reason: format!(
                    "切换显示器 {device_name} 至 {}x{}@{}Hz 失败：{}",
                    chosen.width,
                    chosen.height,
                    chosen.refresh_hz,
                    format_disp_change_error(rc)
                ),
            });
        }

        // 仅对持久化物理显示器记录还原基线；虚拟屏在会话退出时将被直接卸载，不写入全局恢复表防死条目滞留。
        if !is_virtual {
            let mut guard = lock_restore_registry("set_display_mode")?;
            guard.record_resolution_if_absent(device_name.clone(), original);
            if let Some(orig_dpi) = pre_switch_dpi {
                guard.record_dpi_scale_if_absent(device_name.clone(), orig_dpi);
            }
        }

        let preferred_dpi =
            with_dpi_memory(|mem| mem.resolve_scale_for(chosen.width, chosen.height));
        let _ = apply_scale_for_device(&device_name, !is_virtual, preferred_dpi, true, false);
        Ok(())
    }

    /// 查询指定显示器实时系统 DPI 缩放百分比。
    pub(crate) fn get_scale(display_id: u16) -> Result<u16, InfraError> {
        let device_name = resolve_active_device_name(display_id)?;
        get_ccd_scale_percent_for_device(&device_name)
    }

    /// 实时调整指定显示器系统 DPI 缩放百分比并持久化记忆到当前分辨率档位。
    pub(crate) fn set_scale(display_id: u16, scale_percent: u16) -> Result<(), InfraError> {
        let (device_name, is_virtual) = resolve_active_device_info(display_id)?;
        apply_scale_for_device(&device_name, !is_virtual, scale_percent, false, true)
    }

    /// 为指定设备应用系统 DPI 缩放，仅对物理设备记录首次原始值并按需写入分辨率-DPI 记忆表。
    fn apply_scale_for_device(
        device_name: &str,
        record_for_restore: bool,
        scale_percent: u16,
        clamp_to_monitor_bounds: bool,
        persist_for_current_res: bool,
    ) -> Result<(), InfraError> {
        let (original_dpi, effective_pct) = apply_ccd_scale_percent_for_device(
            device_name,
            scale_percent,
            clamp_to_monitor_bounds,
        )?;
        if record_for_restore && let Ok(mut guard) = lock_restore_registry("set_display_scale") {
            guard.record_dpi_scale_if_absent(device_name.to_owned(), original_dpi);
        }
        if persist_for_current_res && let Ok(cur_res) = read_current_saved_resolution(device_name) {
            let snapshot = with_dpi_memory(|mem| {
                let _ = mem.remember(cur_res.width, cur_res.height, effective_pct);
                mem.clone()
            });
            persist_dpi_memory_snapshot(&snapshot);
        }
        Ok(())
    }

    /// 恢复本次会话期间修改过的全部显示器原始分辨率与系统 DPI 缩放比例（幂等，不持锁调 Win32 API）。
    pub(crate) fn restore_all() -> Result<(), InfraError> {
        if RESTORE_REGISTRY.get().is_none() {
            return Ok(());
        }
        let (resolutions, dpi_scales) =
            lock_restore_registry("restore_display_settings")?.snapshot_entries();
        if resolutions.is_empty() && dpi_scales.is_empty() {
            return Ok(());
        }

        let active_devices: Option<HashSet<String>> =
            enumerate_host_display_adapters().ok().map(|adapters| {
                adapters
                    .into_iter()
                    .filter(|item| item.active && !item.device_name.is_empty())
                    .map(|item| item.device_name.to_ascii_lowercase())
                    .collect()
            });

        let mut failures = Vec::new();
        let mut succeeded_resolutions = Vec::new();
        for (device_name, saved) in resolutions {
            // 若目标显示设备已从系统移除（例如已卸载虚拟屏或热拔除副屏），直接清理陈旧恢复条目而非永久报错。
            if active_devices
                .as_ref()
                .is_some_and(|set| !set.contains(&device_name.to_ascii_lowercase()))
            {
                succeeded_resolutions.push(device_name);
                continue;
            }
            let rc = apply_volatile_devmode(
                &device_name,
                saved.width,
                saved.height,
                saved.refresh_hz,
                saved.bits_per_pel,
            );
            if rc == DISP_CHANGE_SUCCESSFUL.0 {
                succeeded_resolutions.push(device_name);
            } else {
                failures.push(format!(
                    "恢复 {device_name} 分辨率失败：{}",
                    format_disp_change_error(rc)
                ));
            }
        }

        let mut succeeded_dpi = Vec::new();
        for (device_name, saved) in dpi_scales {
            if active_devices
                .as_ref()
                .is_some_and(|set| !set.contains(&device_name.to_ascii_lowercase()))
            {
                succeeded_dpi.push(device_name);
                continue;
            }
            match apply_ccd_scale_percent_for_device(&device_name, saved.scale_percent, true) {
                Ok(_) => succeeded_dpi.push(device_name),
                Err(err) => failures.push(err.to_string()),
            }
        }

        if !succeeded_resolutions.is_empty() || !succeeded_dpi.is_empty() {
            lock_restore_registry("restore_display_settings")?
                .remove_restored(&succeeded_resolutions, &succeeded_dpi);
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(InfraError::SystemControl {
                action: "restore_display_settings",
                reason: failures.join("；"),
            })
        }
    }

    /// 以 `CDS_TYPE(0)`（`dwFlags = 0` 纯内存临时态）应用分辨率与刷新率变更，绝不污染系统注册表。
    fn apply_volatile_devmode(device_name: &str, w: u32, h: u32, hz: u32, bpp: u32) -> i32 {
        let wide_name = to_wide_null(device_name);
        let dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            dmPelsWidth: w,
            dmPelsHeight: h,
            dmDisplayFrequency: hz,
            dmBitsPerPel: if bpp >= 16 { bpp } else { 32 },
            dmFields: DEVMODE_FIELD_FLAGS(
                DM_PELSWIDTH.0 | DM_PELSHEIGHT.0 | DM_DISPLAYFREQUENCY.0 | DM_BITSPERPEL.0,
            ),
            ..Default::default()
        };
        // SAFETY: 强制使用 `CDS_TYPE(0)`（`dwFlags = 0` 内存临时态），绝不触碰注册表。
        unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(wide_name.as_ptr()),
                Some(&dm),
                None,
                CDS_TYPE(0),
                None,
            )
            .0
        }
    }
}
