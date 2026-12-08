//! 虚拟显示器驱动家族分类单一真值、GDI 活跃监视器筛选与 DXGI 双遍输出枚举准入规则。
//!
//! 设计背景与根因约束：
//! - 物理笔记本内屏与外接显示器的 PnP 硬件实例 ID（如 `DISPLAY\BOE0A5F\4&1a2b3idd&0&UID265988`、
//!   `MONITOR\SDD2240\...`、`MONITOR\MTT1400\...`）中经常偶然包含 `idd`、`vdd`、`sdd`、`mtt` 等短子串；
//! - 本模块作为跨 `nndesk-domain` / `nndesk-media` / `nndesk-infrastructure` 的全局唯一真值，
//!   严禁对硬件 `device_id` 做 3 字母宽泛子串匹配，仅精确匹配已知虚拟屏驱动家族签名与明确的虚拟显示器描述词组；
//! - 同时统一封装 GDI `DISPLAY_DEVICE_ACTIVE` 活跃监视器过滤及 DXGI Pass 0（硬件）+ Pass 1（软件标志虚拟屏）
//!   双遍枚举排序去重算法，彻底消除抓屏端与分辨率/DPI 控制端之间的 `display_id` 错位。
//!
//! @author kongweiguang

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

/// Microsoft Basic Render Driver 的 PCI Vendor ID。
pub const MS_BASIC_RENDER_VENDOR_ID: u32 = 0x1414;

/// Microsoft Basic Render Driver 的 PCI Device ID。
pub const MS_BASIC_RENDER_DEVICE_ID: u32 = 0x008C;

/// Win32 GDI `DISPLAY_DEVICE_ACTIVE` 状态位（`0x0000_0001`），标识监视器条目当前真实在线点亮。
pub const DISPLAY_MONITOR_ACTIVE_FLAG: u32 = 0x0000_0001;

/// 识别到的常见虚拟显示器驱动家族分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayDriverKind {
    NndeskIdd,
    SudoVda,
    GameViewerVdd,
    IddSampleOrMttVdd,
    ParsecVdd,
    OrayVdd,
    ThirdPartyVirtualDisplay,
}

impl VirtualDisplayDriverKind {
    /// 返回面向用户提示的驱动家族可读名称。
    ///
    /// 设计约束：保持与驱动健康诊断及设置页选择器文案稳定一致。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::NndeskIdd => "NNDesk Virtual Display (IddCx)",
            Self::SudoVda => "SudoVDA Virtual Display (SudoMaker)",
            Self::GameViewerVdd => "GameViewer / UU Remote Virtual Display",
            Self::IddSampleOrMttVdd => "Virtual Display Driver (IddCx/MttVDD)",
            Self::ParsecVdd => "Parsec Virtual Display Adapter",
            Self::OrayVdd => "Oray / ToDesk Virtual Display",
            Self::ThirdPartyVirtualDisplay => "第三方虚拟显示器驱动 (Amyuni/Spacedesk)",
        }
    }

    /// 返回跨持久化与 UI 下拉选择器通用的稳定驱动家族标识。
    ///
    /// 设计约束：序列化键名一旦发布不可随意更改，保证历史配置文件前向兼容。
    pub const fn stable_id(self) -> &'static str {
        match self {
            Self::NndeskIdd => "nndesk_idd",
            Self::SudoVda => "sudo_vda",
            Self::IddSampleOrMttVdd => "mtt_vdd",
            Self::ParsecVdd => "parsec_vdd",
            Self::GameViewerVdd => "gameviewer_vdd",
            Self::OrayVdd => "oray_vdd",
            Self::ThirdPartyVirtualDisplay => "third_party_vdd",
        }
    }

    /// 判断当前驱动家族是否匹配给定用户偏好选择器（支持稳定 ID、协议 ID 或中英文展示名关键字）。
    ///
    /// 设计取舍：空字符串与 `"auto"` 统一视为自动优选模式，在此处返回 `false` 交由默认优先级排序处理。
    pub fn matches_selector(self, selector: &str) -> bool {
        let lower = selector.trim().to_ascii_lowercase();
        if lower.is_empty() || lower == "auto" {
            return false;
        }
        let own_display = self.display_name().to_ascii_lowercase();
        if self.stable_id() == lower || own_display.contains(&lower) || lower.contains(&own_display)
        {
            return true;
        }
        match self {
            Self::NndeskIdd => lower.contains("nndesk"),
            Self::SudoVda => lower.contains("sudo"),
            Self::IddSampleOrMttVdd => {
                lower.contains("mtt")
                    || lower.contains("iddsample")
                    || lower.contains("mikethetech")
            }
            Self::ParsecVdd => lower.contains("parsec"),
            Self::GameViewerVdd => lower.contains("gameviewer") || lower.contains("uu"),
            Self::OrayVdd => {
                lower.contains("oray") || lower.contains("todesk") || lower.contains("sunlogin")
            }
            Self::ThirdPartyVirtualDisplay => {
                lower == "amyuni_usbmmidd_v2"
                    || lower.contains("amyuni")
                    || lower.contains("usbmmidd")
                    || lower.contains("spacedesk")
            }
        }
    }

    /// 返回驱动自动选择优先级（数值越小优先级越高）。
    ///
    /// 设计取舍：将 `SudoVda` 排在 `NndeskIdd` 之后、`IddSampleOrMttVdd` 之前，
    /// 便于主机同时存在多套虚拟屏驱动时优先利用原生动态分辨率协议。
    pub const fn priority_rank(self) -> u8 {
        match self {
            Self::NndeskIdd => 0,
            Self::SudoVda => 1,
            Self::IddSampleOrMttVdd => 2,
            Self::ParsecVdd => 3,
            Self::GameViewerVdd => 4,
            Self::OrayVdd => 5,
            Self::ThirdPartyVirtualDisplay => 6,
        }
    }
}

