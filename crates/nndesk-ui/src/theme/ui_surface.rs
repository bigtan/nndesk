//! 共享表面几何、徽标、空态与原生窗口控制封装，纯展示层且不持有业务状态。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Div, FontWeight, Hsla, Pixels, Role, SharedString, Window, WindowControlArea,
    assets::IconName,
    component::{Icon, Sizable as _},
    div, linear_color_stop, linear_gradient,
    prelude::*,
    px,
};
use nndesk_domain::DeviceOs;

use crate::theme::ThemeTokens;

/// 构造统一圆角与细边框的内容面板卡片（对应原型 `.panel-card`）。
pub fn panel_card(theme: ThemeTokens) -> Div {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .p(theme.metrics.panel_padding)
        .gap(px(14.0))
        .rounded(theme.radius_panel)
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface_subtle)
        .text_color(theme.foreground)
}

/// 构造带右侧次级说明的区块标题行（对应原型 `.section-title`）。
pub fn section_header(
    theme: ThemeTokens,
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .min_w_0()
        .gap(theme.metrics.gap)
        .child(
            div()
                .text_size(theme.text_sm)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(title.into()),
        )
        .when_some(subtitle, |row, subtitle| {
            row.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.subtle)
                    .child(subtitle),
            )
        })
}

/// 渲染 `2ⁿ`（2 的 n 次方）几何品牌徽标：深蓝至青蓝 135° 渐变圆角徽章 + 粗体 `2` 与右上角精致上标 `n`。
///
/// 在主控台 `22px` 与会话顶栏 `20px` 尺寸下均采用像素对齐微偏移，保证极客极简辨识度与边缘锐度。
pub fn brand_mark(theme: ThemeTokens, size_px: f32) -> Div {
    let base_font = (size_px * 0.59).max(11.0);
    let exp_font = (size_px * 0.38).max(8.0);
    let badge_bg = linear_gradient(
        135.0,
        linear_color_stop(theme.brand_start, 0.0),
        linear_color_stop(theme.brand_end, 1.0),
    );
    div()
        .relative()
        .w(px(size_px))
        .h(px(size_px))
        .flex_shrink_0()
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(theme.brand_border)
        .bg(badge_bg)
        .text_color(theme.primary_foreground)
        .child(
            div()
                .absolute()
                .left(px((size_px * 0.16).round()))
                .top(px((size_px * 0.14).round()))
                .text_size(px(base_font))
                .line_height(px(base_font))
                .font_weight(FontWeight::EXTRA_BOLD)
                .child("2"),
        )
        .child(
            div()
                .absolute()
                .right(px((size_px * 0.15).round()))
                .top(px((size_px * 0.09).round()))
                .text_size(px(exp_font))
                .line_height(px(exp_font))
                .font_weight(FontWeight::BOLD)
                .child("n"),
        )
}

/// 渲染 `7px` 在线/离线状态圆点。
pub fn status_dot(theme: ThemeTokens, online: bool) -> Div {
    div()
        .w(px(7.0))
        .h(px(7.0))
        .flex_shrink_0()
        .rounded_full()
        .bg(if online {
            theme.success_dot
        } else {
            theme.os_offline
        })
}

/// 渲染侧栏与设备卡片的 `20px` 操作系统字母徽标（`W` / `M` / `L` / `?`）。
pub fn os_badge(theme: ThemeTokens, os: DeviceOs, online: bool) -> Div {
    let (label, bg) = if !online {
        let code = match os {
            DeviceOs::Windows => "W",
            DeviceOs::MacOs => "M",
            DeviceOs::Linux => "L",
            DeviceOs::Unknown => "?",
        };
        (code, theme.os_offline)
    } else {
        match os {
            DeviceOs::Windows => ("W", theme.os_windows),
            DeviceOs::MacOs => ("M", theme.os_macos),
            DeviceOs::Linux => ("L", theme.os_linux),
            DeviceOs::Unknown => ("?", theme.muted),
        }
    };
    div()
        .w(px(20.0))
        .h(px(20.0))
        .flex_shrink_0()
        .rounded(px(5.0))
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .text_color(theme.primary_foreground)
        .text_size(px(10.0))
        .font_weight(FontWeight::BOLD)
        .child(label)
}

/// 渲染轻量强调标签（如侧栏 `LAN` / `P2P` 或预设 `144Hz` / `4:4:4`）。
pub fn soft_tag(theme: ThemeTokens, text: impl Into<SharedString>) -> Div {
    div()
        .px(px(5.0))
        .py(px(1.0))
        .flex_shrink_0()
        .rounded(theme.radius_sm)
        .bg(theme.accent_soft)
        .text_color(theme.accent)
        .text_size(px(10.0))
        .font_weight(FontWeight::SEMIBOLD)
        .child(text.into())
}

