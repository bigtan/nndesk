//! Windows 原生 `SendInput` 键鼠注入器：
//! 支持 USB HID 0x07 优先映射（`Pause/Break` 走 `VK_PAUSE` 避免与 `NumLock` 混淆）+ Set-1 扫描码兜底 + UTF-16 Unicode 双通道键盘注入、
//! 120×120 滚轮微步/离散格契约对齐、多显示器虚拟桌面 `0..=65535` 绝对坐标与拓扑热更新，以及防弹出开始菜单的修饰键全释放。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    mem::size_of,
};

use nndesk_application::{
    AppError,
    ports::media::{DisplayInfo, InputInjector},
};
use nndesk_protocol::{
    KeyState, MouseButton, ReliableInputEvent,
    hid::{hid_to_win_scancode, usage as hid_usage},
};
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
        MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
        MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
        MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
    },
    WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, WHEEL_DELTA, XBUTTON1, XBUTTON2,
    },
};

use crate::input::{DesktopRect, VirtualDesktopBounds, map_normalized_to_virtual_desktop};

#[path = "win_sendinput_uipi.rs"]
mod uipi;

pub use uipi::{
    SECURITY_MANDATORY_HIGH_RID, SECURITY_MANDATORY_LOW_RID, SECURITY_MANDATORY_MEDIUM_RID,
    SECURITY_MANDATORY_SYSTEM_RID, SECURITY_MANDATORY_UNTRUSTED_RID, TargetPrivilegeProbe,
    WinProcessPrivilege, current_process_privilege, is_uipi_target_blocked,
};
use uipi::{UIPI_PERMISSION_DENIED_MSG, UipiTargetProbe};

/// Win32 `VK_PAUSE` 虚拟键码：用于替代无单字节 Set-1 扫描码的 `Pause/Break`，避免被系统误判为 `NumLock (0x45)`。
pub const VK_PAUSE_CODE: u16 = 0x13;
/// Win32 `VK_LWIN` / `VK_RWIN` 虚拟键码。
const VK_LWIN_CODE: u16 = 0x5B;
const VK_RWIN_CODE: u16 = 0x5C;
/// Win32 未分配无害虚拟键码（`0xFF`），用于在释放 Win 键前轻击以抑制 Windows 开始菜单弹出。
pub const VK_START_MENU_SUPPRESS_MASK: u16 = 0xFF;

/// 解析后的 Windows 物理键注入目标：常规键走硬件扫描码，`Pause/Break` 等特殊键走虚拟键码兜底。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ResolvedWinKey {
    /// PS/2 Set-1 硬件扫描码（`KEYEVENTF_SCANCODE`，按需附加 `KEYEVENTF_EXTENDEDKEY`）。
    Scancode { code: u16, extended: bool },
    /// Win32 虚拟键码（不置 `KEYEVENTF_SCANCODE`，用于 `VK_PAUSE` 或无稳定单字节扫描码的特殊键）。
    VirtualKey { vk: u16, extended: bool },
}

impl ResolvedWinKey {
    /// 判断该键是否为左右 Windows 徽标键（用于 `release_all_modifiers` 决定是否注入开始菜单抑制掩码）。
    pub const fn is_win_key(self) -> bool {
        matches!(
            self,
            Self::Scancode {
                code: 0x5B | 0x5C,
                extended: true
            } | Self::VirtualKey {
                vk: VK_LWIN_CODE | VK_RWIN_CODE,
                ..
            }
        )
    }
}

/// 单条待下发至 `SendInput` 的键盘动作描述（便于外部回归测试直接校验释放顺序与掩码注入）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WinKeyAction {
    pub key: ResolvedWinKey,
    pub pressed: bool,
}

/// 全部标准 Windows 修饰键集合（左右 Shift / Ctrl / Alt / Win），用于断开/失焦无遗漏全释放。
const ALL_MODIFIER_KEYS: [ResolvedWinKey; 8] = [
    ResolvedWinKey::Scancode {
        code: 0x2A,
        extended: false,
    }, // LShift
    ResolvedWinKey::Scancode {
        code: 0x36,
        extended: false,
    }, // RShift
    ResolvedWinKey::Scancode {
        code: 0x1D,
        extended: false,
    }, // LCtrl
    ResolvedWinKey::Scancode {
        code: 0x1D,
        extended: true,
    }, // RCtrl
    ResolvedWinKey::Scancode {
        code: 0x38,
        extended: false,
    }, // LAlt
    ResolvedWinKey::Scancode {
        code: 0x38,
        extended: true,
    }, // RAlt
    ResolvedWinKey::Scancode {
        code: 0x5B,
        extended: true,
    }, // LWin
    ResolvedWinKey::Scancode {
        code: 0x5C,
        extended: true,
    }, // RWin
];

