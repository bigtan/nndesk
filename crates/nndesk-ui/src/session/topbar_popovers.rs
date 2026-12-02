//! 远程桌面会话顶栏的两个轻量快捷弹层：`+` 显示器/超级屏选择器与「安全状态」快捷防护卡片。
//!
//! 二者均与控制中心互斥展开，点击画布外缘或按 `Esc` 自动关闭，复用 `RemoteSessionView` 真实动作。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, SharedString,
    assets::IconName,
    component::{Icon, switch::Switch},
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::media::VirtualDisplaySpec;

use crate::{
    session::{RemoteSessionView, ResolutionPreset, topbar::display_tab_label},
    theme::{
        ThemeTokens,
        ui_popup::{popup_divider, popup_surface, submenu_group_title, submenu_option_row},
    },
};

/// 渲染点击顶栏 `+` 按钮弹出的显示器切换与超级屏扩展轻量菜单。
pub fn render_display_picker_popover(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let has_virtual = view.snapshot.displays.iter().any(|d| d.is_virtual);

    let mut panel = popup_surface(theme, px(244.0)).p(px(8.0));

    if !view.snapshot.displays.is_empty() {
        panel = panel.child(submenu_group_title(theme, "切换显示器"));
        for display in &view.snapshot.displays {
            let display_id = display.id;
            let label = format!(
                "{}（{}×{}）",
                display_tab_label(display),
                display.width,
                display.height
            );
            let stable_id = SharedString::from(format!("topbar-add-disp-{display_id}"));
            panel = panel.child(
                submenu_option_row(stable_id, theme, label, display_id == active_id, false)
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.display_picker_open = false;
                        view.select_display(display_id, cx);
                    })),
            );
        }
        panel = panel.child(popup_divider(theme));
    }

    panel = panel
        .child(submenu_group_title(theme, "新增 / 匹配虚拟超级屏"))
        .child(
            submenu_option_row(
                "topbar-add-vd-2k",
                theme,
                "启用超级屏 · 2K @ 144Hz",
                has_virtual && view.resolution_preset == ResolutionPreset::P1440,
                false,
            )
            .on_click(cx.listener(|view, _, _, cx| {
                view.display_picker_open = false;
                if view.request_virtual_display(
                    VirtualDisplaySpec {
                        width: 2560,
                        height: 1440,
                        refresh_hz: 144,
                        make_primary: true,
                    },
                    cx,
                ) {
                    view.resolution_preset = ResolutionPreset::P1440;
                }
            })),
        )
        .child(
            submenu_option_row(
                "topbar-add-vd-4k",
                theme,
                "启用超级屏 · 4K @ 120Hz",
                has_virtual && view.resolution_preset == ResolutionPreset::P2160,
                false,
            )
            .on_click(cx.listener(|view, _, _, cx| {
                view.display_picker_open = false;
                if view.request_virtual_display(
                    VirtualDisplaySpec {
                        width: 3840,
                        height: 2160,
                        refresh_hz: 120,
                        make_primary: true,
                    },
                    cx,
                ) {
                    view.resolution_preset = ResolutionPreset::P2160;
                }
            })),
        )
        .child(
            submenu_option_row(
                "topbar-add-vd-physical",
                theme,
                "仅使用物理显示器",
                !has_virtual,
                false,
            )
            .on_click(cx.listener(|view, _, _, cx| {
                view.display_picker_open = false;
                view.restore_physical_displays(cx);
            })),
        );

    div()
        .id("session-display-picker-popover")
        .absolute()
        .top(px(40.0))
        .left(px(164.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(panel)
        .into_any_element()
}

/// 渲染点击顶栏盾牌图标弹出的「安全状态」快捷卡片：防窥模式、被控静音与自动锁屏一键开关。
pub fn render_security_popover(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let protected = view.privacy_screen_enabled || view.lock_on_disconnect;
    let status_color = if protected {
        theme.success
    } else {
        theme.warning
    };
    let status_label = if protected { "已防护" } else { "需关注" };

    div()
        .id("session-security-popover")
        .absolute()
        .top(px(40.0))
        .left(px(40.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(
            popup_surface(theme, px(276.0))
                .p(px(14.0))
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .pb(px(8.0))
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    Icon::new(IconName::Shield)
                                        .size(px(14.0))
                                        .text_color(status_color),
                                )
                                .child(
                                    div()
                                        .text_size(theme.text_sm)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.foreground)
                                        .child("安全状态"),
                                ),
                        )
                        .child(
                            div()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded_full()
                                .border_1()
                                .border_color(status_color)
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(status_color)
                                .child(status_label),
                        ),
                )
                .child(security_toggle_row(
                    "防窥模式",
                    if view.privacy_screen_enabled {
                        "已开启防窥黑屏"
                    } else {
                        "未防护，旁人可见"
                    },
                    true,
                    theme,
                    Switch::new("sec-pop-privacy")
                        .checked(view.privacy_screen_enabled)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.toggle_privacy_screen(cx);
                        }))
                        .into_any_element(),
                ))
                .child(security_toggle_row(
                    "被控静音",
                    if view.host_muted {
                        "已静音"
                    } else {
                        "已外放"
                    },
                    true,
                    theme,
                    Switch::new("sec-pop-mute")
                        .checked(view.host_muted)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.toggle_host_muted(cx);
                        }))
                        .into_any_element(),
                ))
                .child(security_toggle_row(
                    "自动锁屏",
                    if view.lock_on_disconnect {
                        "断开后自动锁屏"
                    } else {
                        "未开启"
                    },
                    false,
                    theme,
                    Switch::new("sec-pop-autolock")
                        .checked(view.lock_on_disconnect)
                        .on_click(cx.listener(|view, checked: &bool, _, cx| {
                            view.lock_on_disconnect = *checked;
                            view.show_banner_note(
                                if *checked {
                                    "已开启断开后自动锁屏"
                                } else {
                                    "已关闭断开后自动锁屏"
                                },
                                cx,
                            );
                        }))
                        .into_any_element(),
                )),
        )
        .into_any_element()
}

/// 渲染安全状态卡片内的单行快捷开关项。
fn security_toggle_row(
    title: &'static str,
    subtitle: &'static str,
    border_bottom: bool,
    theme: ThemeTokens,
    control: AnyElement,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .pb(if border_bottom { px(10.0) } else { px(0.0) })
        .when(border_bottom, |row| {
            row.border_b_1().border_color(theme.border)
        })
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(1.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme.muted)
                        .child(subtitle),
                ),
        )
        .child(control)
        .into_any_element()
}
