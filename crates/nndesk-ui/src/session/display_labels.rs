//! 远程会话显示器页签与控制中心标题纯函数格式化：消费 EDID `model_name`、Win32 设备名清洗、
//! 虚拟屏生命周期归属（常驻 / 临时 / 外部 / 独占）与宿主可移除权限投影。
//!
//! @author kongweiguang

use nndesk_application::DisplayDescriptor;
use nndesk_domain::{VirtualDisplayControlModel, VirtualDisplayLifetime};

/// 单块显示器的统一命名与生命周期解析结果（顶栏页签、显示器选择器与控制中心屏幕列表共享同一真值）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedDisplayLabel {
    pub display_id: u16,
    pub title: String,
    pub is_virtual: bool,
    pub is_exclusive_virtual: bool,
    pub virtual_lifetime: Option<VirtualDisplayLifetime>,
    pub removable: bool,
    pub physical_ordinal: Option<usize>,
    pub virtual_ordinal: Option<usize>,
}

/// 虚拟屏页签及屏幕列表关闭按钮（`×`）的可用性与诚实提示文案决策。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VirtualCloseButtonState {
    pub visible: bool,
    pub enabled: bool,
    pub tooltip: &'static str,
}

/// 宿主机当前拓扑中虚拟显示器生命周期分布摘要，驱动控制中心与顶栏菜单的恢复/清理动作可见性。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VirtualDisplayLifetimeSummary {
    pub has_any_virtual: bool,
    pub has_ephemeral: bool,
    pub has_resident: bool,
    pub has_external: bool,
    pub has_removable: bool,
}

/// 统计当前显示器拓扑中各类生命周期虚拟屏的分布，供 UI 诚实决定恢复/清空按钮展示。
pub fn summarize_virtual_display_lifetimes(
    displays: &[DisplayDescriptor],
) -> VirtualDisplayLifetimeSummary {
    let mut summary = VirtualDisplayLifetimeSummary::default();
    for disp in displays {
        if !disp.is_virtual {
            continue;
        }
        summary.has_any_virtual = true;
        if disp.removable && disp.virtual_lifetime != Some(VirtualDisplayLifetime::External) {
            summary.has_removable = true;
        }
        match disp.virtual_lifetime {
            Some(VirtualDisplayLifetime::Resident) => summary.has_resident = true,
            Some(VirtualDisplayLifetime::External) => summary.has_external = true,
            Some(VirtualDisplayLifetime::SessionEphemeral)
            | Some(VirtualDisplayLifetime::PrivacyOverlay)
            | None => summary.has_ephemeral = true,
        }
    }
    summary
}

/// 返回虚拟显示器生命周期对应的紧凑徽章文案（非虚拟屏或未标注时返回 `None`）。
pub const fn virtual_lifetime_badge(
    lifetime: Option<VirtualDisplayLifetime>,
) -> Option<&'static str> {
    match lifetime {
        Some(VirtualDisplayLifetime::Resident) => Some("常驻"),
        Some(VirtualDisplayLifetime::SessionEphemeral) => Some("临时"),
        Some(VirtualDisplayLifetime::External) => Some("外部"),
        Some(VirtualDisplayLifetime::PrivacyOverlay) => Some("独占"),
        None => None,
    }
}

/// 返回虚拟显示器生命周期对应的完整中文标签，供 Tooltip 与控制中心屏幕清单展示。
pub const fn virtual_lifetime_label(
    lifetime: Option<VirtualDisplayLifetime>,
) -> Option<&'static str> {
    match lifetime {
        Some(VirtualDisplayLifetime::Resident) => Some("常驻虚拟屏"),
        Some(VirtualDisplayLifetime::SessionEphemeral) => Some("临时虚拟屏"),
        Some(VirtualDisplayLifetime::External) => Some("外部虚拟屏"),
        Some(VirtualDisplayLifetime::PrivacyOverlay) => Some("独占虚拟屏"),
        None => None,
    }
}

/// 根据宿主机权威下发的 `virtual_lifetime`、`removable` 与驱动控制模型解析虚拟屏关闭按钮状态。
pub fn resolve_virtual_close_button_state(
    display: &DisplayDescriptor,
    is_exclusive: bool,
    control_model: VirtualDisplayControlModel,
) -> VirtualCloseButtonState {
    if !display.is_virtual {
        return VirtualCloseButtonState {
            visible: false,
            enabled: false,
            tooltip: "",
        };
    }
    if is_exclusive {
        return VirtualCloseButtonState {
            visible: true,
            enabled: true,
            tooltip: "退出独占虚拟屏",
        };
    }
    if display.virtual_lifetime == Some(VirtualDisplayLifetime::External) {
        return VirtualCloseButtonState {
            visible: true,
            enabled: false,
            tooltip: "外部虚拟屏由其他软件或系统管理，无法在此移除",
        };
    }
    if !display.removable {
        return VirtualCloseButtonState {
            visible: true,
            enabled: false,
            tooltip: "宿主当前限制移除此虚拟屏（可能为唯一可用显示输出）",
        };
    }
    let tooltip = match (display.virtual_lifetime, control_model) {
        (Some(VirtualDisplayLifetime::Resident), VirtualDisplayControlModel::CountBasedPool) => {
            "移除此常驻虚拟屏（计数池模式可能刷新虚拟屏拓扑）"
        }
        (Some(VirtualDisplayLifetime::Resident), VirtualDisplayControlModel::IndexedPerMonitor) => {
            "移除此常驻虚拟屏"
        }
        (_, VirtualDisplayControlModel::CountBasedPool) => {
            "销毁此虚拟屏（计数池模式可能刷新虚拟屏拓扑）"
        }
        (_, VirtualDisplayControlModel::IndexedPerMonitor) => "销毁此虚拟屏",
    };
    VirtualCloseButtonState {
        visible: true,
        enabled: true,
        tooltip,
    }
}

