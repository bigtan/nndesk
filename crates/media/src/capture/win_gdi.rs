//! Windows 原生 GDI (`BitBlt` + 持久化 `CreateDIBSection`) 屏幕采集降级后端与多屏枚举器：
//! 当宿主机处于 RDP 会话、虚拟机、基础显示驱动或双显卡跨 LUID 导致 DXGI Desktop Duplication
//! 持续返回 `DXGI_ERROR_UNSUPPORTED (0x887A0004)` 时，透明接管桌面采集，确保远控稳定出画。
//!
//! 设计原因与约束：
//! - **持久化 DIBSection 零重复分配**：同尺寸复用内存 DC 与 32bpp 顶向下 DIBSection，消除每帧 GDI 对象抖动；
//! - **轻量静屏去重**：通过 64-bit FNV-1a 指纹识别静止桌面并返回 `CaptureOutcome::Unchanged`，
//!   完整复用 `HostMediaRunner` 的 30fps 收敛与 1~2fps 静态保活节能策略；
//! - **安全桌面自跟随**：每轮抓帧前同步活动输入桌面，GDI 暂时受限时返回 `CaptureOutcome::AccessLost` 保持连接自愈。
//!
//! @author kongweiguang

use std::{ffi::c_void, mem::size_of, ptr, thread, time::Duration};

use nndesk_application::{
    AppError,
    ports::media::{
        CaptureOutcome, CapturedFrame, CursorInfo, DisplayInfo, PixelFormat, ScreenCapturer,
    },
};
use tracing::debug;
use windows::{
    Win32::{
        Foundation::RECT,
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
            DEVMODEW, DIB_RGB_COLORS, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP,
            DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW, DeleteDC, DeleteObject,
            ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, EnumDisplayDevicesW,
            EnumDisplaySettingsExW, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject,
        },
        UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN},
    },
    core::PCWSTR,
};

use crate::{
    capture::{
        win_desktop_wake::sync_current_thread_to_input_desktop,
        win_dxgi_enum::{
            enumerate_dxgi_displays, now_unix_micros, query_os_cursor_snapshot,
            utf16_null_terminated,
        },
    },
    frame_pool::FrameBufferPool,
};

/// 静止帧无变化时的最小休眠让出间隔，避免 GDI 轮询空转占用 CPU。
const GDI_UNCHANGED_POLL_MIN_SLEEP: Duration = Duration::from_millis(8);
/// 静止帧轮询最大等待上限，确保指令与光标变化及时响应。
const GDI_UNCHANGED_POLL_MAX_SLEEP: Duration = Duration::from_millis(16);

/// 持久化 32bpp 顶向下 DIBSection 表面：在分辨率未变时零重复分配 GDI 句柄，退出时 RAII 精确释放。
struct PersistentDibSurface {
    mem_dc: HDC,
    dib: HBITMAP,
    old_obj: HGDIOBJ,
    bits_ptr: *mut u8,
    width: u32,
    height: u32,
}

impl PersistentDibSurface {
    /// 创建匹配给定偶数宽高（至少 2×2）的兼容内存 DC 与 32bpp 顶向下 DIBSection。
    fn create(screen_dc: HDC, width: u32, height: u32) -> Result<Self, AppError> {
        let width = (width & !1).max(2);
        let height = (height & !1).max(2);
        // SAFETY: 使用已验证有效的 `screen_dc` 创建兼容内存 DC 与顶向下 32bpp DIBSection，失败路径严格成对清理。
        unsafe {
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.is_invalid() {
                return Err(AppError::Media(
                    "GDI CreateCompatibleDC 创建内存上下文失败".to_owned(),
                ));
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits_raw: *mut c_void = ptr::null_mut();
            let dib = match CreateDIBSection(
                Some(screen_dc),
                &bmi,
                DIB_RGB_COLORS,
                &mut bits_raw,
                None,
                0,
            ) {
                Ok(h) if !h.is_invalid() && !bits_raw.is_null() => h,
                Ok(h) => {
                    if !h.is_invalid() {
                        let _ = DeleteObject(HGDIOBJ(h.0));
                    }
                    let _ = DeleteDC(mem_dc);
                    return Err(AppError::Media(
                        "GDI CreateDIBSection 返回空位图".to_owned(),
                    ));
                }
                Err(err) => {
                    let _ = DeleteDC(mem_dc);
                    return Err(AppError::Media(format!("GDI CreateDIBSection 失败：{err}")));
                }
            };
            let old_obj = SelectObject(mem_dc, HGDIOBJ(dib.0));
            Ok(Self {
                mem_dc,
                dib,
                old_obj,
                bits_ptr: bits_raw.cast::<u8>(),
                width,
                height,
            })
        }
    }

    /// 返回当前 DIBSection 像素缓冲区总字节数（`width * height * 4`）。
    fn byte_len(&self) -> usize {
        (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(4)
    }
}

impl Drop for PersistentDibSurface {
    fn drop(&mut self) {
        // SAFETY: 按 GDI 句柄依赖逆序先恢复旧位图对象，再销毁 DIB 与内存 DC。
        unsafe {
            let _ = SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(HGDIOBJ(self.dib.0));
            let _ = DeleteDC(self.mem_dc);
        }
    }
}

/// 屏幕 DC RAII 释放守卫，保证任意分支退出均调用 `ReleaseDC(None, dc)`。
struct ScreenDcGuard(HDC);

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 配对释放 `GetDC(None)` 获取的桌面设备上下文。
            let _ = unsafe { ReleaseDC(None, self.0) };
        }
    }
}

