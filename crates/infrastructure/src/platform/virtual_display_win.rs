//! Windows GDI 显示适配器枚举、物理拓扑快照采集、虚拟屏分辨率匹配与原子拓扑还原实现。
//!
//! 本模块仅在真实调用激活或还原时执行 `ChangeDisplaySettingsExW`；所有只读探测与快照采集绝不改动系统显示配置。
//!
//! @author kongweiguang

#[cfg(windows)]
use std::mem::size_of;

#[cfg(windows)]
use windows::Win32::Graphics::Gdi::{
    CDS_NORESET, CDS_RESET, CDS_SET_PRIMARY, CDS_TEST, CDS_UPDATEREGISTRY,
    ChangeDisplaySettingsExW, DEVMODE_FIELD_FLAGS, DEVMODEW, DISP_CHANGE, DISP_CHANGE_SUCCESSFUL,
    DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICE_MIRRORING_DRIVER, DISPLAY_DEVICE_PRIMARY_DEVICE,
    DISPLAY_DEVICEW, DM_BITSPERPEL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION,
    ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, ENUM_DISPLAY_SETTINGS_MODE,
    EnumDisplayDevicesW, EnumDisplaySettingsExW,
};
#[cfg(windows)]
use windows::core::PCWSTR;

#[cfg(windows)]
use crate::platform::virtual_display::{
    DisplayModeCandidate, DisplayTopologyEntry, classify_virtual_driver,
    compute_primary_switch_shifts, select_best_display_mode,
};
use crate::{
    error::InfraError,
    platform::virtual_display::{DisplayAdapterInfo, DisplayTopologySnapshot},
};

/// 枚举当前宿主操作系统的全部显示适配器；非 Windows 平台返回空切片。
#[cfg(windows)]
pub(crate) fn enumerate_host_display_adapters() -> Result<Vec<DisplayAdapterInfo>, InfraError> {
    const MAX_ADAPTERS: u32 = 128;
    let mut adapters = Vec::new();
    for dev_num in 0..MAX_ADAPTERS {
        let mut device = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `device` 已清零并设置准确大小 `cb`，`lpdevice` 传入 `None` 按索引枚举本机显示适配器。
        let ok = unsafe { EnumDisplayDevicesW(None, dev_num, &mut device, 0) };
        if !ok.as_bool() {
            break;
        }
        let device_name = utf16_null_terminated(&device.DeviceName);
        let device_string = utf16_null_terminated(&device.DeviceString);
        let device_id = utf16_null_terminated(&device.DeviceID);
        let flags = device.StateFlags.0;
        let active = (flags & DISPLAY_DEVICE_ACTIVE.0) != 0;
        let primary = (flags & DISPLAY_DEVICE_PRIMARY_DEVICE.0) != 0;
        let mirroring_driver = (flags & DISPLAY_DEVICE_MIRRORING_DRIVER.0) != 0;
        let detected_virtual_driver = classify_virtual_driver(&device_string, &device_id);
        adapters.push(DisplayAdapterInfo {
            device_name,
            device_string,
            device_id,
            active,
            primary,
            mirroring_driver,
            detected_virtual_driver,
        });
    }
    Ok(adapters)
}

/// 非 Windows 平台当前无本地 Windows GDI 显示适配器枚举实现，返回空列表。
#[cfg(not(windows))]
pub(crate) fn enumerate_host_display_adapters() -> Result<Vec<DisplayAdapterInfo>, InfraError> {
    Ok(Vec::new())
}

/// 采集当前主机所有显示器的只读拓扑快照（分辨率、刷新率、坐标与主屏状态），供超级屏退出或崩溃时精确回滚。
#[cfg(windows)]
pub(crate) fn capture_host_topology_snapshot() -> Result<DisplayTopologySnapshot, InfraError> {
    let adapters = enumerate_host_display_adapters()?;
    let mut entries = Vec::with_capacity(adapters.len());
    for adapter in adapters {
        let mode = read_current_display_mode(&adapter.device_name);
        let (x, y, width, height, refresh_hz, bits_per_pel) = mode.unwrap_or_default();
        entries.push(DisplayTopologyEntry {
            device_name: adapter.device_name,
            device_string: adapter.device_string,
            device_id: adapter.device_id,
            active: adapter.active,
            primary: adapter.primary,
            position_x: x,
            position_y: y,
            width,
            height,
            refresh_hz,
            bits_per_pel,
            detected_virtual_driver: adapter.detected_virtual_driver,
        });
    }
    Ok(DisplayTopologySnapshot { entries })
}

/// 非 Windows 平台返回空拓扑快照。
#[cfg(not(windows))]
pub(crate) fn capture_host_topology_snapshot() -> Result<DisplayTopologySnapshot, InfraError> {
    Ok(DisplayTopologySnapshot {
        entries: Vec::new(),
    })
}

