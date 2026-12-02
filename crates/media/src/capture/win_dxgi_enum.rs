//! Windows DXGI 物理/虚拟显示器枚举与 GDI 刷新率、系统光标可见性只读查询辅助模块。
//!
//! @author kongweiguang

use std::{
    mem::size_of,
    time::{SystemTime, UNIX_EPOCH},
};

use nndesk_application::{AppError, ports::media::DisplayInfo};
use windows::{
    Win32::{
        Graphics::{
            Dxgi::{
                CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND,
                IDXGIAdapter1, IDXGIFactory1, IDXGIOutput,
            },
            Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW},
        },
        UI::WindowsAndMessaging::{CURSOR_SHOWING, CURSORINFO, GetCursorInfo},
    },
    core::PCWSTR,
};

/// 内部输出绑定条目，将对外稳定 `display_id` 映射到 DXGI 适配器与输出索引。
#[derive(Clone, Debug)]
pub(crate) struct OutputBinding {
    pub info: DisplayInfo,
    pub adapter_index: u32,
    pub output_index: u32,
}

/// 枚举当前 Windows 主机所有活跃 DXGI 显示器（优先跳过纯软件适配器）。
pub fn enumerate_dxgi_displays() -> Result<Vec<DisplayInfo>, AppError> {
    Ok(collect_output_bindings()?
        .into_iter()
        .map(|entry| entry.info)
        .collect())
}

/// 遍历 DXGI 适配器与输出，收集稳定编号后的显示器拓扑信息。
pub(crate) fn collect_output_bindings() -> Result<Vec<OutputBinding>, AppError> {
    let mut results = Vec::new();
    let mut next_id = 0u16;

    // SAFETY: 标准 DXGI 工厂与适配器/输出只读枚举。
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()
            .map_err(|err| AppError::Media(format!("CreateDXGIFactory1 失败：{err}")))?;
        let mut adapter_index = 0u32;
        loop {
            let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(adapter_index) {
                Ok(a) => a,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(err) => {
                    return Err(AppError::Media(format!("EnumAdapters1 失败：{err}")));
                }
            };
            let adesc = adapter
                .GetDesc1()
                .map_err(|err| AppError::Media(format!("IDXGIAdapter1::GetDesc1 失败：{err}")))?;
            let is_software = (adesc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
            if !is_software {
                let mut output_index = 0u32;
                loop {
                    let output: IDXGIOutput = match adapter.EnumOutputs(output_index) {
                        Ok(o) => o,
                        Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(err) => {
                            return Err(AppError::Media(format!("EnumOutputs 失败：{err}")));
                        }
                    };
                    if let Ok(odesc) = output.GetDesc()
                        && odesc.AttachedToDesktop.as_bool()
                    {
                        let rect = odesc.DesktopCoordinates;
                        let width = rect.right.saturating_sub(rect.left).max(0) as u32;
                        let height = rect.bottom.saturating_sub(rect.top).max(0) as u32;
                        let is_primary = rect.left == 0 && rect.top == 0;
                        let name = utf16_null_terminated(&odesc.DeviceName);
                        let refresh_hz = query_display_refresh_hz(&odesc.DeviceName);
                        results.push(OutputBinding {
                            info: DisplayInfo {
                                id: next_id,
                                name,
                                width,
                                height,
                                refresh_hz,
                                x: rect.left,
                                y: rect.top,
                                is_primary,
                                is_virtual: false,
                                scale_percent: 100,
                            },
                            adapter_index,
                            output_index,
                        });
                        next_id = next_id.saturating_add(1);
                    }
                    output_index += 1;
                }
            }
            adapter_index += 1;
        }
    }

    Ok(results)
}

/// 查询指定 GDI 显示设备的当前刷新率，查询失败时保守回退至 60 Hz。
pub(crate) fn query_display_refresh_hz(device_name: &[u16]) -> u16 {
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `device_name` 来自 `DXGI_OUTPUT_DESC::DeviceName`（以 NUL 结尾的宽字符数组）。
    let ok = unsafe {
        EnumDisplaySettingsW(
            PCWSTR(device_name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
        )
        .as_bool()
    };
    if ok && mode.dmDisplayFrequency > 0 && mode.dmDisplayFrequency <= u32::from(u16::MAX) {
        mode.dmDisplayFrequency as u16
    } else {
        60
    }
}

/// 通过 Win32 `GetCursorInfo` 核验操作系统级光标是否处于显示状态。
pub(crate) fn query_os_cursor_visible() -> bool {
    let mut ci = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `cbSize` 已按结构大小精确设置。
    unsafe { GetCursorInfo(&mut ci).is_ok() && (ci.flags.0 & CURSOR_SHOWING.0) != 0 }
}

/// 将以 NUL 结尾的 UTF-16 固定缓冲转换为 Rust `String`。
fn utf16_null_terminated(buf: &[u16]) -> String {
    let end = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// 返回当前 UNIX 微秒时间戳，用于端到端帧延迟测量。
pub(crate) fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