/// 按滚轮协议契约计算 Win32 `MOUSEINPUT.mouseData` 有符号滚动量：
/// - `high_resolution == false`：`delta` 为离散滚轮格数（`±1`），乘以标准 `WHEEL_DELTA (120)`；
/// - `high_resolution == true`：`delta` 已为 `1/120` 精细微步值，直接透传，根治 120×120 倍率错误。
pub fn compute_wheel_mouse_data(delta: i16, high_resolution: bool) -> i32 {
    let scale = if high_resolution {
        1i32
    } else {
        WHEEL_DELTA as i32
    };
    i32::from(delta).saturating_mul(scale)
}

/// 优先经 `nndesk_protocol::hid::hid_to_win_scancode` 解析 Windows 注入键位，缺失或未收录时回退到 `scancode`。
///
/// 特殊约束：
/// - `Pause/Break`（HID `0x48` 或历史 `0xE11D`/`0xE145`）在 PS/2 Set-1 中为三字节序列，
///   单字节 `0x45` 会被 `SendInput` 误判为 `NumLock`，因此强制路由至 `VK_PAUSE (0x13)` 虚拟键注入。
pub fn resolve_win_key(scancode: u32, hid_usage_opt: Option<u16>) -> Option<ResolvedWinKey> {
    if let Some(hid) = hid_usage_opt.filter(|usage| *usage != 0)
        && let Some(win_sc) = hid_to_win_scancode(hid)
    {
        if hid == hid_usage::PAUSE {
            return Some(ResolvedWinKey::VirtualKey {
                vk: win_sc.vk_fallback.unwrap_or(VK_PAUSE_CODE),
                extended: false,
            });
        }
        if win_sc.code == 0 {
            return win_sc.vk_fallback.map(|vk| ResolvedWinKey::VirtualKey {
                vk,
                extended: win_sc.extended,
            });
        }
        return Some(ResolvedWinKey::Scancode {
            code: win_sc.code,
            extended: win_sc.extended,
        });
    }

    if scancode != 0 {
        let prefix = (scancode >> 8) & 0xFF;
        let low = (scancode & 0xFF) as u16;
        if prefix == 0xE1 && (low == 0x1D || low == 0x45) {
            return Some(ResolvedWinKey::VirtualKey {
                vk: VK_PAUSE_CODE,
                extended: false,
            });
        }
        if low != 0 {
            let extended = prefix == 0xE0 || prefix == 0xE1 || (scancode & 0x0100_0000) != 0;
            return Some(ResolvedWinKey::Scancode {
                code: low,
                extended,
            });
        }
    }
    None
}

/// 生成 `release_all_modifiers` 的确定性键位释放计划：
/// 1. 若检测到 `LWin` / `RWin` 处于按下态，先注入无害 `VK=0xFF`（Down + Up）抑制开始菜单弹出；
/// 2. 先释放所有已按下的非修饰普通键，防止快捷键状态残留；
/// 3. 最后统一释放全部 8 个标准左右修饰键，彻底杜绝卡键。
pub fn plan_release_all_modifiers(held: &[ResolvedWinKey]) -> Vec<WinKeyAction> {
    let has_win = held.iter().any(|key| key.is_win_key());
    let mut plan = Vec::with_capacity(held.len() + ALL_MODIFIER_KEYS.len() + 2);
    if has_win {
        let mask = ResolvedWinKey::VirtualKey {
            vk: VK_START_MENU_SUPPRESS_MASK,
            extended: false,
        };
        plan.push(WinKeyAction {
            key: mask,
            pressed: true,
        });
        plan.push(WinKeyAction {
            key: mask,
            pressed: false,
        });
    }
    for &key in held {
        if !ALL_MODIFIER_KEYS.contains(&key) {
            plan.push(WinKeyAction {
                key,
                pressed: false,
            });
        }
    }
    for modifier in ALL_MODIFIER_KEYS {
        plan.push(WinKeyAction {
            key: modifier,
            pressed: false,
        });
    }
    plan
}

