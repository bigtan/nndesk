//! 主控制台 `228px` 极简左侧导航栏：
//! - 顶部条件挂载醒目的蓝色折叠卡片 `ControlledMessageCard`（本机被远控且当前未停留在被控详情页时展示）；
//! - 中部滚动区聚焦`我的设备`与`远程协助`；
//! - 底部固定分隔常驻`设置`导航项（遵循 GPUI Kit 设计规范：导航选中态采用背景填充+字重，不加单侧竖条）。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{Icon, Sizable as _, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};
use nndesk_domain::{Device, DeviceStatus};

use crate::{
    console::{ConsoleNav, MainConsoleView, controlled_view::count_unique_controller_devices},
    theme::{
        ThemeTokens,
        ui_surface::{os_badge, status_dot},
    },
};

/// 渲染 `228px` 极简左侧导航栏。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let my_devices_expanded = view.my_devices_expanded;
    let assist_expanded = view.assist_group_expanded;
    let show_controlled_card =
        !view.incoming_controllers.is_empty() && view.active_nav != ConsoleNav::BeingControlled;
    let controlled_count = count_unique_controller_devices(&view.incoming_controllers);
    let has_actionable_update = view.update_status.has_actionable_update();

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
            let active_sessions = view.bridge.active_session_count(&device.id);
            device_group = device_group.child(device_nav_item(
                device,
                selected,
                active_sessions,
                theme,
                cx,
            ));
        }
        device_group = device_group.child(static_nav_item(
            "sidebar-nav-all-devices",
            IconName::LayoutGrid,
            "全部设备",
            view.active_nav == ConsoleNav::AllDevices,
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
                theme,
                cx.listener(|view, _, _, cx| view.select_nav(ConsoleNav::QuickAssist, cx)),
            ))
            .child(static_nav_item(
                "sidebar-nav-favorites",
                IconName::Star,
                "收藏设备",
                view.active_nav == ConsoleNav::Favorites,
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
                .when(show_controlled_card, |scroll| {
                    scroll.child(render_controlled_message_card(controlled_count, theme, cx))
                })
                .child(device_group)
                .child(assist_group),
        )
        .child(
            div()
                .flex_shrink_0()
                .px(px(10.0))
                .py(px(8.0))
                .border_t_1()
                .border_color(theme.border)
                .child(render_static_nav_item(
                    StaticNavItemSpec {
                        id: "sidebar-nav-settings",
                        icon: IconName::Settings,
                        title: "设置",
                        selected: view.active_nav == ConsoleNav::Settings,
                        show_badge: has_actionable_update,
                        tooltip: has_actionable_update.then_some("应用设置（发现新版本）"),
                        bottom_gap: false,
                    },
                    theme,
                    cx.listener(|view, _, _, cx| view.toggle_settings_nav(cx)),
                )),
        )
        .into_any_element()
}

/// 渲染侧栏最顶部的蓝色折叠提示卡片（本机被远控中且详情页已收起时展示，点击展开「本机被控中」主视图）。
fn render_controlled_message_card(
    count: usize,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    div()
        .id("sidebar-controlled-card")
        .mb(px(12.0))
        .px(px(12.0))
        .py(px(10.0))
        .rounded(theme.radius_panel)
        .bg(theme.accent)
        .text_color(theme.primary_foreground)
        .cursor_pointer()
        .hover(move |s| s.opacity(0.92))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .on_click(cx.listener(|view, _, _, cx| {
            view.open_being_controlled_view(cx);
        }))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(Icon::new(IconName::Shield).size(px(14.0)))
                        .child("本机被控中"),
                )
                .child(Icon::new(IconName::Maximize2).size(px(13.0))),
        )
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.primary_foreground.opacity(0.9))
                .truncate()
                .child(format!("当前有 {count} 台设备正在控制此电脑")),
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

/// 渲染单台设备侧栏导航项：在线/离线点、原创几何 OS 图标、设备名与活跃连接数小角标。
fn device_nav_item(
    device: &Device,
    selected: bool,
    active_sessions: usize,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = device.id;
    let online = device.status == DeviceStatus::Online;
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
        .child(status_dot(theme, online))
        .child(os_badge(theme, device.os, online))
        .child(div().flex_1().min_w_0().truncate().child(label))
        .when(active_sessions > 0, |item| {
            item.child(
                div()
                    .min_w(px(18.0))
                    .h(px(18.0))
                    .px(px(5.0))
                    .flex_shrink_0()
                    .rounded(px(5.0))
                    .bg(theme.accent_soft)
                    .text_color(theme.accent)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(active_sessions.to_string()),
            )
        })
        .into_any_element()
}

/// 固定功能导航项配置参数，收口图标、选中态与可选的新版本提示圆点，避免多位置参数。
struct StaticNavItemSpec {
    id: &'static str,
    icon: IconName,
    title: &'static str,
    selected: bool,
    show_badge: bool,
    tooltip: Option<&'static str>,
    bottom_gap: bool,
}

/// 渲染固定功能导航项（如`全部设备`、`开始协助`、`收藏设备`）。
fn static_nav_item(
    id: &'static str,
    icon: IconName,
    title: &'static str,
    selected: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    render_static_nav_item(
        StaticNavItemSpec {
            id,
            icon,
            title,
            selected,
            show_badge: false,
            tooltip: None,
            bottom_gap: true,
        },
        theme,
        on_click,
    )
}

/// 渲染带可选行尾更新提示圆点与提示气泡的固定导航项（用于承载唯一「设置」入口的新版本提醒闭环）。
fn render_static_nav_item(
    spec: StaticNavItemSpec,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(spec.id)
        .relative()
        .h(theme.metrics.nav_item_height)
        .when(spec.bottom_gap, |item| item.mb(px(2.0)))
        .px(px(10.0))
        .rounded(theme.radius_ctrl)
        .flex()
        .items_center()
        .gap(px(9.0))
        .text_size(theme.text_sm)
        .text_color(theme.foreground)
        .when(spec.selected, |item| {
            item.bg(theme.selected).font_weight(FontWeight::SEMIBOLD)
        })
        .when(!spec.selected, |item| {
            item.hover(move |style| style.bg(theme.hover))
        })
        .when_some(spec.tooltip, |item, tip| {
            let shared = SharedString::from(tip);
            item.tooltip(move |window, cx| Tooltip::new(shared.clone()).build(window, cx))
        })
        .on_click(on_click)
        .child(Icon::new(spec.icon).small().text_color(theme.accent))
        .child(div().flex_1().min_w_0().truncate().child(spec.title))
        .when(spec.show_badge, |item| {
            item.child(
                div()
                    .w(px(6.0))
                    .h(px(6.0))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(theme.accent),
            )
        })
        .into_any_element()
}
