//! 控制中心「显示」分页：统一序号多屏列表、四态互斥分辨率适配与内联 `{W} × {H}` 网格、
//! 系统 DPI 缩放，以及子模块 `control_center_display_window.rs` 中的虚拟显示器与窗口形态卡片。
//!
//! @author kongweiguang

#[path = "control_center_display_screens.rs"]
mod screens_card;
#[path = "control_center_display_window.rs"]
mod window_cards;

use gpui_kit::{AnyElement, Context, MouseButton, SharedString, div, prelude::*, px};

use crate::{
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        control_center_kit::{apple_group_card, apple_option_row, apple_section_header},
        display_resolution_model::{
            DisplayResolutionMode, derive_effective_display_resolution_mode,
            format_clean_resolution_label, resolve_baseline_resolution,
            resolve_resolution_menu_selection,
        },
    },
    theme::ThemeTokens,
};
use screens_card::render_screens_card;
use window_cards::{
    CustomResolutionGridSpec, render_custom_resolution_grid, render_scale_card,
    render_virtual_display_card, render_window_card,
};

/// 小窗不透明度快捷档位（百分比：`100% / 80% / 60% / 40%`）。
pub const MINI_OPACITY_STEPS: [u8; 4] = [100, 80, 60, 40];

/// 判断「指定分辨率」网格内某项候选分辨率是否处于当前选中态。
pub const fn is_flyout_resolution_selected(
    custom_selected: Option<(u32, u32)>,
    adaptive_window_resolution: bool,
    current_res: (u32, u32),
    candidate_res: (u32, u32),
) -> bool {
    if adaptive_window_resolution {
        return false;
    }
    match custom_selected {
        Some((cw, ch)) => cw == candidate_res.0 && ch == candidate_res.1,
        None => current_res.0 == candidate_res.0 && current_res.1 == candidate_res.1,
    }
}

/// 解析指定显示器当前生效的分辨率模式。
fn active_resolution_mode_for(view: &RemoteSessionView, display_id: u16) -> DisplayResolutionMode {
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

/// 渲染控制中心「显示」分页。
pub(crate) fn render_display_tab(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(render_screens_card(view, theme, cx))
        .child(render_resolution_card(view, theme, cx))
        .child(render_scale_card(view, theme, cx))
        .child(render_virtual_display_card(view, theme, cx))
        .child(render_window_card(view, theme, cx))
        .into_any_element()
}

/// 渲染「分辨率适配」四态互斥分组卡片及内联可滚动 `{W} × {H}` 网格。
fn render_resolution_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let active_display = view
        .snapshot
        .displays
        .iter()
        .find(|d| d.id == active_id)
        .or_else(|| view.snapshot.displays.first());
    let is_virtual = active_display.is_some_and(|d| d.is_virtual);
    let current_res = active_display
        .map(|d| (d.width, d.height))
        .unwrap_or_else(|| view.effective_resolution());
    let baseline_res = resolve_baseline_resolution(
        &view.baseline_display_resolutions,
        &view.snapshot.displays,
        active_id,
        current_res,
    );
    let local_spec = view.local_display_spec;
    let selection = resolve_resolution_menu_selection(active_resolution_mode_for(view, active_id));
    let mode_cap = view.feature_capability(SessionFeature::DisplayModeSwitch);
    let mode_reason = mode_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| "远端暂不支持动态切换分辨率".to_owned());

    let custom_meta = selection
        .custom_selected
        .map(|(w, h)| SharedString::from(format_clean_resolution_label(w, h)));

    let mut card = apple_group_card(theme).child(apple_section_header(
        theme,
        "分辨率适配",
        Some(SharedString::from(format_clean_resolution_label(
            current_res.0,
            current_res.1,
        ))),
    ));

    let (r_local, r_remote, r_adapt, r_custom) = (
        mode_reason.clone(),
        mode_reason.clone(),
        mode_reason.clone(),
        mode_reason,
    );

    card = card
        .child(
            apple_option_row(
                "cc-disp-res-local",
                theme,
                "匹配本地屏幕",
                Some(SharedString::from(format_clean_resolution_label(
                    local_spec.width,
                    local_spec.height,
                ))),
                selection.follow_local_checked,
            )
            .when(!mode_cap.enabled, |r| r.opacity(0.48).cursor_not_allowed())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |view, _, window, cx| {
                if mode_cap.enabled {
                    view.follow_local_display_resolution(cx);
                    view.close_control_center_with_focus(window, cx);
                } else {
                    view.show_banner_with_tone(BannerTone::Info, r_local.clone(), cx);
                }
            })),
        )
        .child(
            apple_option_row(
                "cc-disp-res-remote",
                theme,
                "远端原生",
                Some(SharedString::from(format_clean_resolution_label(
                    baseline_res.0,
                    baseline_res.1,
                ))),
                selection.follow_remote_checked,
            )
            .when(!mode_cap.enabled && !is_virtual, |r| {
                r.opacity(0.48).cursor_not_allowed()
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |view, _, window, cx| {
                if mode_cap.enabled || is_virtual {
                    view.follow_remote_native_resolution(cx);
                    view.close_control_center_with_focus(window, cx);
                } else {
                    view.show_banner_with_tone(BannerTone::Info, r_remote.clone(), cx);
                }
            })),
        )
        .child(
            apple_option_row(
                "cc-disp-res-adaptive",
                theme,
                "随窗自适应",
                None,
                selection.adaptive_window_checked,
            )
            .when(!mode_cap.enabled, |r| r.opacity(0.48).cursor_not_allowed())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |view, _, window, cx| {
                if mode_cap.enabled {
                    view.enable_adaptive_window_resolution(cx);
                    view.close_control_center_with_focus(window, cx);
                } else {
                    view.show_banner_with_tone(BannerTone::Info, r_adapt.clone(), cx);
                }
            })),
        )
        .child(
            apple_option_row(
                "cc-disp-res-custom-toggle",
                theme,
                if view.control_center.show_more_resolutions {
                    "指定分辨率 ▾"
                } else {
                    "指定分辨率 ▸"
                },
                custom_meta,
                selection.custom_selected.is_some(),
            )
            .when(!mode_cap.enabled, |r| r.opacity(0.48).cursor_not_allowed())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |view, _, _, cx| {
                if mode_cap.enabled {
                    view.control_center.show_more_resolutions =
                        !view.control_center.show_more_resolutions;
                    if view.control_center.show_more_resolutions {
                        view.request_display_modes_if_needed();
                    }
                    cx.notify();
                } else {
                    view.show_banner_with_tone(BannerTone::Info, r_custom.clone(), cx);
                }
            })),
        );

    if view.control_center.show_more_resolutions && mode_cap.enabled {
        card = card.child(render_custom_resolution_grid(
            view,
            CustomResolutionGridSpec {
                active_id,
                is_virtual,
                current_res,
                baseline_res,
                custom_selected: selection.custom_selected,
            },
            theme,
            cx,
        ));
    }

    card.into_any_element()
}
