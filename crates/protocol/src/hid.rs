//! USB HID Usage Page 0x07 唯一跨平台键盘枢纽：
//! 统一承载键名 / USB HID Usage ID ↔ Windows PS/2 Set-1 / macOS `CGKeyCode` / Linux `evdev` (X11 `+8/-8`)
//! 双向常量映射表，以及 Win/Linux ↔ macOS 可逆修饰键重映射策略。
//!
//! @author kongweiguang

use nndesk_domain::DeviceOs;
use serde::{Deserialize, Serialize};

use crate::input::ModifierFlags;

/// Linux `evdev` 键码转 X11 keycode 的标准偏移量（`x11 = evdev + 8`）。
pub const LINUX_EVDEV_TO_X11_OFFSET: u16 = 8;

/// 常用 USB HID Usage Page 0x07 键码常量（含全部 8 个左右修饰键与特殊控制键）。
pub mod usage {
    pub const A: u16 = 0x04;
    pub const Z: u16 = 0x1D;
    pub const DIGIT_1: u16 = 0x1E;
    pub const DIGIT_0: u16 = 0x27;
    pub const ENTER: u16 = 0x28;
    pub const ESCAPE: u16 = 0x29;
    pub const BACKSPACE: u16 = 0x2A;
    pub const TAB: u16 = 0x2B;
    pub const SPACE: u16 = 0x2C;
    pub const GRAVE: u16 = 0x35;
    pub const CAPS_LOCK: u16 = 0x39;
    pub const F1: u16 = 0x3A;
    pub const F12: u16 = 0x45;
    pub const PRINT_SCREEN: u16 = 0x46;
    pub const SCROLL_LOCK: u16 = 0x47;
    pub const PAUSE: u16 = 0x48;
    pub const INSERT: u16 = 0x49;
    pub const HOME: u16 = 0x4A;
    pub const PAGE_UP: u16 = 0x4B;
    pub const DELETE: u16 = 0x4C;
    pub const END: u16 = 0x4D;
    pub const PAGE_DOWN: u16 = 0x4E;
    pub const ARROW_RIGHT: u16 = 0x4F;
    pub const ARROW_LEFT: u16 = 0x50;
    pub const ARROW_DOWN: u16 = 0x51;
    pub const ARROW_UP: u16 = 0x52;
    pub const NUM_LOCK: u16 = 0x53;
    pub const NUMPAD_ENTER: u16 = 0x58;
    pub const INTL_BACKSLASH: u16 = 0x64;
    pub const CONTEXT_MENU: u16 = 0x65;
    pub const F13: u16 = 0x68;
    pub const F14: u16 = 0x69;
    pub const F15: u16 = 0x6A;
    pub const HELP: u16 = 0x75;
    pub const CONTROL_LEFT: u16 = 0xE0;
    pub const SHIFT_LEFT: u16 = 0xE1;
    pub const ALT_LEFT: u16 = 0xE2;
    pub const META_LEFT: u16 = 0xE3;
    pub const CONTROL_RIGHT: u16 = 0xE4;
    pub const SHIFT_RIGHT: u16 = 0xE5;
    pub const ALT_RIGHT: u16 = 0xE6;
    pub const META_RIGHT: u16 = 0xE7;
}

/// Windows PS/2 Set-1 硬件扫描码描述：对 `Pause/Break`、`PrintScreen`、`NumLock` 等特殊键保留 `vk_fallback`。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct WinScancode {
    /// 8 位基础扫描码（`0` 表示无稳定单字节 Set-1 扫描码，应优先使用 `vk_fallback`）。
    pub code: u16,
    /// 是否需要附加 `KEYEVENTF_EXTENDEDKEY`（`0xE0` 前缀）。
    pub extended: bool,
    /// Win32 虚拟键码兜底（如 `VK_PAUSE = 0x13`、`VK_SNAPSHOT = 0x2C`、`VK_NUMLOCK = 0x90`）。
    pub vk_fallback: Option<u16>,
}

impl WinScancode {
    /// 打包为协议层 `ReliableInputEvent::Key.scancode` 紧凑编码（扩展键高字节为 `0xE0`）。
    pub const fn to_wire_scancode(self) -> u32 {
        if self.code == 0 {
            0
        } else if self.extended {
            0xE000 | (self.code as u32)
        } else {
            self.code as u32
        }
    }
}

/// macOS 物理键盘布局差异标识，用于精确处理 ISO 键盘上的 `0x0A` (`kVK_ISO_Section`) 与 `0x32` (`kVK_ANSI_Grave`) 互换。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum MacKeyboardLayout {
    #[default]
    Ansi,
    Iso,
}

/// 单条 USB HID 0x07 跨平台映射表记录。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HidKeyEntry {
    pub hid: u16,
    pub canonical_name: &'static str,
    pub win: Option<WinScancode>,
    pub mac_ansi: Option<u16>,
    pub linux_evdev: Option<u16>,
    /// 指示该条目在 macOS 反向查表（`CGKeyCode -> HID`）中是否为规范主键（例如 `0x69` 归属 `F13` 而非 `PrintScreen`）。
    pub mac_reverse_canonical: bool,
}

/// 构造 Windows PS/2 Set-1 扫描码表项，保持常量表紧凑可读。
const fn win(code: u16, extended: bool, vk_fallback: Option<u16>) -> Option<WinScancode> {
    Some(WinScancode {
        code,
        extended,
        vk_fallback,
    })
}