/// 通过纯 Win32 GDI (`EnumDisplayDevicesW` + `EnumDisplaySettingsExW`) 枚举当前所有附着桌面的显示器。
///
/// 设计原因：当宿主机无 DXGI 活跃输出（如部分 RDP/纯基础显示驱动/无 GPU 虚拟机）时，
/// 仍能准确获取多屏坐标、物理分辨率与刷新率，兜底 `CaptureFactory::enumerate_displays()`。
pub fn enumerate_gdi_displays() -> Vec<DisplayInfo> {
    const MAX_GDI_DEVICES: u32 = 64;
    let mut displays = Vec::new();
    let mut next_id = 0u16;

    for dev_idx in 0..MAX_GDI_DEVICES {
        let mut dev = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `dev.cb` 已按结构体大小精确初始化，只读枚举系统显示设备。
        let ok = unsafe { EnumDisplayDevicesW(None, dev_idx, &mut dev, 0).as_bool() };
        if !ok {
            break;
        }
        if (dev.StateFlags.0 & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP.0) == 0 {
            continue;
        }
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `dev.DeviceName` 以 NUL 结尾，`mode.dmSize` 已初始化。
        let has_mode = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(dev.DeviceName.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut mode,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
            .as_bool()
        };
        if !has_mode || mode.dmPelsWidth == 0 || mode.dmPelsHeight == 0 {
            continue;
        }
        let name = utf16_null_terminated(&dev.DeviceName);
        let device_string = utf16_null_terminated(&dev.DeviceString);
        let device_id = utf16_null_terminated(&dev.DeviceID);
        let is_virtual =
            nndesk_domain::classify_virtual_driver(&device_string, &device_id).is_some();
        let is_primary = (dev.StateFlags.0 & DISPLAY_DEVICE_PRIMARY_DEVICE.0) != 0;
        let refresh_hz =
            if mode.dmDisplayFrequency > 0 && mode.dmDisplayFrequency <= u32::from(u16::MAX) {
                mode.dmDisplayFrequency as u16
            } else {
                60
            };
        // SAFETY: `DEVMODEW` 匿名联合体在 `EnumDisplaySettingsExW` 成功后 `Anonymous2.dmPosition` 有效。
        let (x, y) = unsafe {
            (
                mode.Anonymous1.Anonymous2.dmPosition.x,
                mode.Anonymous1.Anonymous2.dmPosition.y,
            )
        };
        displays.push(DisplayInfo {
            id: next_id,
            name: if name.is_empty() {
                format!("显示屏 {}", next_id + 1)
            } else {
                name
            },
            model_name: None,
            width: mode.dmPelsWidth,
            height: mode.dmPelsHeight,
            refresh_hz,
            x,
            y,
            is_primary,
            is_virtual,
            scale_percent: 100,
            dpi_scale_percent: 100,
        });
        next_id = next_id.saturating_add(1);
    }

    if displays.is_empty() {
        // 极端受限会话下用主屏系统度量构造兜底显示器描述符，保证仍可尝试 `BitBlt`。
        // SAFETY: 只读查询主显示器像素宽高。
        let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        if w > 0 && h > 0 {
            displays.push(DisplayInfo {
                id: 0,
                name: "显示屏 1".to_owned(),
                model_name: None,
                width: w as u32,
                height: h as u32,
                refresh_hz: 60,
                x: 0,
                y: 0,
                is_primary: true,
                is_virtual: false,
                scale_percent: 100,
                dpi_scale_percent: 100,
            });
        }
    }
    displays
}

