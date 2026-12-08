//! 控制中心`显示屏 N (型号)`二级子菜单编排。
//!
//! 视觉与交互契约（对齐 `design.md` §2.2 与极简桌面体验）：
//! - `跟随被控端 (W × H)` 始终锁定展示该物理屏的原始基线分辨率，不随临时分辨率切换而篡改；
//! - `跟随当前显示屏`、`跟随被控端`、`自适应当前窗口` 与 `其他分辨率` 4 项勾选态严格互斥；
//! - 三级飞出面板（`其他分辨率 ›` 与 `其他缩放 ›`）拆离在 `control_center_display_flyouts.rs` 以保持单文件 `< 500` 行；
//! - 点击任意分辨率或缩放档位后立即自动收起菜单并将键盘焦点与系统热键钩子归还远控画布。
//!
//! @author kongweiguang

use gpui_kit::{
    Context, Div, ElementId, FontWeight, MouseButton, SharedString, Stateful, div, prelude::*, px,
};
use nndesk_application::ports::media::VirtualDisplaySpec;

#[path = "control_center_display_flyouts.rs"]
mod flyouts;

pub(super) use flyouts::active_display_menu_label;
pub use flyouts::{
    ControlCenterCascadeGeometry, OTHER_RESOLUTIONS_FLYOUT_MAX_HEIGHT_PX,
    compute_control_center_cascade_geometry, is_flyout_resolution_selected,
    render_other_resolutions_flyout, render_other_scales_flyout,
};

use crate::{
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        control_center::ControlCenterFlyout,
        display_resolution_model::{
            DisplayResolutionMode, build_display_switcher_labels,
            derive_effective_display_resolution_mode, format_clean_resolution_label,
            resolve_baseline_resolution, resolve_resolution_menu_selection,
            resolve_virtual_display_footer_actions,
        },
    },
    theme::{
        ThemeTokens,
        ui_popup::{
            popup_divider, submenu_cascade_row, submenu_group_title, submenu_option_row,
            submenu_option_row_disabled, submenu_option_row_disabled_with_badge,
        },
    },
};

/// 常用标准系统 DPI 缩放百分比档位。
const DISPLAY_SCALE_STEPS: [(u16, &str); 5] = [
    (100, "100% (推荐)"),
    (125, "125%"),
    (150, "150%"),
    (175, "175%"),
    (200, "200%"),
];

/// 「其他缩放 ›」三级飞出面板的高 DPI 缩放档位。
pub(super) const EXTRA_SCALE_STEPS: [u16; 3] = [225, 250, 300];

/// 解析指定显示器当前生效的分辨率选择模式（兼顾虚拟超级屏新 `display_id` 自动推导与窗口自适应开关）。
pub(super) fn active_resolution_mode_for(
    view: &RemoteSessionView,
    display_id: u16,
) -> DisplayResolutionMode {
    let target_display = view
        .snapshot
        .displays
        .iter()
        .find(|d| d.id == display_id)
        .or_else(|| view.snapshot.displays.first());
    let is_virtual = target_display.is_some_and(|d| d.is_virtual);
    let current_res = target_display
        .map(|d| (d.width, d.height))
        .unwrap_or_else(|| view.effective_resolution());
    let baseline_res = resolve_baseline_resolution(
        &view.baseline_display_resolutions,
        &view.snapshot.displays,
        display_id,
        current_res,
    );
    let local_res = (
        view.local_display_spec.width,
        view.local_display_spec.height,
    );
    derive_effective_display_resolution_mode(
        view.display_resolution_modes.get(&display_id).copied(),
        view.adaptive_window_resolution,
        is_virtual,
        current_res,
        baseline_res,
        local_res,
    )
}

/// 构造支持显式选定态（右侧展示 `W × H` + 强调色 `✓` + `›`）的「其他分辨率」级联菜单行。
///
/// 设计原因：当用户从「其他分辨率」显式选定了某个档位时，在二级菜单级联行直接呈现清晰的强调色 `✓` 与当前宽高，
/// 而在前 3 种跟随/自适应模式下保持无摘要的极简 `其他分辨率 ›`，使 4 项互斥状态一目了然。
fn other_resolution_cascade_row(
    id: impl Into<ElementId>,
    theme: ThemeTokens,
    custom_selected: Option<(u32, u32)>,
    active: bool,
) -> Stateful<Div> {
    let Some((width, height)) = custom_selected else {
        return submenu_cascade_row(id, theme, "其他分辨率", None, active);
    };
    let summary = format_clean_resolution_label(width, height);
    div()
        .id(id)
        .h(theme.metrics.cc_sub_item_height)
        .flex_shrink_0()
        .px(px(8.0))
        .rounded(px(5.0))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .cursor_pointer()
        .text_size(px(12.5))
        .text_color(theme.foreground)
        .when(active, |row| row.bg(theme.hover))
        .hover(move |style| style.bg(theme.hover))
        .child(div().min_w_0().truncate().child("其他分辨率"))
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(4.0))
                .text_size(px(11.5))
                .text_color(if active { theme.accent } else { theme.subtle })
                .child(summary)
                .child(
                    div()
                        .text_color(theme.accent)
                        .font_weight(FontWeight::BOLD)
                        .child("✓"),
                )
                .child("›"),
        )
}

