//! 主控制台 `40px` 自定义无框标题栏：品牌徽标、节点状态胶囊、拖动区、快捷图标与原生窗口控制。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString, Window, WindowControlArea,
    assets::IconName,
    component::{Icon, Sizable as _, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};

use crate::{
    console::{ConsoleNav, MainConsoleView, NoticeKind},
    theme::{
        ThemeTokens,
        ui_surface::{brand_mark, native_window_controls, status_dot, titlebar_separator},
    },
};

/// 渲染主控制台顶部 `40px` 自定义无框标题栏，保证拖动区与可交互按钮互不遮挡。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let height = theme.metrics.titlebar_height;
    let node_ready = view.node_status.ready;
    let node_summary = SharedString::from(view.node_status.path_summary.clone());
    let node_tooltip = SharedString::from(view.node_status.detail_tooltip.clone());
    let endpoint_full = view.node_status.endpoint_id.as_str().to_owned();
    let endpoint_short = view.node_status.endpoint_id.short_label();

    div()
        .id("console-titlebar")
        .h(height)
        .w_full()
        .flex_shrink_0()
        .pl(px(14.0))
        .bg(theme.background)
        .border_b_1()
        .border_color(theme.border)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(9.0))
                .flex_shrink_0()
                .child(brand_mark(theme, 22.0))
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child("NNDesk"),
                )
                .child(
                    div()
                        .id("console-node-status-chip")
                        .ml(px(6.0))
                        .px(px(9.0))
                        .py(px(3.0))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.surface_subtle)
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .cursor_pointer()
                        .text_size(px(11.5))
                        .text_color(theme.muted)
                        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
                        .tooltip(move |window, cx| {
                            Tooltip::new(node_tooltip.clone()).build(window, cx)
                        })
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.copy_text(
                                &endpoint_full,
                                format!("已复制本机 Iroh EndpointId：{endpoint_short}"),
                                cx,
                            );
                        }))
                        .child(status_dot(theme, node_ready))
                        .child(node_summary),
                ),
        )
        .child(
            div()
                .id("console-titlebar-drag-space")
                .flex_1()
                .min_w(px(48.0))
                .h_full()
                .window_control_area(WindowControlArea::Drag),
        )
        .child(
            div()
                .flex()
                .items_center()
                .h_full()
                .flex_shrink_0()
                .gap(px(2.0))
                .child(titlebar_icon_button(
                    "titlebar-multiwindow",
                    IconName::AppWindow,
                    "多窗口模式：支持同时开启多个独立远控会话窗",
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.show_notice(
                            NoticeKind::Info,
                            "多窗口模式已就绪：每个远控会话将在独立原生窗口打开",
                            cx,
                        );
                    }),
                ))
                .child(titlebar_icon_button(
                    "titlebar-notifications",
                    IconName::Bell,
                    "刷新设备与局域网发现状态",
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.refresh_snapshots(cx);
                        view.show_notice(NoticeKind::Info, "已静默刷新设备与局域网节点状态", cx);
                    }),
                ))
                .child(titlebar_icon_button(
                    "titlebar-identity",
                    IconName::User,
                    "本机身份与远程协助",
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.select_nav(ConsoleNav::QuickAssist, cx);
                    }),
                ))
                .child(titlebar_icon_button(
                    "titlebar-menu",
                    IconName::Menu,
                    "打开应用设置",
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.select_nav(ConsoleNav::Settings, cx);
                    }),
                ))
                .child(titlebar_separator(theme))
                .child(native_window_controls(
                    "console-win-ctrl",
                    height,
                    window,
                    theme,
                )),
        )
        .into_any_element()
}

/// 渲染标题栏右侧 `32×30` 图标功能按钮，悬停采用中性底色并带清晰工具提示。
fn titlebar_icon_button(
    id: &'static str,
    icon: IconName,
    tooltip: &'static str,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let tip = SharedString::from(tooltip);
    div()
        .id(id)
        .w(px(32.0))
        .h(px(30.0))
        .rounded(theme.radius_ctrl)
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_color(theme.muted)
        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .on_click(on_click)
        .child(Icon::new(icon).small())
        .into_any_element()
}