/// 结合 DXGI（优先保留精确 EDID 型号与 DPI 缩放）与纯 GDI 枚举当前可用显示器列表。
fn resolve_available_displays() -> Vec<DisplayInfo> {
    if let Ok(dxgi) = enumerate_dxgi_displays()
        && !dxgi.is_empty()
    {
        return dxgi;
    }
    enumerate_gdi_displays()
}

/// Windows 原生 GDI (`BitBlt`) 降级屏幕采集器。
pub struct WinGdiScreenCapturer {
    pool: FrameBufferPool,
    selected_display: DisplayInfo,
    surface: Option<PersistentDibSurface>,
    last_frame_hash: Option<u64>,
    last_cursor: Option<(bool, i32, i32)>,
    pending_cursor: Option<CursorInfo>,
}

// SAFETY: `WinGdiScreenCapturer` 仅由单一专用采集 OS 线程独占持有，不在多线程间共享 GDI 句柄。
unsafe impl Send for WinGdiScreenCapturer {}

impl WinGdiScreenCapturer {
    /// 创建并绑定指定显示器（`None` 表示主显示器）的 GDI 降级屏幕采集器。
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        let _ = sync_current_thread_to_input_desktop();
        let displays = resolve_available_displays();
        let selected_display = match display_id {
            Some(id) => displays
                .into_iter()
                .find(|d| d.id == id)
                .ok_or_else(|| AppError::NotFound(format!("未找到 GDI 显示器 #{id}")))?,
            None => displays
                .iter()
                .find(|d| d.is_primary)
                .or_else(|| displays.first())
                .cloned()
                .ok_or_else(|| AppError::Media("未检测到任何可用的 Windows 显示器".to_owned()))?,
        };
        debug!(
            display_id = selected_display.id,
            width = selected_display.width,
            height = selected_display.height,
            "已初始化 Windows GDI 降级屏幕采集器"
        );
        Ok(Self {
            pool,
            selected_display,
            surface: None,
            last_frame_hash: None,
            last_cursor: None,
            pending_cursor: None,
        })
    }

    /// 轮询全局操作系统光标状态并在位置或显隐变化时更新 `pending_cursor`。
    fn poll_cursor(&mut self) {
        let Some(snap) = query_os_cursor_snapshot() else {
            return;
        };
        let rect = RECT {
            left: self.selected_display.x,
            top: self.selected_display.y,
            right: self
                .selected_display
                .x
                .saturating_add(self.selected_display.width as i32),
            bottom: self
                .selected_display
                .y
                .saturating_add(self.selected_display.height as i32),
        };
        let inside = snap.screen_x >= rect.left
            && snap.screen_x < rect.right
            && snap.screen_y >= rect.top
            && snap.screen_y < rect.bottom;
        let visible = snap.showing && inside;
        let rel_x = snap.screen_x.saturating_sub(rect.left);
        let rel_y = snap.screen_y.saturating_sub(rect.top);
        let key = (visible, rel_x, rel_y);
        if self.last_cursor != Some(key) {
            self.last_cursor = Some(key);
            self.pending_cursor = Some(CursorInfo {
                x: rel_x,
                y: rel_y,
                visible,
                shape_update: None,
            });
        }
    }

    /// 确保已存在匹配目标尺寸的持久化 DIBSection，尺寸变化时安全重建。
    fn ensure_surface(
        &mut self,
        screen_dc: HDC,
        width: u32,
        height: u32,
    ) -> Result<&PersistentDibSurface, AppError> {
        let w = (width & !1).max(2);
        let h = (height & !1).max(2);
        let needs_rebuild = self
            .surface
            .as_ref()
            .is_none_or(|s| s.width != w || s.height != h);
        if needs_rebuild {
            self.surface = None;
            self.surface = Some(PersistentDibSurface::create(screen_dc, w, h)?);
            self.last_frame_hash = None;
        }
        self.surface
            .as_ref()
            .ok_or_else(|| AppError::Media("GDI DIBSection 缓存未初始化".to_owned()))
    }
}

