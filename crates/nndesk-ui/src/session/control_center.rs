//! 控制中心 11 项主悬浮菜单状态与入口渲染，严格对齐 `design.md` §2.2 与交互原型。
//!
//! 左侧二级级联子菜单拆分在 `control_center_submenus.rs`，保持单文件简洁高内聚。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, MouseButton, SharedString, Window, assets::IconName, div, prelude::*, px,
};

use crate::{
    session::{
        RemoteSessionView,
        control_center_submenus::render_submenu,
        input_bridge::{LocalShortcutAction, current_local_os, format_local_shortcut},
    },
    theme::{
        ThemeTokens,
        ui_popup::{menu_item_row, popup_divider, popup_surface},
        ui_surface::{control_center_right_offset_px, visible_window_control_count},
    },
};

/// 控制中心 11 项主菜单枚举（与原型和 `design.md` §2.2 逐项对应）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlCenterEntry {
    VirtualDisplay,
    NextDisplay,
    Quality,
    Window,
    Audio,
    Security,
    Peripherals,
    Tools,
    More,
    Fullscreen,
    Disconnect,
}

impl ControlCenterEntry {
    /// 返回主菜单固定有序列表，用于键盘上下循环导航。
    pub const ALL: [Self; 11] = [
        Self::VirtualDisplay,
        Self::NextDisplay,
        Self::Quality,
        Self::Window,
        Self::Audio,
        Self::Security,
        Self::Peripherals,
        Self::Tools,
        Self::More,
        Self::Fullscreen,
        Self::Disconnect,
    ];

    /// 返回主菜单项在列表中的行序，供左侧二级级联子菜单计算垂直对齐偏移。
    pub fn row_index(self) -> usize {
        Self::ALL.iter().position(|item| *item == self).unwrap_or(0)
    }

    /// 判断当前主菜单项是否拥有左侧二级级联子菜单。
    pub const fn has_submenu(self) -> bool {
        matches!(
            self,
            Self::VirtualDisplay
                | Self::Quality
                | Self::Window
                | Self::Audio
                | Self::Security
                | Self::Peripherals
                | Self::Tools
                | Self::More
        )
    }
}

/// 控制中心弹出菜单的瞬态交互状态（不持久化）。
#[derive(Clone, Debug, Default)]
pub struct ControlCenterState {
    pub open: bool,
    pub active_index: usize,
    pub open_submenu: Option<ControlCenterEntry>,
}

impl ControlCenterState {
    /// 打开控制中心并重置默认焦点项。
    pub fn open_menu(&mut self) {
        self.open = true;
        self.active_index = 0;
        self.open_submenu = None;
    }

    /// 关闭控制中心及所有二级子菜单。
    pub fn close_menu(&mut self) {
        self.open = false;
        self.open_submenu = None;
    }

    /// 上下移动主菜单高亮索引，自动展开带子菜单项的左侧级联面板。
    pub fn move_selection(&mut self, delta: isize) {
        let len = ControlCenterEntry::ALL.len() as isize;
        let next = (self.active_index as isize + delta).rem_euclid(len) as usize;
        self.active_index = next;
        let entry = ControlCenterEntry::ALL[next];
        self.open_submenu = entry.has_submenu().then_some(entry);
    }

    /// 返回当前高亮的主菜单条目。
    pub fn active_entry(&self) -> ControlCenterEntry {
        ControlCenterEntry::ALL[self.active_index % ControlCenterEntry::ALL.len()]
    }
}

/// 计算左侧二级级联子菜单相对主菜单顶部的垂直偏移，锚定当前悬停行并做底部防溢出钳制。
pub fn submenu_top_offset(entry: ControlCenterEntry, theme: ThemeTokens) -> gpui_kit::Pixels {
    let row_h = f32::from(theme.metrics.cc_item_height);
    let raw = entry.row_index() as f32 * row_h;
    // 主菜单总高约 11 * 34 + 分隔与内边距 ≈ 396px，子菜单最大高约 270px，按条目特性做防溢出钳制
    let max_offset = match entry {
        ControlCenterEntry::Quality => row_h * 3.0,
        ControlCenterEntry::Window | ControlCenterEntry::Security | ControlCenterEntry::Tools => {
            row_h * 5.0
        }
        _ => row_h * 6.5,
    };
    px(raw.min(max_offset))
}