/// 渲染控制中心`显示屏 N (型号)`二级子菜单内容。
pub fn render_display_submenu(
    mut panel: Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let active_display = view
        .snapshot
        .displays
        .iter()
        .find(|d| d.id == active_id)
        .or_else(|| view.snapshot.displays.first());
    let current_scale = active_display
        .map(|d| {
            if d.dpi_scale_percent > 0 {
                d.dpi_scale_percent
            } else {
                d.scale_percent
            }
        })
        .unwrap_or(100);
    let current_res = active_display
        .map(|d| (d.width, d.height))
        .unwrap_or_else(|| view.effective_resolution());
    let baseline_res = resolve_baseline_resolution(
        &view.baseline_display_resolutions,
        &view.snapshot.displays,
        active_id,
        current_res,
    );
    let selection = resolve_resolution_menu_selection(active_resolution_mode_for(view, active_id));

    let footer = resolve_virtual_display_footer_actions(&view.snapshot.displays);
    let has_virtual = footer.in_super_screen || footer.show_close_extend_virtual;
    let local_spec = view.local_display_spec;

    let mode_cap = view.feature_capability(SessionFeature::DisplayModeSwitch);
    let scale_cap = view.feature_capability(SessionFeature::DisplayScaleSwitch);
    let vd_cap = view.feature_capability(SessionFeature::VirtualDisplay);

    if view.snapshot.displays.len() > 1 {
        panel = panel.child(submenu_group_title(theme, "切换显示器"));
        for (display_id, label) in build_display_switcher_labels(&view.snapshot.displays) {
            let stable_id = SharedString::from(format!("sub-disp-{display_id}"));
            panel = panel.child(
                submenu_option_row(stable_id, theme, label, display_id == active_id, false)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.select_display(display_id, cx);
                        view.close_control_center_with_focus(window, cx);
                    })),
            );
        }
        panel = panel.child(popup_divider(theme));
    }

    let follow_local_label = format!(
        "跟随当前显示屏 ({} × {})",
        local_spec.width, local_spec.height
    );
    let follow_remote_label = format!("跟随被控端 ({} × {})", baseline_res.0, baseline_res.1);

    panel = panel.child(submenu_group_title(theme, "分辨率"));
    if mode_cap.enabled {
        let other_active =
            view.control_center.open_flyout == Some(ControlCenterFlyout::OtherResolutions);
        panel = panel
            .child(
                submenu_option_row(
                    "sub-disp-follow-local",
                    theme,
                    follow_local_label,
                    selection.follow_local_checked,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.follow_local_display_resolution(cx);
                    view.close_control_center_with_focus(window, cx);
                })),
            )
            .child(
                submenu_option_row(
                    "sub-disp-follow-remote",
                    theme,
                    follow_remote_label,
                    selection.follow_remote_checked,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.follow_remote_native_resolution(cx);
                    view.close_control_center_with_focus(window, cx);
                })),
            )
            .child(
                submenu_option_row(
                    "sub-disp-adaptive",
                    theme,
                    "自适应当前窗口",
                    selection.adaptive_window_checked,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.enable_adaptive_window_resolution(cx);
                    view.close_control_center_with_focus(window, cx);
                })),
            )
            .child(
                other_resolution_cascade_row(
                    "sub-disp-other-res",
                    theme,
                    selection.custom_selected,
                    other_active,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
                    if *hovered
                        && view
                            .control_center
                            .set_open_flyout(Some(ControlCenterFlyout::OtherResolutions))
                    {
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(|view, _, _, cx| {
                    view.control_center
                        .set_open_flyout(Some(ControlCenterFlyout::OtherResolutions));
                    cx.notify();
                })),
            );
    } else {
        let r1 = mode_cap
            .disabled_reason
            .unwrap_or_else(|| "远端暂不支持动态切换分辨率".to_owned());
        let r2 = r1.clone();
        let r3 = r1.clone();
        panel = panel
            .child(submenu_option_row_disabled(
                "sub-disp-follow-local",
                theme,
                follow_local_label,
                r1.clone(),
                cx.listener(move |view, _, _, cx| {
                    view.show_banner_with_tone(BannerTone::Info, r1.clone(), cx);
                }),
            ))
            .child(if has_virtual {
                submenu_option_row(
                    "sub-disp-follow-remote",
                    theme,
                    follow_remote_label,
                    true,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.follow_remote_native_resolution(cx);
                    view.close_control_center_with_focus(window, cx);
                }))
                .into_any_element()
            } else {
                let r_rem = r2.clone();
                submenu_option_row_disabled(
                    "sub-disp-follow-remote",
                    theme,
                    follow_remote_label,
                    r2,
                    cx.listener(move |view, _, _, cx| {
                        view.show_banner_with_tone(BannerTone::Info, r_rem.clone(), cx);
                    }),
                )
                .into_any_element()
            })
            .child(submenu_option_row_disabled(
                "sub-disp-other-res",
                theme,
                "其他分辨率",
                r3.clone(),
                cx.listener(move |view, _, _, cx| {
                    view.show_banner_with_tone(BannerTone::Info, r3.clone(), cx);
                }),
            ));
    }

    panel = panel
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "缩放"));

    if scale_cap.enabled {
        for (pct, label) in DISPLAY_SCALE_STEPS {
            let stable_id = SharedString::from(format!("sub-scale-{pct}"));
            panel = panel.child(
                submenu_option_row(stable_id, theme, label, current_scale == pct, false)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.apply_remote_display_scale(active_id, pct, cx);
                        view.close_control_center_with_focus(window, cx);
                    })),
            );
        }
        let extra_active =
            view.control_center.open_flyout == Some(ControlCenterFlyout::OtherScales);
        let extra_summary = EXTRA_SCALE_STEPS
            .contains(&current_scale)
            .then(|| SharedString::from(format!("{current_scale}%")));
        panel = panel.child(
            submenu_cascade_row(
                "sub-scale-other",
                theme,
                "其他缩放",
                extra_summary,
                extra_active,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
                if *hovered
                    && view
                        .control_center
                        .set_open_flyout(Some(ControlCenterFlyout::OtherScales))
                {
                    cx.notify();
                }
            }))
            .on_click(cx.listener(|view, _, _, cx| {
                view.control_center
                    .set_open_flyout(Some(ControlCenterFlyout::OtherScales));
                cx.notify();
            })),
        );
    } else {
        let reason = scale_cap
            .disabled_reason
            .unwrap_or_else(|| "远端暂不支持调整缩放比例".to_owned());
        panel = panel.child(submenu_option_row_disabled(
            "sub-scale-disabled",
            theme,
            "缩放 100% – 200%",
            reason.clone(),
            cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
            }),
        ));
    }

    panel = panel.child(popup_divider(theme));
    if vd_cap.enabled {
        if footer.in_super_screen {
            panel = panel.child(
                submenu_option_row("sub-vd-close", theme, "退出超级屏", false, false)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.restore_physical_displays(window, cx);
                    })),
            );
        } else {
            let vd_spec = VirtualDisplaySpec::super_screen(
                local_spec.width,
                local_spec.height,
                local_spec.refresh_hz,
            );
            panel = panel.child(
                submenu_option_row("sub-vd-enable", theme, "切换使用超级屏", false, false)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.request_virtual_display(vd_spec, None, Some(window), cx);
                    })),
            );
            if footer.show_close_extend_virtual {
                panel = panel.child(
                    submenu_option_row(
                        "sub-vd-close-extend",
                        theme,
                        "关闭扩展虚拟屏",
                        false,
                        false,
                    )
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.restore_physical_displays(window, cx);
                    })),
                );
            }
        }
    } else {
        let badge = vd_cap.badge_or_default();
        let reason = vd_cap.disabled_reason.unwrap_or_else(|| {
            "远端尚未安装虚拟屏驱动，请在被控端「设置 → 驱动」一键安装".to_owned()
        });
        panel = panel.child(submenu_option_row_disabled_with_badge(
            "sub-vd-enable",
            theme,
            if footer.in_super_screen {
                "退出超级屏"
            } else {
                "切换使用超级屏"
            },
            badge,
            reason.clone(),
            cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
            }),
        ));
    }

    panel
}
