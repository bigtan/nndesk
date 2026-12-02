//! 远程桌面键鼠捕获与快捷键拦截桥接：`NndeskRemoteCaptured` 作用域、本地保留组合键、
//! XT Set 1 扫描码映射、观看模式屏蔽与失焦自动 `ReleaseAllModifiers` 防卡键。
//!
//! @author kongweiguang

use std::collections::{HashMap, HashSet};

use gpui_kit::{Keystroke, Modifiers, MouseButton as GpuiMouseButton, NavigationDirection};
use nndesk_application::{
    KeyState, ModifierFlags, MouseButton as ProtocolMouseButton, NormalizedCoord,
    ReliableInputEvent,
};
use nndesk_domain::AccessMode;

/// 会话画布获焦且处于完全控制态时的 GPUI 按键上下文标识符（严格对齐 `design.md` §5）。
pub const LOCAL_CAPTURE_KEY_CONTEXT: &str = "NndeskRemoteCaptured";

/// 最高优先级本地保留组合键动作，命中后绝不向远端透传按键并强制先释放已按下修饰键。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum LocalShortcutAction {
    /// `Ctrl+Alt+F`：切换独占全屏。
    ToggleFullscreen,
    /// `Ctrl+Alt+←`：切换上一个远端显示器。
    PrevDisplay,
    /// `Ctrl+Alt+→`：切换下一个远端显示器。
    NextDisplay,
    /// `Ctrl+Alt+M`：打开或关闭控制中心弹出菜单。
    ToggleControlCenter,
    /// `Ctrl+Alt+G`：切换桌面本地光标与游戏相对锁鼠模式。
    ToggleCursorMode,
    /// `Ctrl+Alt+H`：显隐右下角性能监控浮窗 (HUD)。
    ToggleTelemetryHud,
    /// `Ctrl+Alt+End` / `Ctrl+Alt+Break`：向远端安全发送 `Ctrl+Alt+Del`。
    SendCtrlAltDel,
}

/// 按键决策结果：区分本地拦截（带防卡键释放）、远端可靠输入或忽略（如观看模式）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KeyDispatchOutcome {
    /// 命中本地保留组合键；`pre_events` 包含在执行本地动作前必须发往远端的防卡键事件。
    LocalShortcut {
        action: LocalShortcutAction,
        pre_events: Vec<ReliableInputEvent>,
    },
    /// 允许透传到远端的可靠键盘事件序列。
    RemoteEvents(Vec<ReliableInputEvent>),
    /// 观看模式、未映射按键或无需处理的事件，静默忽略。
    Ignored,
}

/// 纯状态输入桥接器：追踪已按下的键与修饰键状态，保证失焦、断线或切快捷键时彻底释放修饰键。
#[derive(Clone, Debug, Default)]
pub struct InputBridge {
    capturing: bool,
    modifiers: Modifiers,
    pressed_keys: HashMap<String, u32>,
    pressed_mouse_buttons: HashSet<ProtocolMouseButton>,
    last_pointer: Option<NormalizedCoord>,
    last_window_cursor: Option<(f32, f32)>,
}

impl InputBridge {
    /// 创建处于未捕获初始态的输入桥接器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置当前是否处于远端键鼠捕获状态。
    pub fn set_capturing(&mut self, capturing: bool) {
        self.capturing = capturing;
    }

    /// 返回当前是否正在捕获远端键鼠输入。
    pub const fn is_capturing(&self) -> bool {
        self.capturing
    }

    /// 返回当前已记录的本地修饰键状态。
    pub const fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    /// 返回当前仍被追踪为按下状态的远端普通键数量，用于验证非推流态及失焦后零幽灵按键。
    pub fn tracked_key_count(&self) -> usize {
        self.pressed_keys.len()
    }

    /// 返回最近一次有效的画布归一化指针位置。
    pub const fn last_pointer(&self) -> Option<NormalizedCoord> {
        self.last_pointer
    }

