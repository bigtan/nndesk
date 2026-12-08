//! 控制中心显示屏设置的三级飞出面板渲染：极简纯净`其他分辨率 ›`与`其他缩放 ›`。
//!
//! 拆离自 `session/control_center_display.rs`（对齐 `control_center_quality_flyout.rs` 拆分惯例）以保持单文件 `< 500` 行：
//! - `其他分辨率 ›`：无冗余标题、无 `(4K)`/`@ 60Hz` 后缀噪音，物理屏仅展示真实支持模式，虚拟屏融合标准预设，按宽优先降序完整滚动；
//! - 点击任意分辨率或高 DPI 缩放档位后立即收起菜单并将键盘焦点与系统热键钩子归还远控画布。
//!
//! @author kongweiguang

use gpui_kit::{Context, Div, MouseButton, SharedString, div, prelude::*, px};

use super::{EXTRA_SCALE_STEPS, active_resolution_mode_for};
use crate::{
    session::{
        RemoteSessionView,
        display_resolution_model::{
            OTHER_RESOLUTIONS_FLYOUT_WIDTH_PX, build_clean_resolution_candidates,
            format_clean_resolution_label, resolve_baseline_resolution,
            resolve_resolution_menu_selection,
        },
    },
    theme::{
        ThemeTokens,
        ui_popup::{compact_pill, submenu_group_title, submenu_option_row},
    },
};

/// 渲染极简纯净的`其他分辨率 ›`三级飞出面板：
/// 物理屏仅展示被控端真实支持的模式，虚拟屏合并标准高分预设，按宽度优先降序完整滚动呈现。
pub fn render_other_resolutions_flyout(
    mut panel: Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    panel = panel.w(px(OTHER_RESOLUTIONS_FLYOUT_WIDTH_PX));

    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let active_display = view
        .snapshot
        .displays
        .iter()
        .find(|d| d.id == active_id)
        .or_else(|| view.snapshot.displays.first());
    let is_virtual_display = active_display.is_some_and(|d| d.is_virtual);
    let current_res = active_display
        .map(|d| (d.width, d.height))
        .unwrap_or_else(|| view.effective_resolution());
    let baseline_res = resolve_baseline_resolution(
        &view.baseline_display_resolutions,
        &view.snapshot.displays,
        active_id,
        current_res,
    );
    let fallback_hz = view.snapshot.profile.target_fps.clamp(30, 240);
    let fallback_resolutions = [
        (current_res.0, current_res.1, fallback_hz),
        (baseline_res.0, baseline_res.1, fallback_hz),
    ];

    let reported = view.bridge.available_display_modes(active_id);
    let candidates =
        build_clean_resolution_candidates(&reported, is_virtual_display, &fallback_resolutions);
    let selection = resolve_resolution_menu_selection(active_resolution_mode_for(view, active_id));

    for mode in candidates {
        let w = mode.width;
        let h = mode.height;
        let hz = mode.refresh_hz;
        let selected = selection.custom_selected == Some((w, h));
        let label = format_clean_resolution_label(w, h);
        let stable_id = SharedString::from(format!("flyout-res-{w}x{h}"));
        panel = panel.child(
            submenu_option_row(stable_id, theme, label, selected, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.apply_remote_display_mode(active_id, w, h, hz, cx);
                    view.close_control_center_with_focus(window, cx);
                })),
        );
    }
    panel
}

/// 渲染`其他缩放 ›`三级飞出面板（`225% / 250% / 300%`），点击档位立即生效并收起菜单归还画布焦点。
pub fn render_other_scales_flyout(
    mut panel: Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let current_scale = view
        .snapshot
        .displays
        .iter()
        .find(|d| d.id == active_id)
        .map(|d| {
            if d.dpi_scale_percent > 0 {
                d.dpi_scale_percent
            } else {
                d.scale_percent
            }
        })
        .unwrap_or(100);

    panel = panel.child(submenu_group_title(theme, "高分屏扩展缩放"));
    let mut row = div()
        .flex_shrink_0()
        .px(px(6.0))
        .py(px(4.0))
        .flex()
        .items_center()
        .gap(px(4.0));
    for pct in EXTRA_SCALE_STEPS {
        let stable_id = SharedString::from(format!("flyout-scale-{pct}"));
        let label = format!("{pct}%");
        row = row.child(compact_pill(
            stable_id,
            label,
            current_scale == pct,
            theme,
            cx.listener(move |view, _, window, cx| {
                view.apply_remote_display_scale(active_id, pct, cx);
                view.close_control_center_with_focus(window, cx);
            }),
        ));
    }
    panel.child(row)
}