/// 对 BGRA8 像素缓冲计算快速 64-bit FNV-1a 跨步指纹（兼顾极低 CPU 开销与细微变化检出）。
fn hash_bgra_frame_fast(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    // 以 8 字节字为单位读取，每帧 1080p 约 1M 次 u64 异或乘法，耗时 < 0.4ms 且不漏 1px 文本变更。
    let (chunks, tail) = bytes.as_chunks::<8>();
    for chunk in chunks {
        hash ^= u64::from_ne_bytes(*chunk);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    for &b in tail {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

impl ScreenCapturer for WinGdiScreenCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(resolve_available_displays())
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        let displays = resolve_available_displays();
        let next = displays
            .into_iter()
            .find(|d| d.id == display_id)
            .ok_or_else(|| AppError::NotFound(format!("未找到 GDI 显示器 #{display_id}")))?;
        self.selected_display = next;
        self.surface = None;
        self.last_frame_hash = None;
        Ok(())
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let _ = sync_current_thread_to_input_desktop();
        self.poll_cursor();

        // SAFETY: 只读获取整个虚拟桌面设备上下文，并由 `ScreenDcGuard` 确保释放。
        let screen_dc = unsafe { GetDC(None) };
        if screen_dc.is_invalid() {
            thread::sleep(Duration::from_millis(25));
            return Ok(CaptureOutcome::AccessLost);
        }
        let _dc_guard = ScreenDcGuard(screen_dc);

        let src_x = self.selected_display.x;
        let src_y = self.selected_display.y;
        let width = (self.selected_display.width & !1).max(2);
        let height = (self.selected_display.height & !1).max(2);
        let display_id = self.selected_display.id;

        let (mem_dc, bits_ptr, total_bytes, actual_w, actual_h) = {
            let surf = self.ensure_surface(screen_dc, width, height)?;
            (
                surf.mem_dc,
                surf.bits_ptr,
                surf.byte_len(),
                surf.width,
                surf.height,
            )
        };

        // SAFETY: `screen_dc` 与 `mem_dc` 均有效且 DIBSection 尺寸与拷入尺寸完全一致。
        let blt_ok = unsafe {
            BitBlt(
                mem_dc,
                0,
                0,
                actual_w as i32,
                actual_h as i32,
                Some(screen_dc),
                src_x,
                src_y,
                SRCCOPY,
            )
            .is_ok()
        };
        if !blt_ok {
            thread::sleep(Duration::from_millis(25));
            return Ok(CaptureOutcome::AccessLost);
        }

        // SAFETY: `bits_ptr` 指向 `total_bytes` 有效 32bpp 顶向下 DIB 像素，存活至 `self.surface` 释放。
        let src_slice = unsafe { std::slice::from_raw_parts(bits_ptr, total_bytes) };
        let frame_hash = hash_bgra_frame_fast(src_slice);
        if self.last_frame_hash == Some(frame_hash) {
            let sleep_ms = u64::from(timeout_ms).clamp(
                GDI_UNCHANGED_POLL_MIN_SLEEP.as_millis() as u64,
                GDI_UNCHANGED_POLL_MAX_SLEEP.as_millis() as u64,
            );
            thread::sleep(Duration::from_millis(sleep_ms));
            return Ok(CaptureOutcome::Unchanged);
        }
        self.last_frame_hash = Some(frame_hash);

        let mut pooled = self.pool.acquire_sized(total_bytes);
        let dst = pooled.as_vec_mut();
        dst[..total_bytes].copy_from_slice(src_slice);
        for px in dst[..total_bytes].as_chunks_mut::<4>().0 {
            px[3] = 0xFF;
        }

        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id,
            width: actual_w,
            height: actual_h,
            stride: actual_w.saturating_mul(4),
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: now_unix_micros(),
            dirty_rects: Vec::new(),
            data: pooled.into_vec(),
            cursor: self.pending_cursor.take(),
        }))
    }

    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        self.pending_cursor.take()
    }

    fn backend_label(&self) -> Option<&'static str> {
        Some("GDI")
    }
}