/// Windows `SendInput` 键鼠注入器。
pub struct WinSendInputInjector {
    displays: HashMap<u16, DesktopRect>,
    primary_display_id: Option<u16>,
    pressed_keys: HashSet<ResolvedWinKey>,
    uipi_probe: UipiTargetProbe,
}

impl WinSendInputInjector {
    /// 按初始显示器拓扑构造 `WinSendInputInjector`。
    pub fn new(displays: Vec<DisplayInfo>) -> Self {
        let mut injector = Self {
            displays: HashMap::new(),
            primary_display_id: None,
            pressed_keys: HashSet::new(),
            uipi_probe: UipiTargetProbe::default(),
        };
        injector.apply_display_topology(displays);
        injector
    }

    /// 热更新显示器拓扑（切屏、DPI 变更或虚拟屏增删后即时生效）。
    pub fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.apply_display_topology(displays);
    }

    /// 查询已缓存的指定显示器矩形，供单测验证 `InputInjector::update_displays` 拓扑热更新生效。
    pub fn display_rect(&self, display_id: u16) -> Option<DesktopRect> {
        self.displays.get(&display_id).copied()
    }

    /// 返回当前解析出的主显示器编号。
    pub fn primary_display_id(&self) -> Option<u16> {
        self.primary_display_id
    }

    /// 内部刷新显示器映射表与主屏编号；若拓扑未显式标记主屏则取最小 `display_id` 兜底。
    fn apply_display_topology(&mut self, displays: Vec<DisplayInfo>) {
        self.displays.clear();
        self.primary_display_id = None;
        for info in displays {
            if info.is_primary {
                self.primary_display_id = Some(info.id);
            }
            self.displays
                .insert(info.id, DesktopRect::from_display(&info));
        }
        if self.primary_display_id.is_none() {
            self.primary_display_id = self.displays.keys().copied().min();
        }
    }

    /// 解析目标显示器桌面矩形，未命中时优雅回退到主显示器或当前虚拟桌面全屏矩形。
    pub fn resolve_display_rect(
        &self,
        display_id: u16,
        vdesk: VirtualDesktopBounds,
    ) -> DesktopRect {
        if let Some(rect) = self.displays.get(&display_id) {
            return *rect;
        }
        if let Some(primary) = self
            .primary_display_id
            .and_then(|id| self.displays.get(&id))
        {
            return *primary;
        }
        DesktopRect {
            left: vdesk.left,
            top: vdesk.top,
            width: vdesk.width,
            height: vdesk.height,
        }
    }

    /// 通过 `SendInput` 注入单个解析后的键位事件（自动区分硬件扫描码与虚拟键码路径）。
    fn send_resolved_key(&self, key: ResolvedWinKey, pressed: bool) -> Result<(), AppError> {
        let input = win_key_action_to_input(WinKeyAction { key, pressed });
        dispatch_inputs(&[input])
    }

    /// 仅执行绝对鼠标移动 `SendInput` 并返回目标虚拟桌面像素坐标，供按键与移动路径复用。
    fn dispatch_mouse_move_raw(
        &self,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> Result<(i32, i32), AppError> {
        let vdesk = query_virtual_desktop_bounds();
        let display_rect = self.resolve_display_rect(display_id, vdesk);
        let (dx, dy) = map_normalized_to_virtual_desktop(display_rect, vdesk, x_norm, y_norm);
        let input = build_mouse_input(
            dx,
            dy,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        );
        dispatch_inputs(&[input])?;
        Ok(map_normalized_to_screen_pixel(display_rect, x_norm, y_norm))
    }

    /// 通过 `KEYEVENTF_UNICODE` 注入任意 UTF-8 字符串（精确拆分 UTF-16 码元以支持中文与 Emoji 代理对）。
    fn send_unicode_text(&self, text: &str) -> Result<(), AppError> {
        if text.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(text.len() * 2);
        for unit in text.encode_utf16() {
            batch.push(build_keyboard_input(
                VIRTUAL_KEY(0),
                unit,
                KEYEVENTF_UNICODE,
            ));
            batch.push(build_keyboard_input(
                VIRTUAL_KEY(0),
                unit,
                KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
            ));
        }
        dispatch_inputs(&batch)
    }
}