/// 渲染控制中心主弹出菜单（宽 `248px`，右缘紧贴 `控制中心` 胶囊）及其左侧二级级联子菜单（宽 `236px`）。
pub fn render(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let top_offset = if view.fullscreen_hud.is_active() {
        px(44.0)
    } else {
        px(40.0)
    };
    let right_offset = px(control_center_right_offset_px(
        current_local_os(),
        view.fullscreen_hud.is_active(),
        f32::from(theme.metrics.window_control_width),
        visible_window_control_count(window),
    ));
    let active_entry = view.control_center.active_entry();
    let submenu_entry = view.control_center.open_submenu;

    let mut menu = popup_surface(theme, theme.metrics.cc_menu_width);
    for (idx, entry) in ControlCenterEntry::ALL.iter().copied().enumerate() {
        if entry == ControlCenterEntry::Fullscreen {
            menu = menu.child(popup_divider(theme));
        }
        let highlighted =
            entry == active_entry && (submenu_entry == Some(entry) || !entry.has_submenu());
        menu = menu.child(render_main_entry(idx, entry, highlighted, theme, cx));
    }

    div()
        .id("session-control-center-popover")
        .absolute()
        .top(top_offset)
        .right(right_offset)
        .flex()
        .flex_row()
        .items_start()
        .gap(px(6.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .when_some(submenu_entry, |container, entry| {
            container.child(
                div()
                    .mt(submenu_top_offset(entry, theme))
                    .child(render_submenu(view, entry, theme, cx)),
            )
        })
        .child(menu)
        .into_any_element()
}

/// 渲染控制中心主菜单单行条目，绑定悬停展开子菜单与直接点击动作。
fn render_main_entry(
    idx: usize,
    entry: ControlCenterEntry,
    highlighted: bool,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let (id, icon, label, trailing, danger) = match entry {
        ControlCenterEntry::VirtualDisplay => (
            "cc-item-vdisplay",
            IconName::MonitorPlay,
            "显示器 / 超级屏",
            Some("›"),
            false,
        ),
        ControlCenterEntry::NextDisplay => (
            "cc-item-next-display",
            IconName::Monitor,
            "切换下一个屏幕",
            Some(format_local_shortcut(LocalShortcutAction::NextDisplay)),
            false,
        ),
        ControlCenterEntry::Quality => (
            "cc-item-quality",
            IconName::SlidersHorizontal,
            "画质",
            Some("›"),
            false,
        ),
        ControlCenterEntry::Window => (
            "cc-item-window",
            IconName::AppWindow,
            "窗口",
            Some("›"),
            false,
        ),
        ControlCenterEntry::Audio => ("cc-item-audio", IconName::Volume2, "声音", Some("›"), false),
        ControlCenterEntry::Security => (
            "cc-item-security",
            IconName::Shield,
            "安全",
            Some("›"),
            false,
        ),
        ControlCenterEntry::Peripherals => (
            "cc-item-peripherals",
            IconName::Gamepad2,
            "外设",
            Some("›"),
            false,
        ),
        ControlCenterEntry::Tools => ("cc-item-tools", IconName::Wrench, "工具", Some("›"), false),
        ControlCenterEntry::More => (
            "cc-item-more",
            IconName::LayoutGrid,
            "更多",
            Some("›"),
            false,
        ),
        ControlCenterEntry::Fullscreen => (
            "cc-item-fullscreen",
            IconName::Maximize2,
            "全屏",
            Some(format_local_shortcut(LocalShortcutAction::ToggleFullscreen)),
            false,
        ),
        ControlCenterEntry::Disconnect => (
            "cc-item-disconnect",
            IconName::LogOut,
            "退出远控",
            None,
            true,
        ),
    };

    menu_item_row(
        id,
        theme,
        icon,
        label,
        trailing.map(SharedString::from),
        highlighted,
        danger,
    )
    .on_hover(cx.listener(move |view, hovered: &bool, _, cx| {
        if *hovered {
            view.control_center.active_index = idx;
            view.control_center.open_submenu = entry.has_submenu().then_some(entry);
            cx.notify();
        }
    }))
    .on_click(cx.listener(move |view, _, window, cx| match entry {
        ControlCenterEntry::NextDisplay => {
            view.switch_next_display(cx);
            view.close_control_center(cx);
        }
        ControlCenterEntry::Fullscreen => {
            view.close_control_center(cx);
            view.toggle_fullscreen(window, cx);
        }
        ControlCenterEntry::Disconnect => {
            view.close_control_center(cx);
            view.disconnect_session("用户主动退出远控", cx);
        }
        other if other.has_submenu() => {
            view.control_center.active_index = idx;
            view.control_center.open_submenu = Some(other);
            cx.notify();
        }
        _ => {}
    }))
    .into_any_element()
}