/// 枚举指定 Windows 显示设备支持的候选分辨率与刷新率列表。
#[cfg(windows)]
pub(crate) fn enumerate_supported_modes(
    device_name: &str,
) -> Result<Vec<DisplayModeCandidate>, InfraError> {
    const MAX_MODES: u32 = 2048;
    let wide_name = to_wide_null(device_name);
    let mut modes = Vec::new();
    for index in 0..MAX_MODES {
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `wide_name` 以 NUL 结尾，`dm` 已清零并填充准确 `dmSize`。
        let ok = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(wide_name.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(index),
                &mut dm,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        };
        if !ok.as_bool() {
            break;
        }
        if dm.dmPelsWidth == 0 || dm.dmPelsHeight == 0 {
            continue;
        }
        let refresh_hz = u16::try_from(dm.dmDisplayFrequency).unwrap_or(60);
        let candidate = DisplayModeCandidate {
            width: dm.dmPelsWidth,
            height: dm.dmPelsHeight,
            refresh_hz,
            bits_per_pel: dm.dmBitsPerPel,
        };
        if !modes.contains(&candidate) {
            modes.push(candidate);
        }
    }
    Ok(modes)
}

/// 在已安装的 Windows 虚拟显示器上匹配并应用目标分辨率、刷新率与主屏属性。
/// 当 `make_primary` 为 `true` 时，会先为其余活跃显示器暂存无重叠坐标平移，再原子提交主屏切换。
#[cfg(windows)]
pub(crate) fn activate_windows_virtual_adapter(
    adapter: &DisplayAdapterInfo,
    snapshot: &DisplayTopologySnapshot,
    width: u32,
    height: u32,
    refresh_hz: u16,
    make_primary: bool,
) -> Result<(), InfraError> {
    let supported = enumerate_supported_modes(&adapter.device_name)?;
    let chosen = select_best_display_mode(&supported, width, height, refresh_hz).unwrap_or(
        DisplayModeCandidate {
            width,
            height,
            refresh_hz,
            bits_per_pel: 32,
        },
    );

    let wide_name = to_wide_null(&adapter.device_name);
    let mut dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmPelsWidth: chosen.width,
        dmPelsHeight: chosen.height,
        dmDisplayFrequency: u32::from(chosen.refresh_hz),
        dmBitsPerPel: if chosen.bits_per_pel >= 16 {
            chosen.bits_per_pel
        } else {
            32
        },
        dmFields: DEVMODE_FIELD_FLAGS(
            DM_PELSWIDTH.0
                | DM_PELSHEIGHT.0
                | DM_DISPLAYFREQUENCY.0
                | DM_BITSPERPEL.0
                | DM_POSITION.0,
        ),
        ..Default::default()
    };
    let pos_x = if make_primary {
        0
    } else {
        snapshot.right_most_active_edge()
    };
    dm.Anonymous1.Anonymous2.dmPosition.x = pos_x;
    dm.Anonymous1.Anonymous2.dmPosition.y = 0;

    // 先用 CDS_TEST 试探驱动是否接受该模式，避免盲目切换导致桌面闪烁或异常。
    // SAFETY: `wide_name` 以 NUL 结尾，`dm` 在调用期间有效。
    let test_rc = unsafe {
        ChangeDisplaySettingsExW(PCWSTR(wide_name.as_ptr()), Some(&dm), None, CDS_TEST, None)
    };
    if test_rc != DISP_CHANGE_SUCCESSFUL {
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "虚拟显示器 {}（{}）拒绝应用 {}x{}@{}Hz（Win32 错误码 {}）；请确认虚拟显示驱动已插入虚拟屏幕",
                adapter.device_name,
                adapter.device_string,
                chosen.width,
                chosen.height,
                chosen.refresh_hz,
                test_rc.0
            ),
        });
    }

    let mut flags = CDS_UPDATEREGISTRY.0 | CDS_NORESET.0;
    if make_primary {
        flags |= CDS_SET_PRIMARY.0;
    }
    // SAFETY: 参数均经 `CDS_TEST` 验证，通过 `CDS_NORESET` 暂存后再统一提交。
    let stage_rc = unsafe {
        ChangeDisplaySettingsExW(
            PCWSTR(wide_name.as_ptr()),
            Some(&dm),
            None,
            windows::Win32::Graphics::Gdi::CDS_TYPE(flags),
            None,
        )
    };
    if stage_rc != DISP_CHANGE_SUCCESSFUL {
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "暂存虚拟显示器 {} 配置失败（Win32 错误码 {}）",
                adapter.device_name, stage_rc.0
            ),
        });
    }

    // 切换新主屏到 (0, 0) 时，同步暂存原主屏及其他活跃屏的右移坐标，杜绝坐标重叠与 GDI 拒绝提交。
    if make_primary {
        let shifts = compute_primary_switch_shifts(snapshot, &adapter.device_name, chosen.width);
        for (other_device, shifted_x, shifted_y) in shifts {
            let wide_other = to_wide_null(&other_device);
            let mut other_dm = DEVMODEW {
                dmSize: size_of::<DEVMODEW>() as u16,
                dmFields: DEVMODE_FIELD_FLAGS(DM_POSITION.0),
                ..Default::default()
            };
            other_dm.Anonymous1.Anonymous2.dmPosition.x = shifted_x;
            other_dm.Anonymous1.Anonymous2.dmPosition.y = shifted_y;

            // SAFETY: 仅更新已有活跃显示器的 `DM_POSITION`，配合 `CDS_NORESET` 与新主屏一并原子提交。
            let shift_rc = unsafe {
                ChangeDisplaySettingsExW(
                    PCWSTR(wide_other.as_ptr()),
                    Some(&other_dm),
                    None,
                    windows::Win32::Graphics::Gdi::CDS_TYPE(CDS_UPDATEREGISTRY.0 | CDS_NORESET.0),
                    None,
                )
            };
            if shift_rc != DISP_CHANGE_SUCCESSFUL {
                return Err(InfraError::VirtualDisplay {
                    reason: format!(
                        "切换主屏前暂存已有显示器 {other_device} 坐标 ({shifted_x}, {shifted_y}) 失败（Win32 错误码 {}）",
                        shift_rc.0
                    ),
                });
            }
        }
    }

    commit_display_settings_change()
}

