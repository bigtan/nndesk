//! Hero 桌面预览卡内部视觉层：在线三层柔和光环背景与四态（已远控 / 在线 / 离线含 WoL / 纯离线）中心行动区。
//!
//! 拆离自 `device_hero.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, BoxShadow, Context, FontWeight,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div, point,
    prelude::*,
    px,
};
use nndesk_domain::DeviceId;

use crate::{
    console::{MainConsoleView, NoticeKind},
    theme::ThemeTokens,
};

/// 渲染在线/已连接状态下的三层柔和环境光环背景。
pub(super) fn render_online_orbs<E: Styled + ParentElement>(preview: E, theme: ThemeTokens) -> E {
    preview
        .child(
            div()
                .absolute()
                .w(px(340.0))
                .h(px(340.0))
                .rounded_full()
                .bg(theme.hero_orb_outer)
                .shadow(vec![BoxShadow {
                    color: theme.hero_orb_glow,
                    offset: point(px(0.0), px(0.0)),
                    blur_radius: px(72.0),
                    spread_radius: px(12.0),
                    inset: false,
                }]),
        )
        .child(
            div()
                .absolute()
                .w(px(236.0))
                .h(px(236.0))
                .rounded_full()
                .border_1()
                .border_color(theme.hero_orb_border)
                .bg(theme.hero_orb_fill)
                .shadow(vec![
                    BoxShadow {
                        color: theme.hero_orb_glow,
                        offset: point(px(0.0), px(0.0)),
                        blur_radius: px(42.0),
                        spread_radius: px(2.0),
                        inset: false,
                    },
                    BoxShadow {
                        color: theme.hero_orb_inner,
                        offset: point(px(0.0), px(0.0)),
                        blur_radius: px(32.0),
                        spread_radius: px(0.0),
                        inset: true,
                    },
                ]),
        )
        .child(
            div()
                .absolute()
                .w(px(148.0))
                .h(px(148.0))
                .rounded_full()
                .bg(theme.hero_orb_inner),
        )
}

/// 按在线、活跃远控、离线含 WoL 与纯离线四态渲染 Hero 预览区中心内容。
pub(super) fn render_preview_center_content(
    device_id: DeviceId,
    connected: bool,
    online: bool,
    has_wol: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    if connected {
        return render_connected_center_cta(device_id, theme, cx);
    }
    if online {
        return div()
            .px(px(22.0))
            .py(px(10.0))
            .rounded_full()
            .border_1()
            .border_color(theme.hero_cta_border)
            .bg(theme.hero_cta_bg)
            .shadow_md()
            .flex()
            .items_center()
            .gap(px(8.0))
            .text_size(px(15.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.primary_foreground)
            .hover(move |style| style.bg(theme.accent))
            .child("进入桌面")
            .child(Icon::new(IconName::ArrowRight).small())
            .into_any_element();
    }
    if has_wol {
        return div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(10.0))
            .child(
                div()
                    .w(px(52.0))
                    .h(px(52.0))
                    .rounded_full()
                    .border_1()
                    .border_color(theme.border_strong)
                    .bg(theme.surface)
                    .shadow_sm()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(theme.accent)
                    .hover(move |s| s.bg(theme.accent_soft).border_color(theme.accent))
                    .child(Icon::new(IconName::Power).size(px(22.0))),
            )
            .child(
                div()
                    .text_size(theme.text_sm)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child("远程开机 (WoL)"),
            )
            .into_any_element();
    }

    div()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(6.0))
        .child(
            Icon::new(IconName::Monitor)
                .size(px(26.0))
                .text_color(theme.subtle),
        )
        .child(
            div()
                .text_size(theme.text_sm)
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted)
                .child("设备当前离线"),
        )
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.subtle)
                .child("待目标主机开机联网后即可发起远程控制"),
        )
        .into_any_element()
}

/// 渲染活跃远控连接态的 Hero 居中引导：连接图标 + `已建立远程连接` + 主按钮 `显示远控窗口`。
fn render_connected_center_cta(
    device_id: DeviceId,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(12.0))
        .child(
            div()
                .w(px(46.0))
                .h(px(46.0))
                .rounded_full()
                .border_1()
                .border_color(theme.hero_cta_border)
                .bg(theme.hero_cta_bg)
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.primary_foreground)
                .child(Icon::new(IconName::MonitorPlay).size(px(22.0))),
        )
        .child(
            div()
                .text_size(px(15.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.primary_foreground)
                .child("已建立远程连接"),
        )
        .child(
            Button::new("hero-focus-session")
                .primary()
                .label("显示远控窗口")
                .on_click(cx.listener(move |view, _, _, cx| {
                    cx.stop_propagation();
                    match view.bridge.focus_device_session(&device_id) {
                        Ok(()) => view.show_notice(NoticeKind::Info, "已前置显示远控窗口", cx),
                        Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                    }
                })),
        )
        .into_any_element()
}