/// 按显示适配器/监视器描述 `device_string` 与硬件 `device_id` 精确识别虚拟显示器驱动家族。
///
/// 设计原因与安全约束：
/// - 严禁对 `device_id` 进行 `"idd"`、`"vdd"`、`"sdd"`、`"mtt"`、`"virtual"` 等短宽泛子串匹配，
///   杜绝含偶然十六进制片段或三字母面板厂商码的物理显示屏（如 `2240x1400` 笔记本内屏）被误报为超级屏；
/// - 通用虚拟屏词组（`"virtual display"` / `"virtual monitor"`）仅在可读描述 `device_string` 中匹配。
pub fn classify_virtual_driver(
    device_string: &str,
    device_id: &str,
) -> Option<VirtualDisplayDriverKind> {
    let desc = device_string.trim().to_ascii_lowercase();
    let hw_id = device_id.trim().to_ascii_lowercase();
    let has_either = |needle: &str| desc.contains(needle) || hw_id.contains(needle);

    if has_either("nndesk") && (has_either("virtual") || has_either("idd")) {
        return Some(VirtualDisplayDriverKind::NndeskIdd);
    }
    if has_either("gameviewer") || has_either("uuremote") || has_either("uu remote") {
        return Some(VirtualDisplayDriverKind::GameViewerVdd);
    }
    if has_either("parsec virtual display")
        || has_either("parsecvda")
        || hw_id.contains("parsec\\vda")
        || desc.contains("parsec vdd")
        || desc.contains("parsec idd")
        || hw_id.contains("parsec_vdd")
    {
        return Some(VirtualDisplayDriverKind::ParsecVdd);
    }
    if has_either("oray") || has_either("sunlogin") || has_either("todesk") {
        return Some(VirtualDisplayDriverKind::OrayVdd);
    }
    if has_either("sudomaker") || has_either("sudovda") {
        return Some(VirtualDisplayDriverKind::SudoVda);
    }
    if has_either("iddsampledriver")
        || has_either("mttvdd")
        || has_either("mikethetech")
        || desc.contains("vdd by mtt")
        || has_either("virtual display driver")
        || has_either("indirect display")
    {
        return Some(VirtualDisplayDriverKind::IddSampleOrMttVdd);
    }
    if has_either("spacedesk")
        || has_either("amyuni")
        || has_either("usbmmidd")
        || desc.contains("virtual display")
        || desc.contains("virtual monitor")
    {
        return Some(VirtualDisplayDriverKind::ThirdPartyVirtualDisplay);
    }
    None
}

/// 判断 DXGI 适配器是否为纯 `Microsoft Basic Render Driver` 兜底软件光栅化适配器（而非 IddCx 虚拟屏适配器）。
///
/// 设计原因：部分 IddCx 间接显示驱动携带 `DXGI_ADAPTER_FLAG_SOFTWARE`，但其描述具有明确虚拟屏签名；
/// 仅当 PCI ID 严格为 `0x1414:0x008C` 且描述不属于任何已知虚拟屏驱动时才归类为基础软件渲染器。
pub fn is_microsoft_basic_render_adapter(
    vendor_id: u32,
    device_id: u32,
    adapter_desc: &str,
) -> bool {
    vendor_id == MS_BASIC_RENDER_VENDOR_ID
        && device_id == MS_BASIC_RENDER_DEVICE_ID
        && classify_virtual_driver(adapter_desc, "").is_none()
}

