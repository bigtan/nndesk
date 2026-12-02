//! 主控制台 `40px` 自定义无框标题栏：`2ⁿ` 品牌徽标、节点状态胶囊、拖动区、极简`[身份][设置]`与原生窗口控制。
//!
//! 去掉冗余的多窗、通知铃铛与汉堡菜单图标，并将设置入口上移至顶栏右侧保持极简清爽。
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
    console::{ConsoleNav, MainConsoleView},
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
    let identity_active = view.active_nav == ConsoleNav::QuickAssist;
    let settings_active = view.active_nav == ConsoleNav::Settings;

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
                    "titlebar-identity",
                    IconName::User,
                    "本机身份与远程协助",
                    identity_active,
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.select_nav(ConsoleNav::QuickAssist, cx);
                    }),
                ))
                .child(titlebar_icon_button(
                    "titlebar-settings",
                    IconName::Settings,
                    "应用设置",
                    settings_active,
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.toggle_settings_nav(cx);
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

/// 渲染标题栏右侧 `32×30` 图标功能按钮，激活态采用选中底色与强调色，悬停保持中性叠层。
fn titlebar_icon_button(
    id: &'static str,
    icon: IconName,
    tooltip: &'static str,
    active: bool,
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
        .text_color(if active { theme.accent } else { theme.muted })
        .when(active, |btn| btn.bg(theme.selected))
        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .on_click(on_click)
        .child(Icon::new(icon).small())
        .into_any_element()
}
