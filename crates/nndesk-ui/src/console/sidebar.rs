//! 主控制台 `228px` 极简左侧导航栏（Apple 原生工作台美学，纯粹聚焦设备与连接）：
//! - 顶部条件挂载「本机被控中」状态提示卡（本机被远控且当前未停留在被控详情页时展示）；
//! - 顶层扁平主导航：`全部设备`（带在线/总计轻量计数）与 `快速连接`；
//! - 中部可滚动区：`设备` 分组（可折叠，展示在线状态、原创几何 OS 图标、真实设备名与活跃会话角标）；
//! - 底部细顶线轻量本机 P2P 节点状态栏（一键直达「快速连接」查看连接凭证；设置入口已移至顶部标题栏）。
//!
//! 遵循 GPUI Kit 设计规范：导航选中态采用柔和背景填充 + 字重区分，不加单侧竖条。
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

/// 左侧栏顶层主导航固定标签顺序（扁平直达，不含收藏与设置），供外置测试核验导航信息架构。
pub const SIDEBAR_PRIMARY_NAV_LABELS: [&str; 2] = ["全部设备", "快速连接"];

/// 渲染 `228px` 极简左侧导航栏。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let devices_expanded = view.my_devices_expanded;
    let show_controlled_card =
        !view.incoming_controllers.is_empty() && view.active_nav != ConsoleNav::BeingControlled;
    let controlled_count = count_unique_controller_devices(&view.incoming_controllers);

    let local_endpoint = &view.node_status.endpoint_id;
    let remote_devices: Vec<&Device> = view
        .devices
        .iter()
        .filter(|device| &device.endpoint_id != local_endpoint)
        .collect();
    let remote_online = remote_devices
        .iter()
        .filter(|device| device.status == DeviceStatus::Online)
        .count();
    let total_computers = 1 + remote_devices.len();
    let total_online = usize::from(view.node_status.ready) + remote_online;
    let all_count_badge = SharedString::from(format!("{total_online}/{total_computers}"));

    let primary_nav = div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .mb(px(16.0))
        .child(primary_nav_item(
            PrimaryNavSpec {
                id: "sidebar-nav-all-devices",
                icon: IconName::LayoutGrid,
                title: "全部设备",
                selected: view.active_nav == ConsoleNav::AllDevices,
                count_badge: Some(all_count_badge),
            },
            theme,
            cx.listener(|view, _, _, cx| view.select_nav(ConsoleNav::AllDevices, cx)),
        ))
        .child(primary_nav_item(
            PrimaryNavSpec {
                id: "sidebar-nav-quick-assist",
                icon: IconName::Link2,
                title: "快速连接",
                selected: view.active_nav == ConsoleNav::QuickAssist,
                count_badge: None,
            },
            theme,
            cx.listener(|view, _, _, cx| view.select_nav(ConsoleNav::QuickAssist, cx)),
        ));

    let device_count_label = if remote_devices.is_empty() {
        None
    } else {
        Some(SharedString::from(format!(
            "{remote_online}/{}",
            remote_devices.len()
        )))
    };

    let mut device_section = div().flex().flex_col().child(section_group_header(
        "sidebar-group-devices",
        "设备",
        device_count_label,
        devices_expanded,
        theme,
        cx.listener(|view, _, _, cx| {
            view.my_devices_expanded = !view.my_devices_expanded;
            cx.notify();
        }),
    ));

    if devices_expanded {
        if remote_devices.is_empty() {
            device_section = device_section.child(
                div()
                    .px(px(10.0))
                    .py(px(8.0))
                    .text_size(theme.text_xs)
                    .text_color(theme.subtle)
                    .child("暂无已保存远端设备"),
            );
        } else {
            for device in remote_devices {
                let selected = view.active_nav == ConsoleNav::Device(device.id);
                let active_sessions = view.bridge.active_session_count(&device.id);
                device_section = device_section.child(device_nav_item(
                    device,
                    selected,
                    active_sessions,
                    theme,
                    cx,
                ));
            }
        }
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
                .child(primary_nav)
                .child(device_section),
        )
        .child(render_local_node_footer(view, theme, cx))
        .into_any_element()
}

