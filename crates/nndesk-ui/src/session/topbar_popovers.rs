//! 远程桌面会话顶栏的轻量快捷弹层与麦克风按钮：虚拟屏扩展选择器、「安全状态」快捷防护卡片与顶栏麦克风透传按钮。
//!
//! 全部开关项采用整行热区可点击的 `popup_switch_row`，置灰项点击均弹出明确中文原因与引导 Toast，
//! 彻底消灭热区死角与点击无反馈问题。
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
use nndesk_application::ports::media::VirtualDisplaySpec;
use nndesk_domain::PrivacyScreenMode;

use crate::{
    session::{
        RemoteSessionView, ResolutionPreset,
        capabilities::{BannerTone, SessionFeature},
        topbar::display_tab_label,
    },
    theme::{
        ThemeTokens,
        ui_popup::{
            PopupSwitchRowSpec, popup_divider, popup_surface, popup_switch_row,
            submenu_group_title, submenu_option_row, submenu_option_row_disabled_with_badge,
        },
    },
};

/// 顶栏快捷麦克风按钮点击后的确定性动作。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TopbarMicClickAction {
    /// 开启或关闭虚拟麦克风透传。
    ToggleMicPassthrough,
    /// 开启或关闭扬声器语音对讲。
    ToggleVoiceIntercom,
    /// 当前等待回执或两路均不可用时展示清晰中文提示。
    ShowNotice(String),
}

/// 顶栏 `[🎙]` 快捷按钮的纯渲染与交互状态模型，同时反映虚拟麦克风与语音对讲状态以消除隐私误导。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TopbarMicButtonState {
    /// 任一语音上行通道（虚拟麦克风或语音对讲）处于开启态时为 `true`，顶栏必须高亮并展示实心麦克风图标。
    pub active: bool,
    /// 当前是否允许直接触发切换操作。
    pub clickable: bool,
    /// 悬停提示文案。
    pub tooltip: String,
    /// 点击后的目标行为。
    pub click_action: TopbarMicClickAction,
}

/// 解析顶栏快捷麦克风按钮的视觉状态、提示文案与点击行为：
/// - 虚拟麦克风开启 → 高亮，点击关闭虚拟麦克风；
/// - 语音对讲开启 → 高亮，点击关闭语音对讲；
/// - 两路皆关 → 灰态 `MicOff`，优先开启虚拟麦克风，否则回落开启语音对讲，否则弹出清晰引导提示。
pub fn resolve_topbar_mic_button_state(
    mic_supported: bool,
    mic_disabled_reason: Option<&str>,
    intercom_supported: bool,
    intercom_disabled_reason: Option<&str>,
    mic_enabled: bool,
    voice_intercom_enabled: bool,
    pending: bool,
) -> TopbarMicButtonState {
    let active = mic_enabled || voice_intercom_enabled;
    if pending {
        let wait_msg = "正在等待被控端确认语音通道切换…".to_owned();
        return TopbarMicButtonState {
            active,
            clickable: false,
            tooltip: wait_msg.clone(),
            click_action: TopbarMicClickAction::ShowNotice(wait_msg),
        };
    }
    if mic_enabled {
        return TopbarMicButtonState {
            active: true,
            clickable: true,
            tooltip: "虚拟麦克风（已开启 · 点击关闭）".to_owned(),
            click_action: TopbarMicClickAction::ToggleMicPassthrough,
        };
    }
    if voice_intercom_enabled {
        return TopbarMicButtonState {
            active: true,
            clickable: true,
            tooltip: "语音对讲（已开启 · 点击关闭）".to_owned(),
            click_action: TopbarMicClickAction::ToggleVoiceIntercom,
        };
    }
    if mic_supported {
        return TopbarMicButtonState {
            active: false,
            clickable: true,
            tooltip: "虚拟麦克风（已关闭 · 点击开启）".to_owned(),
            click_action: TopbarMicClickAction::ToggleMicPassthrough,
        };
    }
    if intercom_supported {
        return TopbarMicButtonState {
            active: false,
            clickable: true,
            tooltip: "语音对讲（已关闭 · 点击开启）".to_owned(),
            click_action: TopbarMicClickAction::ToggleVoiceIntercom,
        };
    }
    let reason = mic_disabled_reason
        .or(intercom_disabled_reason)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            "被控端未配置虚拟麦克风声卡且无可用扬声器，请在被控端「设置 → 常规 → 虚拟外设与驱动」配置"
                .to_owned()
        });
    TopbarMicButtonState {
        active: false,
        clickable: false,
        tooltip: reason.clone(),
        click_action: TopbarMicClickAction::ShowNotice(reason),
    }
}