/// 拓扑未下发前提供基础主屏占位标签；拓扑到达后按真实显示器清单渲染。
pub fn effective_display_tabs(displays: &[DisplayDescriptor]) -> Vec<DisplayDescriptor> {
    if !displays.is_empty() {
        return displays.to_vec();
    }
    vec![DisplayDescriptor::default()]
}

/// 保留按物理屏数量判断的公开契约，兼容旧宿主未命名的独占屏。
pub fn is_exclusive_virtual_display(display: &DisplayDescriptor, physical_count: usize) -> bool {
    display.is_virtual
        && (physical_count == 0
            || display.name.contains("独占虚拟屏")
            || display.name.contains("超级屏"))
}

/// 优先依据宿主机权威标注的 `virtual_lifetime` 判断是否为独占虚拟屏；旧宿主未标注时再回退拓扑启发式。
pub(in crate::session) fn is_exclusive_in_topology(
    display: &DisplayDescriptor,
    displays: &[DisplayDescriptor],
) -> bool {
    if !display.is_virtual {
        return false;
    }
    match display.virtual_lifetime {
        Some(VirtualDisplayLifetime::PrivacyOverlay) => true,
        Some(
            VirtualDisplayLifetime::Resident
            | VirtualDisplayLifetime::SessionEphemeral
            | VirtualDisplayLifetime::External,
        ) => false,
        None => {
            let physical_count = displays.iter().filter(|item| !item.is_virtual).count();
            (physical_count > 0 || displays.len() == 1)
                && is_exclusive_virtual_display(display, physical_count)
        }
    }
}

/// 顶栏和控制中心共享同一拓扑判定，避免同一屏幕在不同入口显示不同名称或执行不同关闭动作。
pub fn resolve_display_labels(displays: &[DisplayDescriptor]) -> Vec<ResolvedDisplayLabel> {
    let mut physical_ordinal = 0usize;
    let mut virtual_ordinal = 0usize;

    displays
        .iter()
        .map(|display| {
            let (phys_ord, virt_ord, list_index) = if display.is_virtual {
                virtual_ordinal += 1;
                (None, Some(virtual_ordinal), 0)
            } else {
                let idx = physical_ordinal;
                physical_ordinal += 1;
                (Some(idx + 1), None, idx)
            };
            let is_exclusive = is_exclusive_in_topology(display, displays);
            let title =
                format_display_tab_title(display, list_index, virt_ord.unwrap_or(0), is_exclusive);
            ResolvedDisplayLabel {
                display_id: display.id,
                title,
                is_virtual: display.is_virtual,
                is_exclusive_virtual: is_exclusive,
                virtual_lifetime: display.virtual_lifetime,
                removable: display.removable,
                physical_ordinal: phys_ord,
                virtual_ordinal: virt_ord,
            }
        })
        .collect()
}

/// 按多屏上下文生成页签标题：
/// - 独占虚拟屏：`独占虚拟屏`
/// - 扩展虚拟屏：`虚拟屏 1`、`虚拟屏 2`…
/// - 物理屏：含 EDID 型号时展示 `显示屏 1 (Q27G2G3R4B)`，无型号时展示 `显示屏 1`。
pub fn format_display_tab_title(
    display: &DisplayDescriptor,
    list_index: usize,
    virtual_ordinal: usize,
    is_exclusive_virtual: bool,
) -> String {
    if is_exclusive_virtual {
        return "独占虚拟屏".to_owned();
    }
    if display.is_virtual {
        return format!("虚拟屏 {}", virtual_ordinal.max(1));
    }
    let base = display_tab_label(display);
    if base.starts_with("显示屏 ") {
        return base;
    }
    let num = list_index.saturating_add(1);
    format!("显示屏 {num} ({base})")
}