    /// 识别严格 `Ctrl+Alt+<Key>` 本地保留组合键；存在 `Shift`/`Meta`/`Fn` 额外修饰键时不误拦。
    pub fn match_local_shortcut(keystroke: &Keystroke) -> Option<LocalShortcutAction> {
        let m = keystroke.modifiers;
        if !(m.control && m.alt && !m.shift && !m.platform && !m.function) {
            return None;
        }
        let key = keystroke.key.to_ascii_lowercase();
        match key.as_str() {
            "f" => Some(LocalShortcutAction::ToggleFullscreen),
            "left" | "arrowleft" => Some(LocalShortcutAction::PrevDisplay),
            "right" | "arrowright" => Some(LocalShortcutAction::NextDisplay),
            "m" => Some(LocalShortcutAction::ToggleControlCenter),
            "g" => Some(LocalShortcutAction::ToggleCursorMode),
            "h" => Some(LocalShortcutAction::ToggleTelemetryHud),
            "end" | "break" | "pause" => Some(LocalShortcutAction::SendCtrlAltDel),
            _ => None,
        }
    }

    /// 处理按键按下事件：最高优先级检查本地保留组合键；非推流或观看模式绝不污染 `pressed_keys`。
    pub fn on_key_down(
        &mut self,
        keystroke: &Keystroke,
        access_mode: AccessMode,
        streaming: bool,
        prefer_character_input: bool,
    ) -> KeyDispatchOutcome {
        if let Some(action) = Self::match_local_shortcut(keystroke) {
            let pre_events = if streaming && access_mode == AccessMode::FullControl {
                self.release_all_for_guard()
            } else {
                self.pressed_keys.clear();
                self.modifiers = Modifiers::none();
                Vec::new()
            };
            return KeyDispatchOutcome::LocalShortcut { action, pre_events };
        }

        if !streaming || access_mode == AccessMode::ViewOnly {
            return KeyDispatchOutcome::Ignored;
        }

        if prefer_character_input
            && let Some(text) = keystroke.key_char.as_deref()
            && !text.is_empty()
        {
            return KeyDispatchOutcome::RemoteEvents(vec![ReliableInputEvent::UnicodeText {
                text: text.to_owned(),
            }]);
        }

        let Some(scancode) = key_name_to_scancode(&keystroke.key) else {
            return KeyDispatchOutcome::Ignored;
        };
        let normalized_key = keystroke.key.to_ascii_lowercase();
        self.pressed_keys.insert(normalized_key, scancode);
        KeyDispatchOutcome::RemoteEvents(vec![ReliableInputEvent::Key {
            scancode,
            hid_usage: None,
            state: KeyState::Pressed,
            modifiers: to_modifier_flags(keystroke.modifiers),
        }])
    }

    /// 处理按键抬起事件；观看模式下直接忽略，确保只释放曾经发往远端的按键。
    pub fn on_key_up(
        &mut self,
        keystroke: &Keystroke,
        access_mode: AccessMode,
    ) -> Option<ReliableInputEvent> {
        let normalized_key = keystroke.key.to_ascii_lowercase();
        let scancode = self.pressed_keys.remove(&normalized_key)?;
        if access_mode == AccessMode::ViewOnly {
            return None;
        }
        Some(ReliableInputEvent::Key {
            scancode,
            hid_usage: None,
            state: KeyState::Released,
            modifiers: to_modifier_flags(keystroke.modifiers),
        })
    }

    /// 按修饰键位图差分输出释放与按下序列（先释放后按下），观看模式仅同步本地快照不发送事件。
    pub fn on_modifiers_changed(
        &mut self,
        next: Modifiers,
        access_mode: AccessMode,
    ) -> Vec<ReliableInputEvent> {
        let old = self.modifiers;
        self.modifiers = next;
        if access_mode == AccessMode::ViewOnly {
            return Vec::new();
        }
        let flags = to_modifier_flags(next);
        let pairs = [
            (old.control, next.control, 0x001Du32),
            (old.alt, next.alt, 0x0038u32),
            (old.shift, next.shift, 0x002Au32),
            (old.platform, next.platform, 0xE05Bu32),
        ];
        let mut events = Vec::new();
        for &(was, is, scancode) in pairs.iter().rev() {
            if was && !is {
                events.push(ReliableInputEvent::Key {
                    scancode,
                    hid_usage: None,
                    state: KeyState::Released,
                    modifiers: flags,
                });
            }
        }
        for &(was, is, scancode) in &pairs {
            if !was && is {
                events.push(ReliableInputEvent::Key {
                    scancode,
                    hid_usage: None,
                    state: KeyState::Pressed,
                    modifiers: flags,
                });
            }
        }
        events
    }