/// 渲染等宽轻元数据徽标（如 `Iroh Direct · 4 ms`、`NVENC HEVC 10-bit`）。
pub fn mono_meta_badge(theme: ThemeTokens, text: impl Into<SharedString>) -> Div {
    div()
        .px(px(8.0))
        .py(px(2.0))
        .flex_shrink_0()
        .rounded(theme.radius_sm)
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface_subtle)
        .font_family(ThemeTokens::mono_font_family())
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .child(text.into())
}

/// 渲染在线/离线状态胶囊（深色模式附细描边避免融进窗口底色，在线态保持高对比白字配绿点）。
pub fn status_pill(theme: ThemeTokens, online: bool, label: impl Into<SharedString>) -> Div {
    let (bg, fg) = theme.status_pill_colors(online);
    let border = if online {
        theme.success_pill_border
    } else {
        theme.border
    };
    div()
        .px(px(10.0))
        .py(px(3.0))
        .flex()
        .items_center()
        .gap(px(6.0))
        .flex_shrink_0()
        .rounded_full()
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_color(fg)
        .text_size(theme.text_xs)
        .font_weight(FontWeight::SEMIBOLD)
        .child(status_dot(theme, online))
        .child(label.into())
}

/// 渲染结构化空态容器，用于无设备、无发现节点或无传输任务时清晰引导下一步。
pub fn empty_state(
    theme: ThemeTokens,
    icon: IconName,
    title: impl Into<SharedString>,
    detail: Option<SharedString>,
) -> Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(theme.metrics.gap_sm)
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.section_gap)
        .text_center()
        .child(
            Icon::new(icon)
                .size(theme.metrics.icon_size)
                .text_color(theme.muted),
        )
        .child(
            div()
                .text_size(theme.text_sm)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(title.into()),
        )
        .when_some(detail, |box_el, detail| {
            box_el.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(detail),
            )
        })
}

/// 渲染顶栏右侧细竖分隔线。
pub fn titlebar_separator(theme: ThemeTokens) -> Div {
    div()
        .w(px(1.0))
        .h(px(14.0))
        .mx(px(4.0))
        .flex_shrink_0()
        .bg(theme.border)
}

/// 渲染原生无框窗口控制按钮组（最小化 / 最大化还原 / 关闭），命中交给平台 `WindowControlArea`。
pub fn native_window_controls(
    id_prefix: &'static str,
    height: Pixels,
    window: &Window,
    theme: ThemeTokens,
) -> AnyElement {
    let supported = window.window_controls();
    let mut controls = div()
        .id((id_prefix, 0u32))
        .flex()
        .flex_row()
        .items_center()
        .flex_shrink_0()
        .h(height);

    if supported.minimize {
        controls = controls.child(window_control_button(
            (id_prefix, 1u32),
            WindowControlArea::Min,
            IconName::WindowMinimize,
            "最小化窗口",
            height,
            false,
            theme,
        ));
    }

    if supported.maximize {
        let (icon, label) = if window.is_maximized() {
            (IconName::WindowRestore, "还原窗口")
        } else {
            (IconName::WindowMaximize, "最大化窗口")
        };
        controls = controls.child(window_control_button(
            (id_prefix, 2u32),
            WindowControlArea::Max,
            icon,
            label,
            height,
            false,
            theme,
        ));
    }

    controls
        .child(window_control_button(
            (id_prefix, 3u32),
            WindowControlArea::Close,
            IconName::WindowClose,
            "关闭窗口",
            height,
            true,
            theme,
        ))
        .into_any_element()
}

/// 渲染单个系统窗口控制按钮，关闭按钮悬停采用语义窗口关闭红底配高对比白字。
fn window_control_button(
    id: (&'static str, u32),
    area: WindowControlArea,
    icon: IconName,
    aria_label: &'static str,
    height: Pixels,
    is_close: bool,
    theme: ThemeTokens,
) -> AnyElement {
    let hover_bg: Hsla = if is_close {
        theme.window_close_hover
    } else {
        theme.hover
    };
    let hover_fg: Hsla = if is_close {
        theme.primary_foreground
    } else {
        theme.foreground
    };

    div()
        .id(id)
        .w(theme.metrics.window_control_width)
        .h(height)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .text_color(theme.muted)
        .role(Role::Button)
        .aria_label(aria_label)
        .window_control_area(area)
        .hover(move |style| style.bg(hover_bg).text_color(hover_fg))
        .active(move |style| style.bg(theme.selected).text_color(hover_fg))
        .child(Icon::new(icon).small())
        .into_any_element()
}