/// 构造单条 USB HID 跨平台键码映射记录。
const fn key(
    hid: u16,
    canonical_name: &'static str,
    win: Option<WinScancode>,
    mac_ansi: Option<u16>,
    linux_evdev: Option<u16>,
    mac_reverse_canonical: bool,
) -> HidKeyEntry {
    HidKeyEntry {
        hid,
        canonical_name,
        win,
        mac_ansi,
        linux_evdev,
        mac_reverse_canonical,
    }
}

/// 全量跨平台 USB HID Usage Page 0x07 常量映射表（覆盖 126 个标准 ANSI/ISO/Numpad/F1-F24/修饰键/媒体键）。
pub const HID_KEY_TABLE: &[HidKeyEntry] = &[
    // 字母键 A-Z（HID 0x04..=0x1D）
    key(
        0x04,
        "a",
        win(0x1E, false, None),
        Some(0x00),
        Some(30),
        true,
    ),
    key(
        0x05,
        "b",
        win(0x30, false, None),
        Some(0x0B),
        Some(48),
        true,
    ),
    key(
        0x06,
        "c",
        win(0x2E, false, None),
        Some(0x08),
        Some(46),
        true,
    ),
    key(
        0x07,
        "d",
        win(0x20, false, None),
        Some(0x02),
        Some(32),
        true,
    ),
    key(
        0x08,
        "e",
        win(0x12, false, None),
        Some(0x0E),
        Some(18),
        true,
    ),
    key(
        0x09,
        "f",
        win(0x21, false, None),
        Some(0x03),
        Some(33),
        true,
    ),
    key(
        0x0A,
        "g",
        win(0x22, false, None),
        Some(0x05),
        Some(34),
        true,
    ),
    key(
        0x0B,
        "h",
        win(0x23, false, None),
        Some(0x04),
        Some(35),
        true,
    ),
    key(
        0x0C,
        "i",
        win(0x17, false, None),
        Some(0x22),
        Some(23),
        true,
    ),
    key(
        0x0D,
        "j",
        win(0x24, false, None),
        Some(0x26),
        Some(36),
        true,
    ),
    key(
        0x0E,
        "k",
        win(0x25, false, None),
        Some(0x28),
        Some(37),
        true,
    ),
    key(
        0x0F,
        "l",
        win(0x26, false, None),
        Some(0x25),
        Some(38),
        true,
    ),
    key(
        0x10,
        "m",
        win(0x32, false, None),
        Some(0x2E),
        Some(50),
        true,
    ),
    key(
        0x11,
        "n",
        win(0x31, false, None),
        Some(0x2D),
        Some(49),
        true,
    ),
    key(
        0x12,
        "o",
        win(0x18, false, None),
        Some(0x1F),
        Some(24),
        true,
    ),
    key(
        0x13,
        "p",
        win(0x19, false, None),
        Some(0x23),
        Some(25),
        true,
    ),
    key(
        0x14,
        "q",
        win(0x10, false, None),
        Some(0x0C),
        Some(16),
        true,
    ),
    key(
        0x15,
        "r",
        win(0x13, false, None),
        Some(0x0F),
        Some(19),
        true,
    ),
    key(
        0x16,
        "s",
        win(0x1F, false, None),
        Some(0x01),
        Some(31),
        true,
    ),
    key(
        0x17,
        "t",
        win(0x14, false, None),
        Some(0x11),
        Some(20),
        true,
    ),
    key(
        0x18,
        "u",
        win(0x16, false, None),
        Some(0x20),
        Some(22),
        true,
    ),
    key(
        0x19,
        "v",
        win(0x2F, false, None),
        Some(0x09),
        Some(47),
        true,
    ),
    key(
        0x1A,
        "w",
        win(0x11, false, None),
        Some(0x0D),
        Some(17),
        true,
    ),
    key(
        0x1B,
        "x",
        win(0x2D, false, None),
        Some(0x07),
        Some(45),
        true,
    ),
    key(
        0x1C,
        "y",
        win(0x15, false, None),
        Some(0x10),
        Some(21),
        true,
    ),
    key(
        0x1D,
        "z",
        win(0x2C, false, None),
        Some(0x06),
        Some(44),
        true,
    ),
    // 主键盘数字键 1-0（HID 0x1E..=0x27）
    key(0x1E, "1", win(0x02, false, None), Some(0x12), Some(2), true),
    key(0x1F, "2", win(0x03, false, None), Some(0x13), Some(3), true),
    key(0x20, "3", win(0x04, false, None), Some(0x14), Some(4), true),
    key(0x21, "4", win(0x05, false, None), Some(0x15), Some(5), true),
    key(0x22, "5", win(0x06, false, None), Some(0x17), Some(6), true),
    key(0x23, "6", win(0x07, false, None), Some(0x16), Some(7), true),
    key(0x24, "7", win(0x08, false, None), Some(0x1A), Some(8), true),
    key(0x25, "8", win(0x09, false, None), Some(0x1C), Some(9), true),
    key(
        0x26,
        "9",
        win(0x0A, false, None),
        Some(0x19),
        Some(10),
        true,
    ),
    key(
        0x27,
        "0",
        win(0x0B, false, None),
        Some(0x1D),
        Some(11),
        true,
    ),
    // 主区控制键与标点符号（HID 0x28..=0x39）
    key(
        0x28,
        "enter",
        win(0x1C, false, None),
        Some(0x24),
        Some(28),
        true,
    ),
    key(
        0x29,
        "escape",
        win(0x01, false, None),
        Some(0x35),
        Some(1),
        true,
    ),
    key(
        0x2A,
        "backspace",
        win(0x0E, false, None),
        Some(0x33),
        Some(14),
        true,
    ),
    key(
        0x2B,
        "tab",
        win(0x0F, false, None),
        Some(0x30),
        Some(15),
        true,
    ),
    key(
        0x2C,
        "space",
        win(0x39, false, None),
        Some(0x31),
        Some(57),
        true,
    ),
    key(
        0x2D,
        "-",
        win(0x0C, false, None),
        Some(0x1B),
        Some(12),
        true,
    ),
    key(
        0x2E,
        "=",
        win(0x0D, false, None),
        Some(0x18),
        Some(13),
        true,
    ),
    key(
        0x2F,
        "[",
        win(0x1A, false, None),
        Some(0x21),
        Some(26),
        true,
    ),
    key(
        0x30,
        "]",
        win(0x1B, false, None),
        Some(0x1E),
        Some(27),
        true,
    ),
    key(
        0x31,
        "\\",
        win(0x2B, false, None),
        Some(0x2A),
        Some(43),
        true,
    ),
    key(
        0x33,
        ";",
        win(0x27, false, None),
        Some(0x29),
        Some(39),
        true,
    ),
    key(
        0x34,
        "'",
        win(0x28, false, None),
        Some(0x27),
        Some(40),
        true,
    ),
    key(
        0x35,
        "`",
        win(0x29, false, None),
        Some(0x32),
        Some(41),
        true,
    ),
    key(
        0x36,
        ",",
        win(0x33, false, None),
        Some(0x2B),
        Some(51),
        true,
    ),
    key(
        0x37,
        ".",
        win(0x34, false, None),
        Some(0x2F),
        Some(52),
        true,
    ),
    key(
        0x38,
        "/",
        win(0x35, false, None),
        Some(0x2C),
        Some(53),
        true,
    ),
    key(
        0x39,
        "capslock",
        win(0x3A, false, Some(0x14)),
        Some(0x39),
        Some(58),
        true,
    ),
    // 功能键 F1-F12（HID 0x3A..=0x45）
    key(
        0x3A,
        "f1",
        win(0x3B, false, None),
        Some(0x7A),
        Some(59),
        true,
    ),
    key(
        0x3B,
        "f2",
        win(0x3C, false, None),
        Some(0x78),
        Some(60),
        true,
    ),
    key(
        0x3C,
        "f3",
        win(0x3D, false, None),
        Some(0x63),
        Some(61),
        true,
    ),
    key(
        0x3D,
        "f4",
        win(0x3E, false, None),
        Some(0x76),
        Some(62),
        true,
    ),
    key(
        0x3E,
        "f5",
        win(0x3F, false, None),
        Some(0x60),
        Some(63),
        true,
    ),
    key(
        0x3F,
        "f6",
        win(0x40, false, None),
        Some(0x61),
        Some(64),
        true,
    ),
    key(
        0x40,
        "f7",
        win(0x41, false, None),
        Some(0x62),
        Some(65),
        true,
    ),
    key(
        0x41,
        "f8",
        win(0x42, false, None),
        Some(0x64),
        Some(66),
        true,
    ),
    key(
        0x42,
        "f9",
        win(0x43, false, None),
        Some(0x65),
        Some(67),
        true,
    ),
    key(
        0x43,
        "f10",
        win(0x44, false, None),
        Some(0x6D),
        Some(68),
        true,
    ),
    key(
        0x44,
        "f11",
        win(0x57, false, None),
        Some(0x67),
        Some(87),
        true,
    ),
    key(
        0x45,
        "f12",
        win(0x58, false, None),
        Some(0x6F),
        Some(88),
        true,
    ),
    // 系统与导航键（HID 0x46..=0x52）：PrintScreen/ScrollLock/Pause 特殊处理
    key(
        0x46,
        "printscreen",
        win(0x37, true, Some(0x2C)),
        Some(0x69),
        Some(99),
        false,
    ),
    key(
        0x47,
        "scrolllock",
        win(0x46, false, Some(0x91)),
        Some(0x6B),
        Some(70),
        false,
    ),
    key(
        0x48,
        "pause",
        win(0x45, false, Some(0x13)),
        Some(0x71),
        Some(119),
        false,
    ),
    key(
        0x49,
        "insert",
        win(0x52, true, None),
        Some(0x72),
        Some(110),
        false,
    ),
    key(
        0x4A,
        "home",
        win(0x47, true, None),
        Some(0x73),
        Some(102),
        true,
    ),
    key(
        0x4B,
        "pageup",
        win(0x49, true, None),
        Some(0x74),
        Some(104),
        true,
    ),
    key(
        0x4C,
        "delete",
        win(0x53, true, None),
        Some(0x75),
        Some(111),
        true,
    ),
    key(
        0x4D,
        "end",
        win(0x4F, true, None),
        Some(0x77),
        Some(107),
        true,
    ),
    key(
        0x4E,
        "pagedown",
        win(0x51, true, None),
        Some(0x79),
        Some(109),
        true,
    ),
    key(
        0x4F,
        "right",
        win(0x4D, true, None),
        Some(0x7C),
        Some(106),
        true,
    ),
    key(
        0x50,
        "left",
        win(0x4B, true, None),
        Some(0x7B),
        Some(105),
        true,
    ),
    key(
        0x51,
        "down",
        win(0x50, true, None),
        Some(0x7D),
        Some(108),
        true,
    ),
    key(
        0x52,
        "up",
        win(0x48, true, None),
        Some(0x7E),
        Some(103),
        true,
    ),
    // 小键盘区（HID 0x53..=0x63 + 0x67 + 0x85）：Windows NumLock 采用 E0 45 + VK_NUMLOCK 兜底，macOS 对应 Clear (0x47)
    key(
        0x53,
        "numlock",
        win(0x45, true, Some(0x90)),
        Some(0x47),
        Some(69),
        true,
    ),
    key(
        0x54,
        "numpaddivide",
        win(0x35, true, None),
        Some(0x4B),
        Some(98),
        true,
    ),
    key(
        0x55,
        "numpadmultiply",
        win(0x37, false, None),
        Some(0x43),
        Some(55),
        true,
    ),
    key(
        0x56,
        "numpadsubtract",
        win(0x4A, false, None),
        Some(0x4E),
        Some(74),
        true,
    ),
    key(
        0x57,
        "numpadadd",
        win(0x4E, false, None),
        Some(0x45),
        Some(78),
        true,
    ),
    key(
        0x58,
        "numpadenter",
        win(0x1C, true, None),
        Some(0x4C),
        Some(96),
        true,
    ),
    key(
        0x59,
        "numpad1",
        win(0x4F, false, None),
        Some(0x53),
        Some(79),
        true,
    ),
    key(
        0x5A,
        "numpad2",
        win(0x50, false, None),
        Some(0x54),
        Some(80),
        true,
    ),
    key(
        0x5B,
        "numpad3",
        win(0x51, false, None),
        Some(0x55),
        Some(81),
        true,
    ),
    key(
        0x5C,
        "numpad4",
        win(0x4B, false, None),
        Some(0x56),
        Some(75),
        true,
    ),
    key(
        0x5D,
        "numpad5",
        win(0x4C, false, None),
        Some(0x57),
        Some(76),
        true,
    ),
    key(
        0x5E,
        "numpad6",
        win(0x4D, false, None),
        Some(0x58),
        Some(77),
        true,
    ),
    key(
        0x5F,
        "numpad7",
        win(0x47, false, None),
        Some(0x59),
        Some(71),
        true,
    ),
    key(
        0x60,
        "numpad8",
        win(0x48, false, None),
        Some(0x5B),
        Some(72),
        true,
    ),
    key(
        0x61,
        "numpad9",
        win(0x49, false, None),
        Some(0x5C),
        Some(73),
        true,
    ),
    key(
        0x62,
        "numpad0",
        win(0x52, false, None),
        Some(0x52),
        Some(82),
        true,
    ),
    key(
        0x63,
        "numpaddecimal",
        win(0x53, false, None),
        Some(0x41),
        Some(83),
        true,
    ),
    key(
        0x67,
        "numpadequal",
        win(0x59, false, None),
        Some(0x51),
        Some(117),
        true,
    ),
    key(
        0x85,
        "numpadcomma",
        win(0x7E, false, None),
        Some(0x5F),
        Some(121),
        true,
    ),
    // ISO 扩展键、上下文菜单、F13-F24、Help 与常用媒体/日文键
    key(
        0x64,
        "intlbackslash",
        win(0x56, false, None),
        Some(0x0A),
        Some(86),
        true,
    ),
    key(
        0x65,
        "contextmenu",
        win(0x5D, true, Some(0x5D)),
        Some(0x6E),
        Some(127),
        true,
    ),
    key(
        0x68,
        "f13",
        win(0x64, false, None),
        Some(0x69),
        Some(183),
        true,
    ),
    key(
        0x69,
        "f14",
        win(0x65, false, None),
        Some(0x6B),
        Some(184),
        true,
    ),
    key(
        0x6A,
        "f15",
        win(0x66, false, None),
        Some(0x71),
        Some(185),
        true,
    ),
    key(
        0x6B,
        "f16",
        win(0x67, false, None),
        Some(0x6A),
        Some(186),
        true,
    ),
    key(
        0x6C,
        "f17",
        win(0x68, false, None),
        Some(0x40),
        Some(187),
        true,
    ),
    key(
        0x6D,
        "f18",
        win(0x69, false, None),
        Some(0x4F),
        Some(188),
        true,
    ),
    key(
        0x6E,
        "f19",
        win(0x6A, false, None),
        Some(0x50),
        Some(189),
        true,
    ),
    key(
        0x6F,
        "f20",
        win(0x6B, false, None),
        Some(0x5A),
        Some(190),
        true,
    ),
    key(0x70, "f21", win(0x6C, false, None), None, Some(191), false),
    key(0x71, "f22", win(0x6D, false, None), None, Some(192), false),
    key(0x72, "f23", win(0x6E, false, None), None, Some(193), false),
    key(0x73, "f24", win(0x76, false, None), None, Some(194), false),
    key(
        0x75,
        "help",
        win(0x00, false, Some(0x2F)),
        Some(0x72),
        Some(138),
        true,
    ),
    key(
        0x7F,
        "audiovolumemute",
        win(0x20, true, Some(0xAD)),
        Some(0x4A),
        Some(113),
        true,
    ),
    key(
        0x80,
        "audiovolumeup",
        win(0x30, true, Some(0xAF)),
        Some(0x48),
        Some(115),
        true,
    ),
    key(
        0x81,
        "audiovolumedown",
        win(0x2E, true, Some(0xAE)),
        Some(0x49),
        Some(114),
        true,
    ),
    key(
        0x87,
        "intlro",
        win(0x73, false, None),
        Some(0x5E),
        Some(89),
        true,
    ),
    key(
        0x89,
        "intlyen",
        win(0x7D, false, None),
        Some(0x5D),
        Some(124),
        true,
    ),
    // 左右修饰键（HID 0xE0..=0xE7）
    key(
        0xE0,
        "controlleft",
        win(0x1D, false, Some(0xA2)),
        Some(0x3B),
        Some(29),
        true,
    ),
    key(
        0xE1,
        "shiftleft",
        win(0x2A, false, Some(0xA0)),
        Some(0x38),
        Some(42),
        true,
    ),
    key(
        0xE2,
        "altleft",
        win(0x38, false, Some(0xA4)),
        Some(0x3A),
        Some(56),
        true,
    ),
    key(
        0xE3,
        "metaleft",
        win(0x5B, true, Some(0x5B)),
        Some(0x37),
        Some(125),
        true,
    ),
    key(
        0xE4,
        "controlright",
        win(0x1D, true, Some(0xA3)),
        Some(0x3E),
        Some(97),
        true,
    ),
    key(
        0xE5,
        "shiftright",
        win(0x36, false, Some(0xA1)),
        Some(0x3C),
        Some(54),
        true,
    ),
    key(
        0xE6,
        "altright",
        win(0x38, true, Some(0xA5)),
        Some(0x3D),
        Some(100),
        true,
    ),
    key(
        0xE7,
        "metaright",
        win(0x5C, true, Some(0x5C)),
        Some(0x36),
        Some(126),
        true,
    ),
];

