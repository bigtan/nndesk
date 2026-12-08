//! 控制中心显示屏设置的三级飞出面板渲染、级联防遮挡高度预算与当前档位高亮逻辑。
//!
//! 拆离自 `session/control_center_display.rs` 与 `session/control_center.rs` 以保持单文件 `< 500` 行：
//! - 级联几何纯函数：将二/三级面板最大高度收敛在 36px 顶栏下方安全区，并将 `其他分辨率` 封顶在 `440px` 且对齐 `sub_top`，根绝遮挡顶栏；
//! - `其他分辨率 ›`：无冗余标题与后缀噪音，且在 `!adaptive_window_resolution` 时对当前生效分辨率高亮 `✓`；
//! - 点击任意分辨率或高 DPI 缩放档位后立即收起菜单并将键盘焦点与系统热键钩子归还远控画布。
//!
//! @author kongweiguang

use gpui_kit::{Context, Div, MouseButton, SharedString, div, prelude::*, px};

use super::{EXTRA_SCALE_STEPS, active_resolution_mode_for};
use crate::{
    session::{
        RemoteSessionView,
        control_center::ControlCenterFlyout,
        display_resolution_model::{
            OTHER_RESOLUTIONS_FLYOUT_WIDTH_PX, build_clean_resolution_candidates,
            format_clean_resolution_label, resolve_baseline_resolution,
            resolve_resolution_menu_selection,
        },
        topbar::{effective_display_tabs, format_display_tab_title},
    },
    theme::{
        ThemeTokens,
        ui_popup::{compact_pill, submenu_group_title, submenu_option_row},
    },
};

/// 「其他分辨率 ›」三级飞出面板的最大垂直高度上限（像素）：约容纳 13~14 行，避免 20+ 模式撑满全窗。
pub const OTHER_RESOLUTIONS_FLYOUT_MAX_HEIGHT_PX: f32 = 440.0;

/// 控制中心二级级联子菜单与三级飞出面板的垂直锚定坐标与最大可滚动高度预算。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControlCenterCascadeGeometry {
    /// 二级级联子菜单的最大高度（严格收敛在 36px 顶栏下方安全区内）。
    pub submenu_max_height_px: f32,
    /// 二级级联子菜单的目标顶部 Y 坐标（正常窗口下严格 `>= top_offset_px`）。
    pub submenu_top_px: f32,
    /// 三级飞出面板的最大高度（`OtherResolutions` 进一步封顶为 `440px`）。
    pub flyout_max_height_px: f32,
    /// 三级飞出面板的目标顶部 Y 坐标（`OtherResolutions` 与 `submenu_top_px` 齐平）。
    pub flyout_top_px: f32,
}

/// 计算控制中心二级子菜单与三级飞出面板的垂直定位与最大高度预算。
///
/// 设计原因与防遮挡约束：
/// - 旧逻辑 `max_panel_h = vh - 16.0` 会让 20+ 项的「其他分辨率」撑满整窗高度，随后被 `snap_to_window_with_margin(px(8.0))`
///   向上顶到 `y = 8.0`，遮挡 36px 顶栏页签且贴底局促；
/// - 现统一收敛至顶栏下方安全高度 `below_topbar_max_h = (vh - top_offset_px - 12.0).max(180.0)`：
///   因为 `(vh - 8.0) - (vh - top_offset_px - 12.0) = top_offset_px + 4.0 > top_offset_px`，即便触发底边 `8px` 防裁切上移，
///   面板顶部 `y` 仍恒 `>= top_offset_px`，从数学上保证绝不侵入 36px 顶栏；
/// - `OtherResolutions` 额外将高度封顶为 `below_topbar_max_h.min(440.0)` 并锚定在 `sub_top`，保持紧凑悬浮比例。
pub fn compute_control_center_cascade_geometry(
    viewport_height_px: f32,
    top_offset_px: f32,
    submenu_offset_px: f32,
    flyout: Option<ControlCenterFlyout>,
) -> ControlCenterCascadeGeometry {
    let vh = viewport_height_px.max(160.0);
    // 严格收敛在顶栏下方安全区：极扁视口下也不得反超 `vh - top_offset_px - 12.0`，杜绝侵入 36px 顶栏。
    let safe_below_topbar = (vh - top_offset_px - 12.0).max(80.0);
    let below_topbar_max_h = safe_below_topbar.min((vh - 16.0).max(80.0));
    let min_top = top_offset_px.min((vh - below_topbar_max_h - 8.0).max(8.0));
    let max_sub_top = (vh - below_topbar_max_h.min(180.0) - 8.0).max(min_top);
    let sub_top = (top_offset_px + submenu_offset_px).clamp(min_top, max_sub_top);
    let (flyout_top_px, flyout_max_height_px) = match flyout {
        Some(ControlCenterFlyout::OtherResolutions) => (
            sub_top,
            below_topbar_max_h.min(OTHER_RESOLUTIONS_FLYOUT_MAX_HEIGHT_PX),
        ),
        Some(_) => {
            let max_flyout_top = (vh - below_topbar_max_h.min(160.0) - 8.0).max(min_top);
            (
                (sub_top + 28.0).clamp(min_top, max_flyout_top),
                below_topbar_max_h,
            )
        }
        None => (sub_top, below_topbar_max_h),
    };
    ControlCenterCascadeGeometry {
        submenu_max_height_px: below_topbar_max_h,
        submenu_top_px: sub_top,
        flyout_max_height_px,
        flyout_top_px,
    }
}

