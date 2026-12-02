//! Windows 原生 `SendInput` 键鼠注入器：
//! 支持硬件扫描码 + `KEYEVENTF_EXTENDEDKEY` + UTF-16 Unicode 双通道键盘注入、
//! 多显示器虚拟桌面 `0..=65535` 精确绝对坐标映射、游戏相对鼠标 delta，以及彻底防卡键的修饰键全释放。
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
use nndesk_protocol::{KeyState, MouseButton, ReliableInputEvent};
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

use crate::input::{
    DesktopRect, HardwareScancode, VirtualDesktopBounds, decode_hardware_scancode,
    map_normalized_to_virtual_desktop,
};

/// 全部标准 Windows 修饰键扫描码集合（左右 Shift / Ctrl / Alt / Win），用于断开/失焦无遗漏全释放。
const ALL_MODIFIER_SCANCODES: [HardwareScancode; 8] = [
    HardwareScancode {
        code: 0x2A,
        extended: false,
    }, // LShift
    HardwareScancode {
        code: 0x36,
        extended: false,
    }, // RShift
    HardwareScancode {
        code: 0x1D,
        extended: false,
    }, // LCtrl
    HardwareScancode {
        code: 0x1D,
        extended: true,
    }, // RCtrl
    HardwareScancode {
        code: 0x38,
        extended: false,
    }, // LAlt
    HardwareScancode {
        code: 0x38,
        extended: true,
    }, // RAlt
    HardwareScancode {
        code: 0x5B,
        extended: true,
    }, // LWin
    HardwareScancode {
        code: 0x5C,
        extended: true,
    }, // RWin
];

/// Windows `SendInput` 键鼠注入器。
pub struct WinSendInputInjector {
    displays: HashMap<u16, DesktopRect>,
    primary_display_id: Option<u16>,
    pressed_keys: HashSet<HardwareScancode>,
}

impl WinSendInputInjector {
    /// 按初始显示器拓扑构造 `WinSendInputInjector`。
    pub fn new(displays: Vec<DisplayInfo>) -> Self {
        let mut injector = Self {
            displays: HashMap::new(),
            primary_display_id: None,
            pressed_keys: HashSet::new(),
        };
        injector.update_displays(displays);
        injector
    }

    /// 热更新显示器拓扑（切屏、DPI 变更或虚拟屏增删后即时生效）。
    pub fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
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
    fn resolve_display_rect(&self, display_id: u16, vdesk: VirtualDesktopBounds) -> DesktopRect {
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

    /// 通过 `SendInput` 注入单个硬件扫描码按键事件（自动携带 `KEYEVENTF_EXTENDEDKEY`）。
    fn send_scancode_key(&self, key: HardwareScancode, pressed: bool) -> Result<(), AppError> {
        let mut flags = KEYEVENTF_SCANCODE;
        if key.extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !pressed {
            flags |= KEYEVENTF_KEYUP;
        }
        let input = build_keyboard_input(VIRTUAL_KEY(0), key.code, flags);
        dispatch_inputs(&[input])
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

    /// 发送未分配的 0xFF 虚键轻击以抑制释放单独按住的 Win 键时弹出开始菜单。
    fn suppress_start_menu_mask(&self) {
        let mask_down = build_keyboard_input(VIRTUAL_KEY(0xFF), 0, KEYBD_EVENT_FLAGS(0));
        let mask_up = build_keyboard_input(VIRTUAL_KEY(0xFF), 0, KEYEVENTF_KEYUP);
        let _ = dispatch_inputs(&[mask_down, mask_up]);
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
                let Some(hw) = decode_hardware_scancode(*scancode, *hid_usage) else {
                    return Ok(());
                };
                let pressed = *state == KeyState::Pressed;
                if pressed {
                    self.pressed_keys.insert(hw);
                } else {
                    self.pressed_keys.remove(&hw);
                }
                self.send_scancode_key(hw, pressed)
            }
            ReliableInputEvent::UnicodeText { text } => self.send_unicode_text(text),
            ReliableInputEvent::MouseButton {
                button,
                state,
                display_id,
                pos,
            } => {
                if let Some(coord) = pos {
                    self.inject_mouse_move(*display_id, coord.x, coord.y)?;
                }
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
                dispatch_inputs(&[input])
            }
            ReliableInputEvent::MouseWheel {
                delta_x,
                delta_y,
                high_resolution,
            } => {
                let scale = if *high_resolution {
                    1i32
                } else {
                    WHEEL_DELTA as i32
                };
                let mut batch = Vec::with_capacity(2);
                if *delta_y != 0 {
                    let amount = i32::from(*delta_y).saturating_mul(scale);
                    batch.push(build_mouse_input(0, 0, amount as u32, MOUSEEVENTF_WHEEL));
                }
                if *delta_x != 0 {
                    let amount = i32::from(*delta_x).saturating_mul(scale);
                    batch.push(build_mouse_input(0, 0, amount as u32, MOUSEEVENTF_HWHEEL));
                }
                if !batch.is_empty() {
                    dispatch_inputs(&batch)?;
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
        let vdesk = query_virtual_desktop_bounds();
        let display_rect = self.resolve_display_rect(display_id, vdesk);
        let (dx, dy) = map_normalized_to_virtual_desktop(display_rect, vdesk, x_norm, y_norm);
        let input = build_mouse_input(
            dx,
            dy,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        );
        dispatch_inputs(&[input])
    }

    fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let input = build_mouse_input(i32::from(dx), i32::from(dy), 0, MOUSEEVENTF_MOVE);
        dispatch_inputs(&[input])
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        let held: Vec<HardwareScancode> = self.pressed_keys.drain().collect();
        let has_win = held
            .iter()
            .any(|k| k.extended && (k.code == 0x5B || k.code == 0x5C));
        if has_win {
            self.suppress_start_menu_mask();
        }

        // 先释放所有按住的非修饰普通键，再统一释放全部 8 个标准修饰键，彻底杜绝卡键。
        let mut batch = Vec::with_capacity(held.len() + ALL_MODIFIER_SCANCODES.len());
        for key in held {
            if !ALL_MODIFIER_SCANCODES.contains(&key) {
                let mut flags = KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP;
                if key.extended {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                batch.push(build_keyboard_input(VIRTUAL_KEY(0), key.code, flags));
            }
        }
        for modifier in ALL_MODIFIER_SCANCODES {
            let mut flags = KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP;
            if modifier.extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            batch.push(build_keyboard_input(VIRTUAL_KEY(0), modifier.code, flags));
        }
        dispatch_inputs(&batch)
    }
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

/// 批量提交 `SendInput` 事件数组，若被 UIPI（安全桌面/提权窗口）拦截则返回显式权限错误。
fn dispatch_inputs(inputs: &[INPUT]) -> Result<(), AppError> {
    if inputs.is_empty() {
        return Ok(());
    }
    // SAFETY: `inputs` 为有效连续切片，结构体大小精确匹配 `size_of::<INPUT>()`。
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err(AppError::PermissionDenied(
            "SendInput 被系统 UIPI 拦截（可能处于 UAC 安全桌面或管理员提权窗口）".to_owned(),
        ));
    }
    Ok(())
}