/// 按 USB HID Usage ID 查找完整映射条目。
pub fn lookup_hid_entry(hid: u16) -> Option<&'static HidKeyEntry> {
    HID_KEY_TABLE.iter().find(|entry| entry.hid == hid)
}

/// 将全角 ASCII（`！..～` / `０..９` / `Ａ..Ｚ` / `ａ..ｚ`）与中日文输入法常见物理标点键
/// 归一化为对应的标准 ASCII 键名，避免 macOS / Windows 处于中文输入法态时 `,` (`，`)、`.` (`。`) 等物理键被丢弃。
fn normalize_fullwidth_or_cjk_key(key_name: &str) -> Option<String> {
    let mapped = match key_name {
        "\u{3000}" => "space",            // 全角空格
        "。" | "》" | "〉" => ".",        // 中文句号 / 右书名号 / 右单书名号
        "《" | "〈" => ",",               // 左书名号 / 左单书名号
        "、" => "\\",                     // 顿号（中文输入法下对应物理反斜杠键）
        "【" | "「" | "『" | "〔" => "[", // 左方头括号 / 左直角引号 / 左龟甲括号
        "】" | "」" | "』" | "〕" => "]", // 右方头括号 / 右直角引号 / 右龟甲括号
        "‘" | "’" | "“" | "”" => "'",     // 中文单/双引号（物理单引号键）
        "·" | "\u{301C}" => "`",          // 间隔号 / 波浪号（中文或日文输入法对应物理反引号键）
        "￥" | "¥" => "4",                // 人民币/日元符号（ANSI 键盘中文输入法 Shift+4）
        "……" | "…" => "6",                // 省略号（中文输入法 Shift+6）
        "——" | "—" => "-",                // 破折号（中文输入法 Shift+-）
        _ => {
            let mut chars = key_name.chars();
            let ch = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            // Unicode Fullwidth ASCII 区间 U+FF01 ('！')..=U+FF5E ('～') -> ASCII 0x21..=0x7E
            let code = ch as u32;
            if (0xFF01..=0xFF5E).contains(&code) {
                let ascii = (code - 0xFEE0) as u8 as char;
                return Some(ascii.to_ascii_lowercase().to_string());
            }
            return None;
        }
    };
    Some(mapped.to_owned())
}