impl InputInjector for WinSendInputInjector {
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        match event {
            ReliableInputEvent::Key {
                scancode,
                hid_usage,
                state,
                ..
            } => {
                let Some(resolved) = resolve_win_key(*scancode, *hid_usage) else {
                    return Ok(());
                };
                let pressed = *state == KeyState::Pressed;
                if pressed {
                    self.pressed_keys.insert(resolved);
                } else {
                    self.pressed_keys.remove(&resolved);
                }
                self.send_resolved_key(resolved, pressed)?;
                self.uipi_probe.check_foreground()
            }
            ReliableInputEvent::UnicodeText { text } => {
                self.send_unicode_text(text)?;
                if text.is_empty() {
                    Ok(())
                } else {
                    self.uipi_probe.check_foreground()
                }
            }
            ReliableInputEvent::MouseButton {
                button,
                state,
                display_id,
                pos,
            } => {
                let target_screen_pt = if let Some(coord) = pos {
                    Some(self.dispatch_mouse_move_raw(*display_id, coord.x, coord.y)?)
                } else {
                    None
                };
                let pressed = *state == KeyState::Pressed;
                let (flags, mouse_data) = match button {
                    MouseButton::Left => (
                        if pressed {
                            MOUSEEVENTF_LEFTDOWN
                        } else {
                            MOUSEEVENTF_LEFTUP
                        },
                        0,
                    ),
                    MouseButton::Right => (
                        if pressed {
                            MOUSEEVENTF_RIGHTDOWN
                        } else {
                            MOUSEEVENTF_RIGHTUP
                        },
                        0,
                    ),
                    MouseButton::Middle => (
                        if pressed {
                            MOUSEEVENTF_MIDDLEDOWN
                        } else {
                            MOUSEEVENTF_MIDDLEUP
                        },
                        0,
                    ),
                    MouseButton::Back => (
                        if pressed {
                            MOUSEEVENTF_XDOWN
                        } else {
                            MOUSEEVENTF_XUP
                        },
                        u32::from(XBUTTON1),
                    ),
                    MouseButton::Forward => (
                        if pressed {
                            MOUSEEVENTF_XDOWN
                        } else {
                            MOUSEEVENTF_XUP
                        },
                        u32::from(XBUTTON2),
                    ),
                };
                let input = build_mouse_input(0, 0, mouse_data, flags);
                dispatch_inputs(&[input])?;
                match target_screen_pt {
                    Some((sx, sy)) => self.uipi_probe.check_point(sx, sy),
                    None => self.uipi_probe.check_cursor_point(),
                }
            }
            ReliableInputEvent::MouseWheel {
                delta_x,
                delta_y,
                high_resolution,
            } => {
                let mut batch = Vec::with_capacity(2);
                if *delta_y != 0 {
                    let amount = compute_wheel_mouse_data(*delta_y, *high_resolution);
                    batch.push(build_mouse_input(0, 0, amount as u32, MOUSEEVENTF_WHEEL));
                }
                if *delta_x != 0 {
                    let amount = compute_wheel_mouse_data(*delta_x, *high_resolution);
                    batch.push(build_mouse_input(0, 0, amount as u32, MOUSEEVENTF_HWHEEL));
                }
                if !batch.is_empty() {
                    dispatch_inputs(&batch)?;
                    self.uipi_probe.check_cursor_point()?;
                }
                Ok(())
            }
            ReliableInputEvent::ReleaseAllModifiers => self.release_all_modifiers(),
        }
    }

    fn inject_mouse_move(
        &mut self,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> Result<(), AppError> {
        let (screen_x, screen_y) = self.dispatch_mouse_move_raw(display_id, x_norm, y_norm)?;
        self.uipi_probe.check_point(screen_x, screen_y)
    }

    fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let input = build_mouse_input(i32::from(dx), i32::from(dy), 0, MOUSEEVENTF_MOVE);
        dispatch_inputs(&[input])?;
        self.uipi_probe.check_foreground()
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.apply_display_topology(displays);
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        let held: Vec<ResolvedWinKey> = self.pressed_keys.drain().collect();
        let plan = plan_release_all_modifiers(&held);
        let batch: Vec<INPUT> = plan.into_iter().map(win_key_action_to_input).collect();
        dispatch_inputs(&batch)
    }
}