/// 统一计算二级子菜单与三级飞出面板的精确水平左边界 `(sub_x, flyout_x)`，彻底消除预测坐标与 `anchored` 隐式贴边脱节：
/// - 优先向左逐级展开（`main -> sub -> flyout`）；
/// - 窄窗或 `520×340` 小窗放不下三栏时，按可用空间自动向右侧展开或紧凑阶梯错位，保证三级面板不把二级触发区完全盖死且严格留在 `[8, vw - w - 8]` 视口内。
pub fn compute_control_center_horizontal_positions(
    viewport_width_px: f32,
    main_x: f32,
    main_w: f32,
    sub_w: f32,
    flyout_w: f32,
) -> (f32, f32) {
    const MARGIN: f32 = 8.0;
    const GAP: f32 = 6.0;
    let vw = viewport_width_px.max(320.0);

    let sub_x = if main_x - GAP - sub_w >= MARGIN {
        main_x - GAP - sub_w
    } else if main_x + main_w + GAP + sub_w <= vw - MARGIN {
        main_x + main_w + GAP
    } else {
        (vw - sub_w - MARGIN).max(MARGIN)
    };

    let flyout_x = if sub_x - GAP - flyout_w >= MARGIN {
        sub_x - GAP - flyout_w
    } else if sub_x + sub_w + GAP + flyout_w <= vw - MARGIN {
        sub_x + sub_w + GAP
    } else {
        // 极窄小窗（如 520px）下贴左安全边展示，与靠右停靠的二级菜单形成清晰水平阶梯错位。
        MARGIN
    };

    (sub_x, flyout_x)
}

/// 判断「其他分辨率 ›」三级飞出列表内某一行候选分辨率是否应展示右侧勾选符 `✓`。
///
/// 设计原因与互斥约束：
/// - 二级子菜单中 4 项分辨率模式（跟随当前屏 / 跟随被控端 / 自适应当前窗口 / 其他分辨率）维持 `ResolutionMenuSelectionState` 严格四选一互斥；
/// - 但在三级飞出长列表内部，只要未开启「自适应当前窗口」（`!adaptive_window_resolution`），无论当前处于显式选定态还是跟随态，
///   均对当前生效档位高亮单个 `✓`（若正处于显式切换在途态，则优先高亮目标 `custom_selected` 避免出现双勾），方便用户一眼定位当前分辨率。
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

/// 解析控制中心首行「显示屏 N (型号)」的真实标题，与顶栏页签及二级切换列表命名保持 1:1 一致。
pub(in crate::session) fn active_display_menu_label(view: &RemoteSessionView) -> String {
    let tabs = effective_display_tabs(&view.snapshot.displays);
    let physical_count = tabs.iter().filter(|d| !d.is_virtual).count();
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let mut virtual_ord = 0usize;
    for (idx, disp) in tabs.iter().enumerate() {
        if disp.is_virtual {
            virtual_ord += 1;
        }
        if disp.id == active_id {
            let is_super = disp.is_virtual && (physical_count == 0 || disp.name.contains("超级屏"));
            return format_display_tab_title(disp, idx, virtual_ord, is_super);
        }
    }
    tabs.first()
        .map(|d| {
            format_display_tab_title(
                d,
                0,
                usize::from(d.is_virtual),
                d.is_virtual && physical_count == 0,
            )
        })
        .unwrap_or_else(|| "显示屏 1".to_owned())
}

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
        let selected = is_flyout_resolution_selected(
            selection.custom_selected,
            view.adaptive_window_resolution,
            current_res,
            (w, h),
        );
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
