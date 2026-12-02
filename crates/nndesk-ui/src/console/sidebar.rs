//! 主控制台 `228px` 左侧导航栏：`我的设备`、`远程协助`与底部固定`设置`入口。
//!
//! 选中设备使用整行 `selected` 底色 + 左侧 `3px` 圆角强调条，全部列表项绑定稳定领域 ID。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{Icon, Sizable as _},
    div,
    prelude::*,
    px,
};
use nndesk_domain::{Device, DeviceDiscoverySource, DeviceStatus};

use crate::{
    console::{ConsoleNav, MainConsoleView},
    theme::{
        ThemeTokens,
        ui_surface::{os_badge, soft_tag, status_dot},
    },
};

/// 渲染 `228px` 左侧导航栏，包含滚动设备分组与底部固定设置区。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let my_devices_expanded = view.my_devices_expanded;
    let assist_expanded = view.assist_group_expanded;

    let mut device_group = div().flex().flex_col().mb(px(16.0)).child(group_header(
        "sidebar-group-devices",
        IconName::Monitor,
        "我的设备",
        my_devices_expanded,
        theme,
        cx.listener(|view, _, _, cx| {
            view.my_devices_expanded = !view.my_devices_expanded;
            cx.notify();
        }),
    ));

    if my_devices_expanded {
        for device in &view.devices {
            let selected = view.active_nav == ConsoleNav::Device(device.id);
            device_group = device_group.child(device_nav_item(device, selected, theme, cx));
        }
        device_group = device_group.child(static_nav_item(
            "sidebar-nav-all-devices",
            IconName::LayoutGrid,
            "全部设备",
            view.active_nav == ConsoleNav::AllDevices,
            true,
            theme,
            cx.listener(|view, _, _, cx| view.select_nav(ConsoleNav::AllDevices, cx)),
        ));
    }

    let mut assist_group = div().flex().flex_col().mb(px(16.0)).child(group_header(
        "sidebar-group-assist",
        IconName::Users,
        "远程协助",
        assist_expanded,
        theme,
        cx.listener(|view, _, _, cx| {
            view.assist_group_expanded = !view.assist_group_expanded;
            cx.notify();
        }),
    ));

    if assist_expanded {
        assist_group = assist_group
            .child(static_nav_item(
                "sidebar-nav-quick-assist",
                IconName::Link2,
                "开始协助",
                view.active_nav == ConsoleNav::QuickAssist,
                true,
                theme,
                cx.listener(|view, _, _, cx| view.select_nav(ConsoleNav::QuickAssist, cx)),
            ))
            .child(static_nav_item(
                "sidebar-nav-favorites",
                IconName::Star,
                "收藏设备",
                view.active_nav == ConsoleNav::Favorites,
                true,
                theme,
                cx.listener(|view, _, _, cx| view.select_nav(ConsoleNav::Favorites, cx)),
            ));
    }

    div()
        .id("console-sidebar")
        .w(theme.metrics.sidebar_width)
        .h_full()
        .flex_shrink_0()
        .bg(theme.sidebar)
        .border_r_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .child(
            div()
                .id("console-sidebar-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(10.0))
                .py(px(12.0))
                .child(device_group)
                .child(assist_group),
        )
        .child(
            div()
                .border_t_1()
                .border_color(theme.border)
                .px(px(10.0))
                .py(px(8.0))
                .child(static_nav_item(
                    "sidebar-nav-settings",
                    IconName::Settings,
                    "设置",
                    view.active_nav == ConsoleNav::Settings,
                    false,
                    theme,
                    cx.listener(|view, _, _, cx| view.select_nav(ConsoleNav::Settings, cx)),
                )),
        )
        .into_any_element()
}