/// 将 GPUI / W3C / 常见逻辑键名（大小写不敏感，兼容全角及中日文输入法标点）解析为 USB HID Usage Page 0x07 键码。
pub fn key_name_to_hid(key_name: &str) -> Option<u16> {
    let normalized = normalize_fullwidth_or_cjk_key(key_name);
    let lower = normalized
        .as_deref()
        .map_or_else(|| key_name.to_ascii_lowercase(), str::to_owned);
    let alias = match lower.as_str() {
        "!" => "1",
        "@" => "2",
        "#" => "3",
        "$" => "4",
        "%" => "5",
        "^" => "6",
        "&" => "7",
        "*" => "8",
        "(" => "9",
        ")" => "0",
        "_" | "minus" => "-",
        "+" | "equal" | "equals" => "=",
        "{" | "bracketleft" => "[",
        "}" | "bracketright" => "]",
        "|" | "backslash" => "\\",
        ":" | "semicolon" => ";",
        "\"" | "quote" => "'",
        "~" | "backquote" | "grave" => "`",
        "<" | "comma" => ",",
        ">" | "period" => ".",
        "?" | "slash" => "/",
        " " | "spacebar" => "space",
        "esc" => "escape",
        "return" => "enter",
        "caps_lock" => "capslock",
        "num_lock" | "clear" | "keypadclear" => "numlock",
        "scroll_lock" => "scrolllock",
        "print_screen" | "print" | "prtsc" | "sysrq" => "printscreen",
        "break" => "pause",
        "del" | "forwarddelete" => "delete",
        "ins" => "insert",
        "page_up" | "pgup" => "pageup",
        "page_down" | "pgdn" => "pagedown",
        "arrowup" => "up",
        "arrowdown" => "down",
        "arrowleft" => "left",
        "arrowright" => "right",
        "menu" | "apps" | "application" => "contextmenu",
        "ctrl" | "control" | "lcontrol" | "lctrl" | "ctrlleft" => "controlleft",
        "rcontrol" | "rctrl" | "ctrlright" => "controlright",
        "shift" | "lshift" => "shiftleft",
        "rshift" => "shiftright",
        "alt" | "option" | "lalt" | "loption" | "optionleft" => "altleft",
        "ralt" | "roption" | "altgr" | "optionright" => "altright",
        "meta" | "win" | "super" | "cmd" | "command" | "lmeta" | "lwin" | "lsuper"
        | "commandleft" => "metaleft",
        "rmeta" | "rwin" | "rsuper" | "commandright" => "metaright",
        "kp_0" => "numpad0",
        "kp_1" => "numpad1",
        "kp_2" => "numpad2",
        "kp_3" => "numpad3",
        "kp_4" => "numpad4",
        "kp_5" => "numpad5",
        "kp_6" => "numpad6",
        "kp_7" => "numpad7",
        "kp_8" => "numpad8",
        "kp_9" => "numpad9",
        "kp_decimal" | "kp_dot" => "numpaddecimal",
        "kp_divide" | "kp_slash" => "numpaddivide",
        "kp_multiply" => "numpadmultiply",
        "kp_subtract" | "kp_minus" => "numpadsubtract",
        "kp_add" | "kp_plus" => "numpadadd",
        "kp_enter" => "numpadenter",
        "kp_equal" => "numpadequal",
        "mute" => "audiovolumemute",
        "volumeup" => "audiovolumeup",
        "volumedown" => "audiovolumedown",
        other => other,
    };
    HID_KEY_TABLE
        .iter()
        .find(|entry| entry.canonical_name == alias)
        .map(|entry| entry.hid)
}