/// 判定单个附着桌面的 DXGI 输出是否应纳入活跃显示器拓扑序列。
///
/// 设计取舍：
/// 1. 允许携带 `DXGI_ADAPTER_FLAG_SOFTWARE` 的 IddCx 虚拟屏适配器进入候选（于 Pass 1 扫描）；
/// 2. 严格按小写 GDI `DeviceName`（如 `\\.\display1`）去重，防止同一桌面输出被硬件与软件适配器重复认领；
/// 3. 仅当已存在其他活跃输出且当前适配器为非虚拟屏纯 `Microsoft Basic Render Driver` 时跳过冗余项，
///    同时保留无 GPU 虚拟机中 Basic Display 作为唯一主屏的兜底能力。
pub fn should_include_dxgi_adapter_output(
    vendor_id: u32,
    device_id: u32,
    _adapter_flags: u32,
    adapter_desc: &str,
    is_virtual_output: bool,
    already_claimed_device_name: bool,
    has_other_active_outputs: bool,
) -> bool {
    if already_claimed_device_name {
        return false;
    }
    if is_microsoft_basic_render_adapter(vendor_id, device_id, adapter_desc)
        && !is_virtual_output
        && has_other_active_outputs
    {
        return false;
    }
    true
}

/// GDI `EnumDisplayDevicesW(lpDevice, mon_idx, ...)` 枚举出的单条子监视器快照记录。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GdiMonitorRecord {
    pub device_string: String,
    pub device_id: String,
    pub state_flags: u32,
}

impl GdiMonitorRecord {
    /// 判断该监视器条目是否带有 `DISPLAY_DEVICE_ACTIVE`（`0x0000_0001`）活跃点亮标志。
    pub const fn is_active(&self) -> bool {
        (self.state_flags & DISPLAY_MONITOR_ACTIVE_FLAG) != 0
    }
}

/// 从指定显示输出下枚举的子监视器条目（最多扫描前 16 槽位）中筛选当前真实活跃的监视器记录。
///
/// 设计原因与约束：
/// - Windows 同一 `\\.\DISPLAYx` 下常在 `mon_idx = 0` 残留已断开或已卸载的历史虚拟监视器条目（`StateFlags` 无 `ACTIVE` 位），
///   而当前真实点亮的物理显示屏位于后续 `mon_idx` 且携带 `DISPLAY_DEVICE_ACTIVE`；
/// - 因此必须严格筛选 `is_active() == true` 的真实活跃条目，杜绝非活跃死残留条目将物理屏误染为虚拟屏。
pub fn select_active_gdi_monitor(monitors: &[GdiMonitorRecord]) -> Option<&GdiMonitorRecord> {
    monitors.iter().take(16).find(|record| record.is_active())
}

/// 供 DXGI 双遍枚举排序去重算法消费的单条已附着桌面输出原始元数据。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DxgiRawOutputMeta {
    pub device_name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub adapter_flags: u32,
    pub adapter_desc: String,
    pub is_software_adapter: bool,
    pub is_virtual_output: bool,
}

/// 按与 `win_dxgi_enum` 完全一致的双遍规则生成活跃 DXGI 显示输出 `DeviceName` 序列。
///
/// 排序与去重契约：
/// - Pass 0（`is_software_adapter == false`）：按硬件适配器与输出枚举顺序纳入所有物理/硬件渲染活跃输出，保持 `0..k` 稳定编号；
/// - Pass 1（`is_software_adapter == true`）：纳入携带软件标志的 IddCx 虚拟屏输出，排除已有其他输出时的纯
///   `Microsoft Basic Render Driver (0x1414:0x008C)`，并按小写 `DeviceName` 全局去重，保证抓屏与切分辨率 1:1 对齐。
pub fn select_two_pass_dxgi_device_names(raw_outputs: &[DxgiRawOutputMeta]) -> Vec<String> {
    let mut names = Vec::new();
    let mut claimed = HashSet::<String>::new();
    for software_pass in [false, true] {
        for item in raw_outputs {
            if item.is_software_adapter != software_pass {
                continue;
            }
            let key = item.device_name.trim().to_ascii_lowercase();
            if key.is_empty() {
                continue;
            }
            if should_include_dxgi_adapter_output(
                item.vendor_id,
                item.device_id,
                item.adapter_flags,
                &item.adapter_desc,
                item.is_virtual_output,
                claimed.contains(&key),
                !names.is_empty(),
            ) {
                claimed.insert(key);
                names.push(item.device_name.clone());
            }
        }
    }
    names
}