/// 渲染顶栏右侧首枚 `[🎙 麦克风快捷开关]` 按钮；同时反映虚拟麦克风与语音对讲态，不可用或确认在途时点击同样弹出明确中文状态说明。
pub fn render_mic_toggle_button(
    state: TopbarMicButtonState,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let tip = SharedString::from(state.tooltip);
    let click_action = state.click_action;

    div()
        .id("session-mic-toggle")
        .w(px(30.0))
        .h(px(26.0))
        .rounded(theme.radius_ctrl)
        .flex()
        .items_center()
        .justify_center()
        .when(state.clickable, |btn| btn.cursor_pointer())
        .when(!state.clickable, |btn| {
            btn.opacity(0.45).cursor_not_allowed()
        })
        .text_color(if state.active {
            theme.accent
        } else {
            theme.muted
        })
        .when(state.active, |btn| btn.bg(theme.accent_soft))
        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |view, _, _, cx| {
            match &click_action {
                TopbarMicClickAction::ToggleMicPassthrough => view.toggle_mic_passthrough(cx),
                TopbarMicClickAction::ToggleVoiceIntercom => view.toggle_voice_intercom(cx),
                TopbarMicClickAction::ShowNotice(msg) => {
                    view.show_banner_with_tone(BannerTone::Info, msg.clone(), cx);
                }
            }
            cx.stop_propagation();
        }))
        .child(
            Icon::new(if state.active {
                IconName::Mic
            } else {
                IconName::MicOff
            })
            .size(px(15.0)),
        )
        .into_any_element()
}

/// 渲染顶栏展开的显示器切换与扩展虚拟屏/超级屏规格菜单。
pub fn render_display_picker_popover(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let has_virtual = view.snapshot.displays.iter().any(|d| d.is_virtual);
    let vd_cap = view.feature_capability(SessionFeature::VirtualDisplay);
    let local_spec = VirtualDisplaySpec {
        make_primary: false,
        ..view.local_display_spec
    };
    let local_label = format!(
        "新建扩展虚拟屏 ({}×{} @ {}Hz)",
        local_spec.width, local_spec.height, local_spec.refresh_hz
    );

    let mut panel = popup_surface(theme, px(264.0)).p(px(8.0));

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
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.display_picker_open = false;
                        view.select_display(display_id, cx);
                        view.restore_canvas_capture_state(window, cx);
                    })),
            );
        }
        panel = panel.child(popup_divider(theme));
    }

    panel = panel.child(submenu_group_title(
        theme,
        "虚拟屏与超级屏（最多 3 块扩展）",
    ));
    if vd_cap.enabled {
        panel = panel
            .child(
                submenu_option_row("topbar-add-vd-local", theme, local_label, false, false)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.display_picker_open = false;
                        view.create_next_virtual_display(window, cx);
                    })),
            )
            .child(
                submenu_option_row(
                    "topbar-add-vd-4k",
                    theme,
                    "切换超级屏 · 4K @ 120Hz",
                    has_virtual && view.resolution_preset == ResolutionPreset::P2160,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.display_picker_open = false;
                    view.request_virtual_display(
                        VirtualDisplaySpec::super_screen(3840, 2160, 120),
                        Some(ResolutionPreset::P2160),
                        Some(window),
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
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.display_picker_open = false;
                    view.restore_physical_displays(window, cx);
                })),
            );
    } else {
        let badge = vd_cap.badge_or_default();
        let r1 = vd_cap.disabled_reason.unwrap_or_else(|| {
            "远端尚未安装虚拟屏驱动，请在被控端「设置 → 常规 → 虚拟外设与驱动」一键安装".to_owned()
        });
        let r2 = r1.clone();
        panel = panel
            .child(submenu_option_row_disabled_with_badge(
                "topbar-add-vd-local",
                theme,
                local_label,
                badge,
                r1.clone(),
                cx.listener(move |view, _, _, cx| {
                    view.show_banner_with_tone(BannerTone::Info, r1.clone(), cx);
                }),
            ))
            .child(submenu_option_row_disabled_with_badge(
                "topbar-add-vd-4k",
                theme,
                "切换超级屏 · 4K @ 120Hz",
                badge,
                r2.clone(),
                cx.listener(move |view, _, _, cx| {
                    view.show_banner_with_tone(BannerTone::Info, r2.clone(), cx);
                }),
            ))
            .child(
                submenu_option_row(
                    "topbar-add-vd-physical",
                    theme,
                    "仅使用物理显示器",
                    !has_virtual,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.display_picker_open = false;
                    if has_virtual {
                        view.restore_physical_displays(window, cx);
                    } else {
                        view.restore_canvas_capture_state(window, cx);
                    }
                })),
            );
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