    /// 处理归一化鼠标移动；观看模式静默屏蔽，正常模式下记录最新有效指针。
    pub fn on_mouse_move(
        &mut self,
        coord: NormalizedCoord,
        access_mode: AccessMode,
    ) -> Option<NormalizedCoord> {
        self.last_pointer = Some(coord);
        if access_mode == AccessMode::ViewOnly {
            return None;
        }
        Some(coord)
    }

    /// 重置游戏相对锁鼠模式锚点，避免切换模式、失焦或重连后的首帧位移跳变。
    pub fn reset_relative_anchor(&mut self) {
        self.last_window_cursor = None;
    }

    /// 计算游戏相对锁鼠模式的相对鼠标位移动量 `(dx, dy)`；观看模式屏蔽，首个采样仅建立锚点不跳变。
    pub fn on_relative_mouse_move(
        &mut self,
        x: f32,
        y: f32,
        access_mode: AccessMode,
    ) -> Option<(i16, i16)> {
        if access_mode == AccessMode::ViewOnly || !x.is_finite() || !y.is_finite() {
            return None;
        }
        let Some((prev_x, prev_y)) = self.last_window_cursor else {
            self.last_window_cursor = Some((x, y));
            return None;
        };
        self.last_window_cursor = Some((x, y));
        let dx = (x - prev_x)
            .round()
            .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        let dy = (y - prev_y)
            .round()
            .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        if dx == 0 && dy == 0 {
            return None;
        }
        Some((dx, dy))
    }

    /// 处理鼠标按键事件；仅释放曾经在远端画布按下的按钮，避免画布外（如顶栏按钮）点击触发幽灵抬起或吞掉 UI 事件。
    pub fn on_mouse_button(
        &mut self,
        button: GpuiMouseButton,
        state: KeyState,
        display_id: u16,
        coord: Option<NormalizedCoord>,
        access_mode: AccessMode,
    ) -> Option<ReliableInputEvent> {
        if let Some(pos) = coord {
            self.last_pointer = Some(pos);
        }
        let proto_button = map_mouse_button(button);
        if access_mode == AccessMode::ViewOnly {
            if state == KeyState::Released {
                self.pressed_mouse_buttons.remove(&proto_button);
            }
            return None;
        }
        let effective_pos = match state {
            KeyState::Pressed => {
                let pos = coord?;
                self.pressed_mouse_buttons.insert(proto_button);
                pos
            }
            KeyState::Released => {
                if !self.pressed_mouse_buttons.remove(&proto_button) {
                    return None;
                }
                coord.or(self.last_pointer)?
            }
        };
        Some(ReliableInputEvent::MouseButton {
            button: proto_button,
            state,
            display_id,
            pos: Some(effective_pos),
        })
    }

    /// 窗口失焦、弹出本地菜单、进入断线/重连或代次变化时调用：逐个释放未抬起键并附加 `ReleaseAllModifiers`。
    pub fn on_focus_lost(&mut self, access_mode: AccessMode) -> Vec<ReliableInputEvent> {
        self.capturing = false;
        self.last_window_cursor = None;
        self.pressed_mouse_buttons.clear();
        if access_mode == AccessMode::ViewOnly {
            self.pressed_keys.clear();
            self.modifiers = Modifiers::none();
            return Vec::new();
        }
        self.release_all_for_guard()
    }

    /// 构造释放全部已按下普通键 + `ReleaseAllModifiers` 的事件序列并清空本地跟踪态。
    fn release_all_for_guard(&mut self) -> Vec<ReliableInputEvent> {
        let mut events = Vec::with_capacity(self.pressed_keys.len() + 1);
        for (_, scancode) in self.pressed_keys.drain() {
            events.push(ReliableInputEvent::Key {
                scancode,
                hid_usage: None,
                state: KeyState::Released,
                modifiers: ModifierFlags::default(),
            });
        }
        self.modifiers = Modifiers::none();
        events.push(ReliableInputEvent::ReleaseAllModifiers);
        events
    }
}