/// 分离并停用指定 Windows 虚拟显示器（将其宽高置 0 脱离桌面）。
#[cfg(windows)]
pub(crate) fn detach_windows_virtual_adapter(device_name: &str) -> Result<(), InfraError> {
    let wide_name = to_wide_null(device_name);
    let mut dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmPelsWidth: 0,
        dmPelsHeight: 0,
        dmFields: DEVMODE_FIELD_FLAGS(DM_PELSWIDTH.0 | DM_PELSHEIGHT.0 | DM_POSITION.0),
        ..Default::default()
    };
    dm.Anonymous1.Anonymous2.dmPosition.x = 0;
    dm.Anonymous1.Anonymous2.dmPosition.y = 0;

    // SAFETY: `wide_name` 与 `dm` 有效，使用 `CDS_NORESET` 分离后统一提交。
    let rc = unsafe {
        ChangeDisplaySettingsExW(
            PCWSTR(wide_name.as_ptr()),
            Some(&dm),
            None,
            windows::Win32::Graphics::Gdi::CDS_TYPE(CDS_UPDATEREGISTRY.0 | CDS_NORESET.0),
            None,
        )
    };
    if rc != DISP_CHANGE_SUCCESSFUL {
        return Err(InfraError::VirtualDisplay {
            reason: format!("分离虚拟显示器 {device_name} 失败（Win32 错误码 {}）", rc.0),
        });
    }
    commit_display_settings_change()
}

/// 按之前保存的 `DisplayTopologySnapshot` 恢复所有物理/虚拟显示器的分辨率、坐标与主屏状态。
/// 先暂存原主屏与其他活跃屏、再分离多余虚拟屏，最后统一提交以防 GDI 拒绝短暂零活跃屏拓扑。
#[cfg(windows)]
pub(crate) fn restore_host_topology_snapshot(
    snapshot: &DisplayTopologySnapshot,
) -> Result<(), InfraError> {
    if snapshot.entries.is_empty() {
        return Ok(());
    }
    let mut ordered: Vec<&DisplayTopologyEntry> = snapshot.entries.iter().collect();
    ordered.sort_by_key(|entry| (!entry.primary, !entry.active));

    let mut failures = Vec::new();
    for entry in ordered {
        if entry.device_name.is_empty() {
            continue;
        }
        let wide_name = to_wide_null(&entry.device_name);
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let mut flags = CDS_UPDATEREGISTRY.0 | CDS_NORESET.0;
        if entry.active && entry.width > 0 && entry.height > 0 {
            dm.dmPelsWidth = entry.width;
            dm.dmPelsHeight = entry.height;
            dm.dmDisplayFrequency = u32::from(entry.refresh_hz.max(30));
            dm.dmBitsPerPel = if entry.bits_per_pel >= 16 {
                entry.bits_per_pel
            } else {
                32
            };
            dm.dmFields = DEVMODE_FIELD_FLAGS(
                DM_PELSWIDTH.0
                    | DM_PELSHEIGHT.0
                    | DM_DISPLAYFREQUENCY.0
                    | DM_BITSPERPEL.0
                    | DM_POSITION.0,
            );
            dm.Anonymous1.Anonymous2.dmPosition.x = entry.position_x;
            dm.Anonymous1.Anonymous2.dmPosition.y = entry.position_y;
            if entry.primary {
                flags |= CDS_SET_PRIMARY.0;
            }
        } else {
            dm.dmPelsWidth = 0;
            dm.dmPelsHeight = 0;
            dm.dmFields = DEVMODE_FIELD_FLAGS(DM_PELSWIDTH.0 | DM_PELSHEIGHT.0 | DM_POSITION.0);
        }

        // SAFETY: 逐项恢复已记录的显示器配置，单项失败不阻断其余物理主屏恢复。
        let rc = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(wide_name.as_ptr()),
                Some(&dm),
                None,
                windows::Win32::Graphics::Gdi::CDS_TYPE(flags),
                None,
            )
        };
        if rc != DISP_CHANGE_SUCCESSFUL {
            failures.push(format!("{}(code={})", entry.device_name, rc.0));
        }
    }

    let commit_res = commit_display_settings_change();
    match (failures.is_empty(), commit_res) {
        (true, Ok(())) => Ok(()),
        (false, Ok(())) => Err(InfraError::VirtualDisplay {
            reason: format!("部分显示器拓扑恢复失败：{}", failures.join(", ")),
        }),
        (true, Err(err)) => Err(err),
        (false, Err(err)) => Err(InfraError::VirtualDisplay {
            reason: format!(
                "恢复显示器拓扑失败（{}），提交也失败：{err}",
                failures.join(", ")
            ),
        }),
    }
}