/// 渲染侧栏可折叠分组标题行。
fn group_header(
    id: &'static str,
    icon: IconName,
    title: &'static str,
    expanded: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .px(px(8.0))
        .pt(px(4.0))
        .pb(px(6.0))
        .flex()
        .items_center()
        .justify_between()
        .cursor_pointer()
        .text_size(theme.text_xs)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.muted)
        .on_click(on_click)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.0))
                .child(Icon::new(icon).size(theme.metrics.icon_size_sm))
                .child(title),
        )
        .child(
            Icon::new(if expanded {
                IconName::ChevronUp
            } else {
                IconName::ChevronDown
            })
            .size(px(12.0)),
        )
        .into_any_element()
}

/// 渲染单台设备侧栏导航项，包含在线/离线点、OS 徽标、设备名、`LAN/P2P` 轻标签与左侧 3px 强调条。
fn device_nav_item(
    device: &Device,
    selected: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = device.id;
    let online = device.status == DeviceStatus::Online;
    let route_tag = device_route_tag(device);
    let label = SharedString::from(device.name.clone());
    let stable_id = SharedString::from(format!("sidebar-device-{}", device.id));

    div()
        .id(stable_id)
        .relative()
        .h(theme.metrics.nav_item_height)
        .mb(px(2.0))
        .px(px(10.0))
        .rounded(theme.radius_ctrl)
        .flex()
        .items_center()
        .gap(px(9.0))
        .cursor_pointer()
        .text_size(theme.text_sm)
        .text_color(if online {
            theme.foreground
        } else {
            theme.subtle
        })
        .when(selected, |item| {
            item.bg(theme.selected).font_weight(FontWeight::SEMIBOLD)
        })
        .when(!selected, |item| {
            item.hover(move |style| style.bg(theme.hover))
        })
        .on_click(cx.listener(move |view, _, _, cx| {
            view.select_nav(ConsoleNav::Device(device_id), cx);
        }))
        .when(selected, |item| item.child(selected_indicator_bar(theme)))
        .child(status_dot(theme, online))
        .child(os_badge(theme, device.os, online))
        .child(div().flex_1().min_w_0().truncate().child(label))
        .when_some(route_tag, |item, tag| item.child(soft_tag(theme, tag)))
        .into_any_element()
}

/// 渲染固定功能导航项（如`全部设备`、`开始协助`、`收藏设备`、`设置`）。
fn static_nav_item(
    id: &'static str,
    icon: IconName,
    title: &'static str,
    selected: bool,
    accent_icon: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let icon_color = if accent_icon {
        theme.accent
    } else {
        theme.muted
    };

    div()
        .id(id)
        .relative()
        .h(theme.metrics.nav_item_height)
        .mb(px(2.0))
        .px(px(10.0))
        .rounded(theme.radius_ctrl)
        .flex()
        .items_center()
        .gap(px(9.0))
        .cursor_pointer()
        .text_size(theme.text_sm)
        .text_color(theme.foreground)
        .when(selected, |item| {
            item.bg(theme.selected).font_weight(FontWeight::SEMIBOLD)
        })
        .when(!selected, |item| {
            item.hover(move |style| style.bg(theme.hover))
        })
        .on_click(on_click)
        .when(selected, |item| item.child(selected_indicator_bar(theme)))
        .child(Icon::new(icon).small().text_color(icon_color))
        .child(div().flex_1().min_w_0().truncate().child(title))
        .into_any_element()
}

/// 渲染选中态左侧 `3px` 圆角强调竖条。
fn selected_indicator_bar(theme: ThemeTokens) -> AnyElement {
    div()
        .absolute()
        .left_0()
        .top(px(8.0))
        .bottom(px(8.0))
        .w(px(3.0))
        .rounded_r(px(3.0))
        .bg(theme.accent)
        .into_any_element()
}

/// 按设备真实在线状态与发现/局域网地址返回轻量路由标签，离线设备不展示误导性连通标签。
fn device_route_tag(device: &Device) -> Option<&'static str> {
    if device.status != DeviceStatus::Online {
        return None;
    }
    if device.discovery_source == DeviceDiscoverySource::LanMdns || !device.lan_addresses.is_empty()
    {
        Some("LAN")
    } else {
        Some("P2P")
    }
}