/// 渲染侧栏底部轻量本机 P2P 节点状态栏：展示真实就绪态与短节点 ID，点击直达「快速连接」。
fn render_local_node_footer(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let ready = view.node_status.ready;
    let status_text = if ready {
        "本机 P2P 就绪"
    } else {
        "节点初始化中"
    };
    let short_id = view.node_status.endpoint_id.short_label();
    let tip = SharedString::from(format!(
        "点击前往快速连接查看本机凭证（{}）",
        view.node_status.path_summary
    ));

    div()
        .flex_shrink_0()
        .px(px(10.0))
        .py(px(8.0))
        .border_t_1()
        .border_color(theme.border)
        .child(
            div()
                .id("sidebar-local-node-status")
                .h(px(34.0))
                .px(px(9.0))
                .rounded(theme.radius_ctrl)
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .hover(move |style| style.bg(theme.hover))
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_click(cx.listener(|view, _, _, cx| {
                    view.select_nav(ConsoleNav::QuickAssist, cx);
                }))
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(7.0))
                        .child(status_dot(theme, ready))
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if ready { theme.foreground } else { theme.muted })
                                .truncate()
                                .child(status_text),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(
                            div()
                                .font_family(ThemeTokens::mono_font_family())
                                .text_size(px(10.5))
                                .text_color(theme.subtle)
                                .child(short_id),
                        )
                        .child(
                            Icon::new(IconName::ChevronRight)
                                .size(px(12.0))
                                .text_color(theme.subtle),
                        ),
                ),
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

/// 渲染侧栏可折叠分组标题行（如 `设备` + 在线计数 + 展开箭头）。
fn section_group_header(
    id: &'static str,
    title: &'static str,
    count_label: Option<SharedString>,
    expanded: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .px(px(10.0))
        .pt(px(2.0))
        .pb(px(6.0))
        .rounded(theme.radius_ctrl)
        .flex()
        .items_center()
        .justify_between()
        .cursor_pointer()
        .text_size(px(11.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.subtle)
        .hover(move |style| style.text_color(theme.muted))
        .on_click(on_click)
        .child(title)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .when_some(count_label, |right, text| {
                    right.child(
                        div()
                            .font_family(ThemeTokens::mono_font_family())
                            .text_size(px(11.0))
                            .text_color(theme.subtle)
                            .child(text),
                    )
                })
                .child(
                    Icon::new(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(px(12.0)),
                ),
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

/// 顶层扁平主导航项参数集合。
struct PrimaryNavSpec {
    id: &'static str,
    icon: IconName,
    title: &'static str,
    selected: bool,
    count_badge: Option<SharedString>,
}

/// 渲染顶层扁平主导航项（`全部设备` / `快速连接`），自带指针手型与可选右侧轻量计数徽章。
fn primary_nav_item(
    spec: PrimaryNavSpec,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(spec.id)
        .relative()
        .h(theme.metrics.nav_item_height)
        .px(px(10.0))
        .rounded(theme.radius_ctrl)
        .cursor_pointer()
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
        .on_click(on_click)
        .child(Icon::new(spec.icon).small().text_color(if spec.selected {
            theme.accent
        } else {
            theme.muted
        }))
        .child(div().flex_1().min_w_0().truncate().child(spec.title))
        .when_some(spec.count_badge, |item, badge| {
            item.child(
                div()
                    .px(px(6.0))
                    .py(px(1.5))
                    .flex_shrink_0()
                    .rounded(px(5.0))
                    .bg(if spec.selected {
                        theme.background
                    } else {
                        theme.hover
                    })
                    .font_family(ThemeTokens::mono_font_family())
                    .text_size(px(11.0))
                    .text_color(theme.muted)
                    .child(badge),
            )
        })
        .into_any_element()
}