/// 格式化单块显示器友好标签：虚拟屏默认返回 `独占虚拟屏`，Win32 内核路径 `\\.\DISPLAY<N>` 及通用占位名
/// （`显示器` / `显示器 N` / `显示屏 N` / `Display N` / `Monitor N`）统一归一化为 `显示屏 <N>`，
/// 若协议上报真实 EDID `model_name` 或名称尾部附带型号则拼接为 `显示屏 <N> (<型号>)`。
pub fn display_tab_label(display: &DisplayDescriptor) -> String {
    if display.is_virtual {
        if let Some(rest) = display.name.trim().strip_prefix("虚拟屏") {
            let suffix = rest.trim();
            if !suffix.is_empty() {
                return format!("虚拟屏 {suffix}");
            }
        }
        return "独占虚拟屏".to_owned();
    }
    let edid_model = display
        .model_name
        .as_deref()
        .and_then(extract_clean_model_suffix);
    let trimmed = display.name.trim();
    if let Some((num, tail)) = parse_generic_display_name(trimmed, display.id) {
        if let Some(model) = edid_model.or_else(|| extract_clean_model_suffix(tail)) {
            return format!("显示屏 {num} ({model})");
        }
        return format!("显示屏 {num}");
    }
    edid_model.unwrap_or(trimmed).to_owned()
}

/// 识别空白、Win32 设备路径及中英文通用占位显示器名（`显示器` / `显示器 N` / `显示屏 N` / `Display N` / `Monitor N`），
/// 提取展示序号与可能附带在名称尾部的型号后缀。
fn parse_generic_display_name(trimmed: &str, fallback_id: u16) -> Option<(String, &str)> {
    let fallback_num = || fallback_id.saturating_add(1).to_string();
    if trimmed.is_empty() || is_generic_pnp_placeholder(trimmed) {
        return Some((fallback_num(), ""));
    }

    let lower = trimmed.to_ascii_lowercase();
    if let Some(prefix_len) = lower
        .strip_prefix(r"\\.\display")
        .map(|r| trimmed.len() - r.len())
        .or_else(|| {
            lower
                .strip_prefix(r"\\?\display")
                .map(|r| trimmed.len() - r.len())
        })
    {
        let after = trimmed[prefix_len..].trim_start();
        let digits: String = after.chars().take_while(|ch| ch.is_ascii_digit()).collect();
        let num = if digits.is_empty() {
            fallback_num()
        } else {
            digits.clone()
        };
        let tail = after[digits.len()..].trim();
        let clean_tail = if tail.starts_with('\\') { "" } else { tail };
        return Some((num, clean_tail));
    }

    if let Some(rest) = trimmed
        .strip_prefix("显示器")
        .or_else(|| trimmed.strip_prefix("显示屏"))
    {
        return parse_placeholder_ordinal_and_tail(rest, fallback_id);
    }

    for ascii_prefix in ["display", "monitor"] {
        if trimmed.len() >= ascii_prefix.len()
            && trimmed.is_char_boundary(ascii_prefix.len())
            && trimmed[..ascii_prefix.len()].eq_ignore_ascii_case(ascii_prefix)
        {
            return parse_placeholder_ordinal_and_tail(&trimmed[ascii_prefix.len()..], fallback_id);
        }
    }

    None
}

/// 解析通用前缀之后的序号与括号后缀；若紧跟普通字母词根（如 `DisplayPort-1`）则判定为非占位名。
fn parse_placeholder_ordinal_and_tail(rest: &str, fallback_id: u16) -> Option<(String, &str)> {
    if !rest.is_empty()
        && !rest.starts_with(|c: char| {
            c.is_whitespace() || c.is_ascii_digit() || matches!(c, '#' | '-' | '_' | '(' | '（')
        })
    {
        return None;
    }
    let after_sep =
        rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '#' | '-' | '_'));
    let digits: String = after_sep
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    let tail = after_sep[digits.len()..].trim();
    if !tail.is_empty() && !tail.starts_with(['(', '（', '-', '·', ':']) {
        return None;
    }
    let num = if digits.is_empty() {
        fallback_id.saturating_add(1).to_string()
    } else {
        digits
    };
    Some((num, tail))
}

/// 判断字符串是否为操作系统通用即插即用监视器占位词。
fn is_generic_pnp_placeholder(raw: &str) -> bool {
    raw.eq_ignore_ascii_case("generic pnp monitor")
        || raw.eq_ignore_ascii_case("generic non-pnp monitor")
        || raw.eq_ignore_ascii_case("default monitor")
        || raw == "通用即插即用监视器"
        || raw == "通用非即插即用监视器"
}

/// 从 EDID 字段或设备名尾部提取干净的真实显示器型号（剔除空括号、通用 PnP 与纯序号占位词）。
fn extract_clean_model_suffix(raw: &str) -> Option<&str> {
    let trimmed = raw
        .trim()
        .trim_start_matches(['-', '·', ':'])
        .trim()
        .trim_start_matches(['(', '（'])
        .trim_end_matches([')', '）'])
        .trim();
    if trimmed.is_empty()
        || is_generic_pnp_placeholder(trimmed)
        || parse_generic_display_name(trimmed, 0).is_some_and(|(_, tail)| tail.is_empty())
    {
        None
    } else {
        Some(trimmed)
    }
}
