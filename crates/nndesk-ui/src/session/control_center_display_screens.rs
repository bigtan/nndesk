//! 控制中心「显示」分页「屏幕切换」分组卡片（拆离自 `control_center_display.rs` 以保持单文件 `<500` 行）。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, SharedString,
    assets::IconName,
    component::{Icon, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};
use nndesk_domain::VirtualDisplayLifetime;

use crate::{
    session::{
        RemoteSessionView,
        capabilities::BannerTone,
        control_center_kit::{apple_group_card, apple_section_header},
        topbar::{
            VirtualCloseButtonState, effective_display_tabs, resolve_display_labels,
            resolve_virtual_close_button_state, virtual_lifetime_badge, virtual_lifetime_label,
        },
    },
    theme::ThemeTokens,
};

/// 渲染「屏幕切换」分组卡片（与顶栏页签 100% 共享 `resolve_display_labels` 统一序号）。
pub(super) fn render_screens_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let displays = effective_display_tabs(&view.snapshot.displays);
    let resolved = resolve_display_labels(&displays);
    let control_model = view.virtual_display_control_model();
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let multi = displays.len() > 1;
    let is_secondary = view.bridge.is_secondary_display_window();
    let detached_ids = view.bridge.detached_display_ids();

    let mut card = apple_group_card(theme).child(apple_section_header(
        theme,
        "屏幕切换",
        Some(SharedString::from(format!("{} 块屏幕", displays.len()))),
    ));

    for (info, disp) in resolved.into_iter().zip(displays.iter()) {
        let display_id = info.display_id;
        let is_active = display_id == active_id;
        let is_detached = detached_ids.contains(&display_id);
        let is_virtual = info.is_virtual;
        let is_exclusive = info.is_exclusive_virtual;
        let close_state = resolve_virtual_close_button_state(disp, is_exclusive, control_model);
        let lifetime_badge = (!is_exclusive)
            .then(|| match disp.virtual_lifetime {
                Some(VirtualDisplayLifetime::Resident) => {
                    virtual_lifetime_badge(disp.virtual_lifetime)
                }
                Some(
                    VirtualDisplayLifetime::SessionEphemeral | VirtualDisplayLifetime::External,
                ) => virtual_lifetime_label(disp.virtual_lifetime),
                _ => None,
            })
            .flatten();
        let is_resident = disp.virtual_lifetime == Some(VirtualDisplayLifetime::Resident);
        let dim_meta = SharedString::from(format!("{}×{}", disp.width, disp.height));

        let row = div()
            .id(SharedString::from(format!("cc-disp-screen-{display_id}")))
            .h(px(30.0))
            .flex_shrink_0()
            .w_full()
            .px(px(8.0))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .cursor_pointer()
            .when(is_active, |r| r.bg(theme.selected))
            .hover(move |s| if is_active { s } else { s.bg(theme.hover) })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |view, _, window, cx| {
                view.select_display(display_id, cx);
                view.close_control_center_with_focus(window, cx);
            }))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        Icon::new(if is_exclusive {
                            IconName::Sparkles
                        } else if is_virtual {
                            IconName::MonitorPlay
                        } else {
                            IconName::Monitor
                        })
                        .size(px(13.0))
                        .text_color(if is_active {
                            theme.accent
                        } else {
                            theme.muted
                        }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.0))
                            .font_weight(if is_active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(theme.foreground)
                            .child(info.title),
                    )
                    .when_some(lifetime_badge, |row, badge| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .px(px(4.5))
                                .py(px(1.0))
                                .rounded(px(4.0))
                                .bg(if is_resident {
                                    theme.accent_soft
                                } else {
                                    theme.surface
                                })
                                .text_size(px(9.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if is_resident {
                                    theme.accent
                                } else {
                                    theme.muted
                                })
                                .child(badge),
                        )
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(ThemeTokens::mono_font_family())
                            .text_size(px(10.5))
                            .text_color(theme.subtle)
                            .child(dim_meta),
                    ),
            )
            .child(render_screen_row_actions(
                ScreenRowActionSpec {
                    display_id,
                    is_active,
                    show_split: multi && !is_secondary,
                    is_detached,
                    close_state: if is_secondary {
                        VirtualCloseButtonState {
                            visible: false,
                            enabled: false,
                            tooltip: "",
                        }
                    } else {
                        close_state
                    },
                    is_exclusive,
                },
                theme,
                cx,
            ));
        card = card.child(row);
    }

    card.into_any_element()
}

/// 屏幕列表单行右侧快捷动作所需的只读参数。
struct ScreenRowActionSpec {
    display_id: u16,
    is_active: bool,
    show_split: bool,
    is_detached: bool,
    close_state: VirtualCloseButtonState,
    is_exclusive: bool,
}

/// 渲染屏幕列表单行右侧的独立分窗、虚拟屏关闭与勾选指示符。
fn render_screen_row_actions(
    spec: ScreenRowActionSpec,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let ScreenRowActionSpec {
        display_id,
        is_active,
        show_split,
        is_detached,
        close_state,
        is_exclusive,
    } = spec;
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(4.0))
        .when(show_split, |actions| {
            let split_tip = if is_detached {
                "合并回主窗口"
            } else {
                "拆分为独立副屏窗口"
            };
            actions.child(
                div()
                    .id(SharedString::from(format!("cc-disp-split-{display_id}")))
                    .w(px(20.0))
                    .h(px(20.0))
                    .rounded(px(4.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(if is_detached {
                        theme.accent
                    } else {
                        theme.muted
                    })
                    .hover(move |s| s.bg(theme.hover).text_color(theme.foreground))
                    .tooltip(move |w, cx| Tooltip::new(split_tip).build(w, cx))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, window, cx| {
                        if is_detached {
                            view.merge_display_to_main_window(display_id, cx);
                        } else {
                            view.detach_display_to_window(display_id, cx);
                        }
                        view.close_control_center_with_focus(window, cx);
                        cx.stop_propagation();
                    }))
                    .child(
                        Icon::new(if is_detached {
                            IconName::Columns2
                        } else {
                            IconName::SquareArrowOutUpRight
                        })
                        .size(px(11.5)),
                    ),
            )
        })
        .when(close_state.visible, |actions| {
            let close_tip = close_state.tooltip;
            let close_enabled = close_state.enabled;
            actions.child(
                div()
                    .id(SharedString::from(format!("cc-disp-close-{display_id}")))
                    .w(px(20.0))
                    .h(px(20.0))
                    .rounded(px(4.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(theme.muted)
                    .when(!close_enabled, |btn| btn.opacity(0.42).cursor_not_allowed())
                    .when(close_enabled, |btn| {
                        btn.cursor_pointer()
                            .hover(move |s| s.bg(theme.hover).text_color(theme.danger))
                    })
                    .tooltip(move |w, cx| Tooltip::new(close_tip).build(w, cx))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, window, cx| {
                        if !close_enabled {
                            view.show_banner_with_tone(BannerTone::Info, close_tip, cx);
                        } else if is_exclusive {
                            view.restore_physical_displays(false, window, cx);
                        } else {
                            view.remove_virtual_display(display_id, window, cx);
                        }
                        cx.stop_propagation();
                    }))
                    .child(Icon::new(IconName::X).size(px(11.5))),
            )
        })
        .when(is_active, |actions| {
            actions.child(
                div()
                    .text_color(theme.accent)
                    .font_weight(FontWeight::BOLD)
                    .text_size(px(12.0))
                    .child("✓"),
            )
        })
        .into_any_element()
}