/// 将单条 `WinKeyAction` 编码为 Win32 `INPUT` 结构体（统一扫描码与虚拟键码标志装配）。
fn win_key_action_to_input(action: WinKeyAction) -> INPUT {
    match action.key {
        ResolvedWinKey::Scancode { code, extended } => {
            let mut flags = KEYEVENTF_SCANCODE;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !action.pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            build_keyboard_input(VIRTUAL_KEY(0), code, flags)
        }
        ResolvedWinKey::VirtualKey { vk, extended } => {
            let mut flags = KEYBD_EVENT_FLAGS(0);
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !action.pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            build_keyboard_input(VIRTUAL_KEY(vk), 0, flags)
        }
    }
}

/// 将指定显示器内的归一化坐标（`0..=65535`）换算为 Windows 虚拟桌面整数像素坐标，供 `WindowFromPoint` 定位目标窗口。
fn map_normalized_to_screen_pixel(display: DesktopRect, x_norm: u16, y_norm: u16) -> (i32, i32) {
    let px = display.left
        + ((u64::from(x_norm) * u64::from(display.width.saturating_sub(1)) + 32_767)
            / u64::from(u16::MAX)) as i32;
    let py = display.top
        + ((u64::from(y_norm) * u64::from(display.height.saturating_sub(1)) + 32_767)
            / u64::from(u16::MAX)) as i32;
    (px, py)
}

/// 读取当前 Windows 多显示器虚拟桌面边界。
fn query_virtual_desktop_bounds() -> VirtualDesktopBounds {
    // SAFETY: `GetSystemMetrics` 为线程安全的只读 Win32 API。
    unsafe {
        VirtualDesktopBounds {
            left: GetSystemMetrics(SM_XVIRTUALSCREEN),
            top: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32,
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32,
        }
    }
}

/// 构造单个 Win32 键盘 `INPUT` 结构。
fn build_keyboard_input(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// 构造单个 Win32 鼠标 `INPUT` 结构。
fn build_mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// 尝试将当前执行 `SendInput` 的 OS 线程动态绑定到当前活动输入桌面（`OpenInputDesktop` + `SetThreadDesktop`）：
/// 解决 Tokio 多线程运行时工作线程未附着到最新输入桌面（如切过 UAC / 锁屏 / 特殊桌面）时 `SendInput` 返回 0 的问题；
/// 仅在 `SendInput` 首次失败路径按需触发，正常注入路径零额外系统调用开销。
fn sync_current_thread_to_input_desktop() -> bool {
    const GENERIC_ALL_ACCESS: u32 = 0x1000_0000;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> isize;
        fn SetThreadDesktop(h_desktop: isize) -> i32;
        fn CloseDesktop(h_desktop: isize) -> i32;
    }

    // SAFETY: 打开当前活动输入桌面句柄并在同步后立即配对关闭，不泄漏内核对象。
    unsafe {
        let hdesk = OpenInputDesktop(0, 0, GENERIC_ALL_ACCESS);
        if hdesk == 0 {
            return false;
        }
        let attached = SetThreadDesktop(hdesk) != 0;
        let _ = CloseDesktop(hdesk);
        attached
    }
}

/// 批量提交 `SendInput` 事件数组：若首次返回 `0`，先同步当前线程至活动输入桌面并重试一次；
/// 重试仍被拦截则明确返回 UIPI 权限不足错误，供上层向主控端展示提权引导而非静默吞错。
fn dispatch_inputs(inputs: &[INPUT]) -> Result<(), AppError> {
    if inputs.is_empty() {
        return Ok(());
    }
    // SAFETY: `inputs` 为有效连续切片，结构体大小精确匹配 `size_of::<INPUT>()`。
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent > 0 {
        return Ok(());
    }
    if sync_current_thread_to_input_desktop() {
        // SAFETY: 线程桌面同步完成后重试同一批输入事件。
        let retry_sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
        if retry_sent > 0 {
            return Ok(());
        }
    }
    Err(AppError::PermissionDenied(
        UIPI_PERMISSION_DENIED_MSG.to_owned(),
    ))
}