/// 将 USB HID Usage ID 转换为规范小写键名。
pub fn hid_to_key_name(hid: u16) -> Option<&'static str> {
    lookup_hid_entry(hid).map(|entry| entry.canonical_name)
}

/// 将 USB HID Usage ID 转换为 Windows PS/2 Set-1 扫描码（含 `extended` 与 `vk_fallback`）。
pub fn hid_to_win_scancode(hid: u16) -> Option<WinScancode> {
    lookup_hid_entry(hid).and_then(|entry| entry.win)
}

/// 将协议层 Windows PS/2 Set-1 扫描码（兼容 `0xE0xx`/`0xE1xx` 及 Win32 `0x0100_0000` 扩展位）反向映射为 USB HID Usage ID。
pub fn win_scancode_to_hid(scancode: u32) -> Option<u16> {
    let low = (scancode & 0xFF) as u16;
    if low == 0 {
        return None;
    }
    let prefix = (scancode >> 8) & 0xFF;
    let extended = prefix == 0xE0 || (scancode & 0x0100_0000) != 0;
    // PS/2 Pause/Break 在部分客户端以 `0xE11D` 或 `0xE145` 上报，统一归并为 HID Pause (`0x48`)。
    if prefix == 0xE1 && (low == 0x1D || low == 0x45) {
        return Some(usage::PAUSE);
    }
    HID_KEY_TABLE
        .iter()
        .find(|entry| {
            entry
                .win
                .is_some_and(|w| w.code != 0 && w.code == low && w.extended == extended)
        })
        .map(|entry| entry.hid)
}