/// 将 GPUI `Modifiers` 转换为协议层 `ModifierFlags` 位图。
pub fn to_modifier_flags(modifiers: Modifiers) -> ModifierFlags {
    let mut flags = ModifierFlags::default();
    if modifiers.shift {
        flags = flags.with(ModifierFlags::SHIFT);
    }
    if modifiers.control {
        flags = flags.with(ModifierFlags::CTRL);
    }
    if modifiers.alt {
        flags = flags.with(ModifierFlags::ALT);
    }
    if modifiers.platform {
        flags = flags.with(ModifierFlags::META);
    }
    flags
}

/// 将 GPUI 鼠标按钮（含前进/后退侧键）映射到协议层 `MouseButton`。
pub const fn map_mouse_button(button: GpuiMouseButton) -> ProtocolMouseButton {
    match button {
        GpuiMouseButton::Left => ProtocolMouseButton::Left,
        GpuiMouseButton::Right => ProtocolMouseButton::Right,
        GpuiMouseButton::Middle => ProtocolMouseButton::Middle,
        GpuiMouseButton::Navigate(NavigationDirection::Back) => ProtocolMouseButton::Back,
        GpuiMouseButton::Navigate(NavigationDirection::Forward) => ProtocolMouseButton::Forward,
    }
}

/// 将 GPUI 逻辑键名映射为 XT Set 1 扫描码（扩展键高字节为 `0xE0`），屏蔽平台差异。
pub fn key_name_to_scancode(key_name: &str) -> Option<u32> {
    let key = key_name.to_ascii_lowercase();
    let code = match key.as_str() {
        "escape" | "esc" => 0x0001,
        "1" | "!" => 0x0002,
        "2" | "@" => 0x0003,
        "3" | "#" => 0x0004,
        "4" | "$" => 0x0005,
        "5" | "%" => 0x0006,
        "6" | "^" => 0x0007,
        "7" | "&" => 0x0008,
        "8" | "*" => 0x0009,
        "9" | "(" => 0x000A,
        "0" | ")" => 0x000B,
        "-" | "_" => 0x000C,
        "=" | "+" => 0x000D,
        "backspace" => 0x000E,
        "tab" => 0x000F,
        "q" => 0x0010,
        "w" => 0x0011,
        "e" => 0x0012,
        "r" => 0x0013,
        "t" => 0x0014,
        "y" => 0x0015,
        "u" => 0x0016,
        "i" => 0x0017,
        "o" => 0x0018,
        "p" => 0x0019,
        "[" | "{" => 0x001A,
        "]" | "}" => 0x001B,
        "enter" | "return" => 0x001C,
        "a" => 0x001E,
        "s" => 0x001F,
        "d" => 0x0020,
        "f" => 0x0021,
        "g" => 0x0022,
        "h" => 0x0023,
        "j" => 0x0024,
        "k" => 0x0025,
        "l" => 0x0026,
        ";" | ":" => 0x0027,
        "'" | "\"" => 0x0028,
        "`" | "~" => 0x0029,
        "\\" | "|" => 0x002B,
        "z" => 0x002C,
        "x" => 0x002D,
        "c" => 0x002E,
        "v" => 0x002F,
        "b" => 0x0030,
        "n" => 0x0031,
        "m" => 0x0032,
        "," | "<" => 0x0033,
        "." | ">" => 0x0034,
        "/" | "?" => 0x0035,
        "space" | " " => 0x0039,
        "capslock" | "caps_lock" => 0x003A,
        "f1" => 0x003B,
        "f2" => 0x003C,
        "f3" => 0x003D,
        "f4" => 0x003E,
        "f5" => 0x003F,
        "f6" => 0x0040,
        "f7" => 0x0041,
        "f8" => 0x0042,
        "f9" => 0x0043,
        "f10" => 0x0044,
        "numlock" | "num_lock" => 0x0045,
        "scrolllock" | "scroll_lock" => 0x0046,
        "f11" => 0x0057,
        "f12" => 0x0058,
        "printscreen" | "print_screen" | "print" => 0xE037,
        "home" => 0xE047,
        "up" | "arrowup" => 0xE048,
        "pageup" | "page_up" => 0xE049,
        "left" | "arrowleft" => 0xE04B,
        "right" | "arrowright" => 0xE04D,
        "end" => 0xE04F,
        "down" | "arrowdown" => 0xE050,
        "pagedown" | "page_down" => 0xE051,
        "insert" => 0xE052,
        "delete" => 0xE053,
        _ => return None,
    };
    Some(code)
}
