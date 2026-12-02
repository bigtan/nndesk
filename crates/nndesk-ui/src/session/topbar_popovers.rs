//! 远程桌面会话顶栏的两个轻量快捷弹层：`+` 显示器/超级屏选择器与「安全状态」快捷防护卡片。
//!
//! 全部能力敏感开关按 `remote_capabilities` 动态启用/置灰并给出清晰中文原因，
//! 点击后以真实 `SystemControlAck` 为准更新开关状态，绝不伪造成功态。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, SharedString,
    assets::IconName,
    component::{Disableable as _, Icon, switch::Switch},
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::media::VirtualDisplaySpec;

use crate::{
    session::{
        RemoteSessionView, ResolutionPreset, capabilities::SessionFeature,
        topbar::display_tab_label,
    },
    theme::{
        ThemeTokens,
        ui_popup::{
            popup_divider, popup_surface, submenu_group_title, submenu_option_row,
            submenu_option_row_disabled,
        },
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
    let vd_cap = view.feature_capability(SessionFeature::VirtualDisplay);
    let local_spec = view.local_display_spec;
    let local_label = format!(
        "匹配本机 · {}×{} @ {}Hz",
        local_spec.width, local_spec.height, local_spec.refresh_hz
    );

    let mut panel = popup_surface(theme, px(256.0)).p(px(8.0));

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

    panel = panel.child(submenu_group_title(theme, "新增 / 匹配虚拟超级屏"));
    if vd_cap.enabled {
        panel = panel
            .child(
                submenu_option_row(
                    "topbar-add-vd-local",
                    theme,
                    local_label,
                    has_virtual,
                    false,
                )
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.display_picker_open = false;
                    view.request_virtual_display(local_spec, None, cx);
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
                    view.request_virtual_display(
                        VirtualDisplaySpec {
                            width: 3840,
                            height: 2160,
                            refresh_hz: 120,
                            make_primary: true,
                        },
                        Some(ResolutionPreset::P2160),
                        cx,
                    );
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
    } else {
        let reason = vd_cap
            .disabled_reason
            .unwrap_or_else(|| "远端不支持虚拟超级屏".to_owned());
        panel = panel
            .child(submenu_option_row_disabled(
                "topbar-add-vd-local",
                theme,
                local_label,
                reason.clone(),
            ))
            .child(submenu_option_row_disabled(
                "topbar-add-vd-4k",
                theme,
                "启用超级屏 · 4K @ 120Hz",
                reason.clone(),
            ))
            .child(submenu_option_row_disabled(
                "topbar-add-vd-physical",
                theme,
                "仅使用物理显示器",
                reason,
            ));
    }

    div()
        .id("session-display-picker-popover")
        .occlude()
        .pt(px(6.0))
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
    let privacy_enabled = view.control_ack.privacy_screen_enabled;
    let host_muted = view.control_ack.host_muted;
    let privacy_cap = view.feature_capability(SessionFeature::PrivacyScreen);
    let mute_cap = view.feature_capability(SessionFeature::HostMute);
    let protected = privacy_enabled || view.lock_on_disconnect;
    let status_color = if protected {
        theme.success
    } else {
        theme.warning
    };
    let status_label = if protected { "已防护" } else { "需关注" };

    let privacy_subtitle = if !privacy_cap.enabled {
        privacy_cap
            .disabled_reason
            .clone()
            .unwrap_or_else(|| "远端暂不支持防窥黑屏".to_owned())
    } else if view.control_ack.pending_privacy_screen.is_some() {
        "正在等待被控端确认…".to_owned()
    } else if privacy_enabled {
        "已开启防窥黑屏".to_owned()
    } else {
        "未防护，旁人可见".to_owned()
    };

    let mute_subtitle = if !mute_cap.enabled {
        mute_cap
            .disabled_reason
            .clone()
            .unwrap_or_else(|| "远端暂不支持远程静音".to_owned())
    } else if view.control_ack.pending_host_mute.is_some() {
        "正在等待被控端确认…".to_owned()
    } else if host_muted {
        "已静音".to_owned()
    } else {
        "已外放".to_owned()
    };

    div()
        .id("session-security-popover")
        .occlude()
        .pt(px(6.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(
            popup_surface(theme, px(292.0))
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
                    privacy_subtitle,
                    true,
                    !privacy_cap.enabled,
                    theme,
                    Switch::new("sec-pop-privacy")
                        .checked(privacy_enabled)
                        .disabled(!privacy_cap.enabled)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.toggle_privacy_screen(cx);
                        }))
                        .into_any_element(),
                ))
                .child(security_toggle_row(
                    "被控静音",
                    mute_subtitle,
                    true,
                    !mute_cap.enabled,
                    theme,
                    Switch::new("sec-pop-mute")
                        .checked(host_muted)
                        .disabled(!mute_cap.enabled)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.toggle_host_muted(cx);
                        }))
                        .into_any_element(),
                ))
                .child(security_toggle_row(
                    "自动锁屏",
                    if view.lock_on_disconnect {
                        "断开后自动锁屏".to_owned()
                    } else {
                        "未开启".to_owned()
                    },
                    false,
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

/// 渲染安全状态卡片内的单行快捷开关项，能力不支持时柔和置灰并明确呈现原因。
fn security_toggle_row(
    title: &'static str,
    subtitle: String,
    border_bottom: bool,
    disabled: bool,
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
        .when(disabled, |row| row.opacity(0.55))
        .child(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .gap(px(1.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if disabled {
                            theme.muted
                        } else {
                            theme.foreground
                        })
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme.muted)
                        .child(subtitle),
                ),
        )
        .child(div().flex_shrink_0().child(control))
        .into_any_element()
}