/// 统一解析协议键盘事件的 USB HID Usage ID：优先使用显式 `hid_usage`，缺失时按 Windows Set-1 `scancode` 兜底反查。
pub fn resolve_hid_usage(scancode: u32, hid_usage: Option<u16>) -> Option<u16> {
    hid_usage
        .filter(|usage| *usage != 0)
        .or_else(|| win_scancode_to_hid(scancode))
}

/// 将 USB HID Usage ID 转换为 ANSI macOS `CGKeyCode`（常用默认入口）。
pub fn hid_to_mac_keycode(hid: u16) -> Option<u16> {
    hid_to_mac_keycode_for_layout(hid, MacKeyboardLayout::Ansi)
}

/// 按 ANSI / ISO 物理键盘布局将 USB HID Usage ID 转换为 macOS `CGKeyCode`（ISO 下正确互换 `0x0A` 与 `0x32`）。
pub fn hid_to_mac_keycode_for_layout(hid: u16, layout: MacKeyboardLayout) -> Option<u16> {
    if layout == MacKeyboardLayout::Iso {
        match hid {
            usage::GRAVE => return Some(0x0A),
            usage::INTL_BACKSLASH => return Some(0x32),
            _ => {}
        }
    }
    lookup_hid_entry(hid).and_then(|entry| entry.mac_ansi)
}

/// 将 ANSI macOS `CGKeyCode` 反向映射为规范 USB HID Usage ID。
pub fn mac_keycode_to_hid(keycode: u16) -> Option<u16> {
    mac_keycode_to_hid_for_layout(keycode, MacKeyboardLayout::Ansi)
}

/// 按 ANSI / ISO 物理键盘布局将 macOS `CGKeyCode` 反向映射为规范 USB HID Usage ID。
pub fn mac_keycode_to_hid_for_layout(keycode: u16, layout: MacKeyboardLayout) -> Option<u16> {
    if layout == MacKeyboardLayout::Iso {
        match keycode {
            0x0A => return Some(usage::GRAVE),
            0x32 => return Some(usage::INTL_BACKSLASH),
            _ => {}
        }
    }
    HID_KEY_TABLE
        .iter()
        .find(|entry| entry.mac_reverse_canonical && entry.mac_ansi == Some(keycode))
        .or_else(|| {
            HID_KEY_TABLE
                .iter()
                .find(|entry| entry.mac_ansi == Some(keycode))
        })
        .map(|entry| entry.hid)
}

/// 将 USB HID Usage ID 转换为 Linux `evdev` 键码（Wayland Portal / uinput 直接使用，**不加 8**）。
pub fn hid_to_linux_evdev(hid: u16) -> Option<u16> {
    lookup_hid_entry(hid).and_then(|entry| entry.linux_evdev)
}