/// 渲染点击顶栏盾牌图标弹出的「安全状态」快捷卡片：全部开关行整行可点，禁用时点击弹出明确中文原因。
pub fn render_security_popover(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let privacy_enabled = view.control_ack.privacy_screen_enabled;
    let privacy_mode = view.control_ack.privacy_mode;
    let privacy_pending = view.control_ack.pending_privacy_screen.is_some();
    let host_muted = view.control_ack.host_muted;
    let mute_pending = view.control_ack.pending_host_mute.is_some();
    let privacy_cap = view.feature_capability(SessionFeature::PrivacyScreen);
    let mute_cap = view.feature_capability(SessionFeature::HostMute);
    let protected = privacy_enabled || view.lock_on_disconnect;
    let status_color = if protected {
        theme.success
    } else {
        theme.warning
    };
    let status_label = if protected { "已防护" } else { "需关注" };

    let privacy_reason = privacy_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| "远端暂不支持防窥黑屏".to_owned());
    let privacy_subtitle = if !privacy_cap.enabled {
        privacy_reason.clone()
    } else if privacy_pending {
        "正在等待被控端确认…".to_owned()
    } else {
        match privacy_mode {
            PrivacyScreenMode::BlackoutCurtain => "已开启隐私屏保".to_owned(),
            PrivacyScreenMode::MonitorPowerOff => "已关闭物理显示屏".to_owned(),
            PrivacyScreenMode::Off => "未防护，旁人可见".to_owned(),
        }
    };

    let mute_reason = mute_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| "远端暂不支持远程静音".to_owned());
    let mute_subtitle = if !mute_cap.enabled {
        mute_reason.clone()
    } else if mute_pending {
        "正在等待被控端确认…".to_owned()
    } else if host_muted {
        "已静音（控制端仍能听声音）".to_owned()
    } else {
        "已外放".to_owned()
    };

    let privacy_disabled = !privacy_cap.enabled || privacy_pending;
    let mute_disabled = !mute_cap.enabled || mute_pending;
    let priv_toast = if privacy_pending {
        "正在等待被控端确认防窥切换…".to_owned()
    } else {
        privacy_reason
    };
    let mute_toast = if mute_pending {
        "正在等待被控端确认静音切换…".to_owned()
    } else {
        mute_reason
    };

    div()
        .id("session-security-popover")
        .occlude()
        .pt(px(6.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(
            popup_surface(theme, px(296.0))
                .p(px(12.0))
                .gap(px(4.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px(px(6.0))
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
                .child(popup_switch_row(
                    PopupSwitchRowSpec {
                        id: "sec-pop-privacy",
                        label: SharedString::from("防窥模式"),
                        subtitle: Some(SharedString::from(privacy_subtitle)),
                        checked: privacy_enabled,
                        disabled: privacy_disabled,
                        border_bottom: true,
                    },
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.toggle_privacy_screen(cx);
                    }),
                    Some(Box::new(cx.listener(move |view, _, _, cx| {
                        view.show_banner_with_tone(BannerTone::Info, priv_toast.clone(), cx);
                    }))),
                ))
                .child(popup_switch_row(
                    PopupSwitchRowSpec {
                        id: "sec-pop-mute",
                        label: SharedString::from("被控静音"),
                        subtitle: Some(SharedString::from(mute_subtitle)),
                        checked: host_muted,
                        disabled: mute_disabled,
                        border_bottom: true,
                    },
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.toggle_host_muted(cx);
                    }),
                    Some(Box::new(cx.listener(move |view, _, _, cx| {
                        view.show_banner_with_tone(BannerTone::Info, mute_toast.clone(), cx);
                    }))),
                ))
                .child(popup_switch_row(
                    PopupSwitchRowSpec {
                        id: "sec-pop-autolock",
                        label: SharedString::from("自动锁屏"),
                        subtitle: Some(SharedString::from(if view.lock_on_disconnect {
                            "远程结束后被控端自动锁屏"
                        } else {
                            "未开启"
                        })),
                        checked: view.lock_on_disconnect,
                        disabled: false,
                        border_bottom: false,
                    },
                    theme,
                    cx.listener(|view, checked: &bool, _, cx| {
                        view.set_lock_on_disconnect(*checked, cx);
                    }),
                    None,
                )),
        )
        .into_any_element()
}