/// 非 Windows 平台对激活与拓扑恢复显式返回未支持错误，绝不假成功。
#[cfg(not(windows))]
pub(crate) fn activate_windows_virtual_adapter(
    _adapter: &DisplayAdapterInfo,
    _snapshot: &DisplayTopologySnapshot,
    _width: u32,
    _height: u32,
    _refresh_hz: u16,
    _make_primary: bool,
) -> Result<(), InfraError> {
    Err(InfraError::VirtualDisplay {
        reason: "当前操作系统不支持 Windows GDI/IddCx 虚拟显示器激活".to_owned(),
    })
}

/// 非 Windows 平台分离虚拟显示器安全返回成功（无托管 Windows 虚拟屏）。
#[cfg(not(windows))]
pub(crate) fn detach_windows_virtual_adapter(_device_name: &str) -> Result<(), InfraError> {
    Ok(())
}

/// 非 Windows 平台拓扑快照还原安全空操作。
#[cfg(not(windows))]
pub(crate) fn restore_host_topology_snapshot(
    _snapshot: &DisplayTopologySnapshot,
) -> Result<(), InfraError> {
    Ok(())
}

/// 提交所有已通过 `CDS_NORESET` 暂存的显示配置变更，原子刷新 Windows 桌面拓扑。
#[cfg(windows)]
fn commit_display_settings_change() -> Result<(), InfraError> {
    // SAFETY: 传入空设备名与空 DEVMODE 表示提交所有已暂存的 `ChangeDisplaySettingsExW` 变更。
    let rc: DISP_CHANGE =
        unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_RESET, None) };
    if rc != DISP_CHANGE_SUCCESSFUL {
        return Err(InfraError::VirtualDisplay {
            reason: format!("提交显示拓扑变更失败（Win32 错误码 {}）", rc.0),
        });
    }
    Ok(())
}

/// 读取单个显示设备的当前运行模式（位置、分辨率、刷新率与色深）。
#[cfg(windows)]
fn read_current_display_mode(device_name: &str) -> Option<(i32, i32, u32, u32, u16, u32)> {
    let wide_name = to_wide_null(device_name);
    let mut dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `wide_name` 以 NUL 结尾，`dm` 已填充正确大小。
    let ok = unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(wide_name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    };
    if !ok.as_bool() {
        return None;
    }
    // SAFETY: `dmPosition` 属于 `DEVMODEW` 显示分支成员，调用 `EnumDisplaySettingsExW` 后该分支有效。
    let (x, y) = unsafe {
        (
            dm.Anonymous1.Anonymous2.dmPosition.x,
            dm.Anonymous1.Anonymous2.dmPosition.y,
        )
    };
    let hz = u16::try_from(dm.dmDisplayFrequency).unwrap_or(60);
    Some((x, y, dm.dmPelsWidth, dm.dmPelsHeight, hz, dm.dmBitsPerPel))
}

/// 将 Win32 定长 UTF-16 缓冲截取至首个 NUL 终止符并解码为 Rust `String`。
#[cfg(windows)]
fn utf16_null_terminated(buffer: &[u16]) -> String {
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// 将 Rust 字符串编码为以 NUL 结尾的 UTF-16 宽字符缓冲区。
#[cfg(windows)]
fn to_wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}