/// 将 Linux `evdev` 键码反向映射为 USB HID Usage ID。
pub fn linux_evdev_to_hid(evdev_code: u16) -> Option<u16> {
    HID_KEY_TABLE
        .iter()
        .find(|entry| entry.linux_evdev == Some(evdev_code))
        .map(|entry| entry.hid)
}

/// 将 Linux `evdev` 键码转换为 X11 keycode（统一 `+8`）。
pub const fn evdev_to_x11_keycode(evdev_code: u16) -> u16 {
    evdev_code.saturating_add(LINUX_EVDEV_TO_X11_OFFSET)
}

/// 将 X11 keycode 转换回 Linux `evdev` 键码（统一 `-8`，小于 8 返回 `None` 防止下溢）。
pub const fn x11_keycode_to_evdev(x11_keycode: u16) -> Option<u16> {
    x11_keycode.checked_sub(LINUX_EVDEV_TO_X11_OFFSET)
}

/// 将 USB HID Usage ID 转换为 X11 keycode（`hid_to_linux_evdev + 8`）。
pub fn hid_to_x11_keycode(hid: u16) -> Option<u16> {
    hid_to_linux_evdev(hid).map(evdev_to_x11_keycode)
}

/// 将 X11 keycode 反向映射为 USB HID Usage ID（`x11 - 8 -> evdev -> hid`）。
pub fn x11_keycode_to_hid(x11_keycode: u16) -> Option<u16> {
    x11_keycode_to_evdev(x11_keycode).and_then(linux_evdev_to_hid)
}

/// 远控 macOS 时本地修饰键的映射目标。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum MacModifierTarget {
    Command,
    Option,
    Control,
}

/// Win/Linux 与 macOS 之间的三键修饰键映射配置（Win / Alt / Ctrl ↔ Command / Option / Control）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct MacKeyMapping {
    pub win_key: MacModifierTarget,
    pub alt_key: MacModifierTarget,
    pub ctrl_key: MacModifierTarget,
}

impl Default for MacKeyMapping {
    /// 默认直觉映射：Win→Command、Alt→Option、Ctrl→Control。
    fn default() -> Self {
        Self {
            win_key: MacModifierTarget::Command,
            alt_key: MacModifierTarget::Option,
            ctrl_key: MacModifierTarget::Control,
        }
    }
}

impl MacKeyMapping {
    /// 办公快捷键互换预设：Ctrl→Command、Win→Control、Alt→Option，让 Windows/Linux 习惯 `Ctrl+C/V` 无缝操作 macOS。
    pub const fn ctrl_command_swap() -> Self {
        Self {
            win_key: MacModifierTarget::Control,
            alt_key: MacModifierTarget::Option,
            ctrl_key: MacModifierTarget::Command,
        }
    }

    /// 判断当前三键配置是否为严格双射（Command/Option/Control 各出现一次），确保双向重映射完全可逆。
    pub const fn is_bijective(self) -> bool {
        let mut mask = 0u8;
        mask |= target_bit(self.win_key);
        mask |= target_bit(self.alt_key);
        mask |= target_bit(self.ctrl_key);
        mask == 0b111
    }
}

/// 跨操作系统修饰键重映射策略：支持透传、Win/Linux→macOS 与 macOS→Win/Linux 双向转换。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ModifierMappingPolicy {
    #[default]
    Identity,
    ToMacOs(MacKeyMapping),
    FromMacOs(MacKeyMapping),
}

impl ModifierMappingPolicy {
    /// 按主控端与被控端操作系统组合自动推导修饰键映射方向；同构平台保持 `Identity`。
    pub const fn for_os_pair(
        local_os: DeviceOs,
        remote_os: DeviceOs,
        mac_mapping: MacKeyMapping,
    ) -> Self {
        match (local_os, remote_os) {
            (DeviceOs::Windows | DeviceOs::Linux, DeviceOs::MacOs) => Self::ToMacOs(mac_mapping),
            (DeviceOs::MacOs, DeviceOs::Windows | DeviceOs::Linux) => Self::FromMacOs(mac_mapping),
            _ => Self::Identity,
        }
    }

    /// 返回当前策略的逆向策略，便于双向端到端验证与对称重映射。
    pub const fn inverse(self) -> Self {
        match self {
            Self::Identity => Self::Identity,
            Self::ToMacOs(mapping) => Self::FromMacOs(mapping),
            Self::FromMacOs(mapping) => Self::ToMacOs(mapping),
        }
    }

    /// 对单个 USB HID Usage ID 执行修饰键重映射，严格保留左右手区分，普通键与 Shift 透传不变。
    pub const fn remap_hid_usage(self, hid_usage: u16) -> u16 {
        match self {
            Self::Identity => hid_usage,
            Self::ToMacOs(mapping) => match hid_usage {
                usage::CONTROL_LEFT => mac_target_to_hid(mapping.ctrl_key, false),
                usage::CONTROL_RIGHT => mac_target_to_hid(mapping.ctrl_key, true),
                usage::ALT_LEFT => mac_target_to_hid(mapping.alt_key, false),
                usage::ALT_RIGHT => mac_target_to_hid(mapping.alt_key, true),
                usage::META_LEFT => mac_target_to_hid(mapping.win_key, false),
                usage::META_RIGHT => mac_target_to_hid(mapping.win_key, true),
                other => other,
            },
            Self::FromMacOs(mapping) => match hid_usage {
                usage::META_LEFT => {
                    inverse_mac_target_to_hid(mapping, MacModifierTarget::Command, false)
                }
                usage::META_RIGHT => {
                    inverse_mac_target_to_hid(mapping, MacModifierTarget::Command, true)
                }
                usage::ALT_LEFT => {
                    inverse_mac_target_to_hid(mapping, MacModifierTarget::Option, false)
                }
                usage::ALT_RIGHT => {
                    inverse_mac_target_to_hid(mapping, MacModifierTarget::Option, true)
                }
                usage::CONTROL_LEFT => {
                    inverse_mac_target_to_hid(mapping, MacModifierTarget::Control, false)
                }
                usage::CONTROL_RIGHT => {
                    inverse_mac_target_to_hid(mapping, MacModifierTarget::Control, true)
                }
                other => other,
            },
        }
    }

    /// 对协议层 `ModifierFlags` 位图执行与 `remap_hid_usage` 一致的修饰键位重映射。
    pub const fn remap_modifier_flags(self, flags: ModifierFlags) -> ModifierFlags {
        match self {
            Self::Identity => flags,
            Self::ToMacOs(mapping) => {
                let mut out = if flags.contains(ModifierFlags::SHIFT) {
                    ModifierFlags::SHIFT
                } else {
                    0
                };
                if flags.contains(ModifierFlags::CTRL) {
                    out |= mac_target_to_flag(mapping.ctrl_key);
                }
                if flags.contains(ModifierFlags::ALT) {
                    out |= mac_target_to_flag(mapping.alt_key);
                }
                if flags.contains(ModifierFlags::META) {
                    out |= mac_target_to_flag(mapping.win_key);
                }
                ModifierFlags(out)
            }
            Self::FromMacOs(mapping) => {
                let mut out = if flags.contains(ModifierFlags::SHIFT) {
                    ModifierFlags::SHIFT
                } else {
                    0
                };
                if flags.contains(ModifierFlags::META) {
                    out |= inverse_mac_target_to_flag(mapping, MacModifierTarget::Command);
                }
                if flags.contains(ModifierFlags::ALT) {
                    out |= inverse_mac_target_to_flag(mapping, MacModifierTarget::Option);
                }
                if flags.contains(ModifierFlags::CTRL) {
                    out |= inverse_mac_target_to_flag(mapping, MacModifierTarget::Control);
                }
                ModifierFlags(out)
            }
        }
    }
}

/// 将 macOS 修饰键目标转为位掩码，用于快速校验三键配置是否为双射。
const fn target_bit(target: MacModifierTarget) -> u8 {
    match target {
        MacModifierTarget::Command => 1 << 0,
        MacModifierTarget::Option => 1 << 1,
        MacModifierTarget::Control => 1 << 2,
    }
}

/// 将 macOS 修饰键目标与左右手标志转换为对应 USB HID 修饰键 Usage ID。
const fn mac_target_to_hid(target: MacModifierTarget, right: bool) -> u16 {
    match (target, right) {
        (MacModifierTarget::Command, false) => usage::META_LEFT,
        (MacModifierTarget::Command, true) => usage::META_RIGHT,
        (MacModifierTarget::Option, false) => usage::ALT_LEFT,
        (MacModifierTarget::Option, true) => usage::ALT_RIGHT,
        (MacModifierTarget::Control, false) => usage::CONTROL_LEFT,
        (MacModifierTarget::Control, true) => usage::CONTROL_RIGHT,
    }
}

/// 按正向 `MacKeyMapping` 反求 macOS 修饰键应映射回的 Win/Linux USB HID 修饰键（保留左右手）。
const fn inverse_mac_target_to_hid(
    mapping: MacKeyMapping,
    target: MacModifierTarget,
    right: bool,
) -> u16 {
    if matches_target(mapping.ctrl_key, target) {
        if right {
            usage::CONTROL_RIGHT
        } else {
            usage::CONTROL_LEFT
        }
    } else if matches_target(mapping.alt_key, target) {
        if right {
            usage::ALT_RIGHT
        } else {
            usage::ALT_LEFT
        }
    } else if matches_target(mapping.win_key, target) {
        if right {
            usage::META_RIGHT
        } else {
            usage::META_LEFT
        }
    } else {
        mac_target_to_hid(target, right)
    }
}

/// 将 macOS 修饰键目标转换为 `ModifierFlags` 对应位。
const fn mac_target_to_flag(target: MacModifierTarget) -> u8 {
    match target {
        MacModifierTarget::Command => ModifierFlags::META,
        MacModifierTarget::Option => ModifierFlags::ALT,
        MacModifierTarget::Control => ModifierFlags::CTRL,
    }
}

/// 按正向 `MacKeyMapping` 反求 macOS 修饰键在 Win/Linux 侧对应的 `ModifierFlags` 位。
const fn inverse_mac_target_to_flag(mapping: MacKeyMapping, target: MacModifierTarget) -> u8 {
    if matches_target(mapping.ctrl_key, target) {
        ModifierFlags::CTRL
    } else if matches_target(mapping.alt_key, target) {
        ModifierFlags::ALT
    } else if matches_target(mapping.win_key, target) {
        ModifierFlags::META
    } else {
        mac_target_to_flag(target)
    }
}

/// 在 `const fn` 上下文中比较两个 `MacModifierTarget` 是否相等。
const fn matches_target(a: MacModifierTarget, b: MacModifierTarget) -> bool {
    matches!(
        (a, b),
        (MacModifierTarget::Command, MacModifierTarget::Command)
            | (MacModifierTarget::Option, MacModifierTarget::Option)
            | (MacModifierTarget::Control, MacModifierTarget::Control)
    )
}
