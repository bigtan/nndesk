//! 远程桌面会话窗口 `36px` 超薄顶栏：品牌小标、设备名、贴底显示器标签、三格信号格、计时器、
//! 麦克风开关、`控制中心` 胶囊按钮与原生窗口控制。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString, Window, WindowControlArea,
    assets::IconName,
    component::{Icon, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};
use nndesk_application::DisplayDescriptor;
use nndesk_domain::{AccessMode, TransportPathKind};

use crate::{
    session::RemoteSessionView,
    theme::{
        ThemeTokens,
        ui_surface::{brand_mark, native_window_controls, soft_tag, titlebar_separator},
    },
};

/// 渲染 `36px` 超薄远程会话顶栏，让 95% 以上窗口面积留给远端画面。
pub fn render(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let height = theme.metrics.session_topbar_height;
    let displays = effective_display_tabs(&view.snapshot.displays);
    let active_display_id = view.snapshot.active_display_id.unwrap_or(0);
    let elapsed_text = view.formatted_elapsed();
    let net_tooltip = SharedString::from(network_tooltip(&view.snapshot.telemetry));
    let signal_level = compute_signal_bars(&view.snapshot.telemetry);
    let signal_color = match view.snapshot.telemetry.path_kind {
        TransportPathKind::DirectLan | TransportPathKind::DirectWan => theme.success_dot,
        TransportPathKind::Relay => theme.warning,
        TransportPathKind::Connecting => theme.subtle,
    };
    let mic_enabled = view.mic_passthrough_enabled;
    let cc_open = view.control_center.open;
    let view_only = view.snapshot.access_mode == AccessMode::ViewOnly;

    let mut tabs_row = div().flex().items_end().h_full().gap(px(2.0)).pt(px(4.0));

    for display in displays {
        let is_active = display.id == active_display_id;
        let display_id = display.id;
        let label = display_tab_label(&display);
        let tip = SharedString::from(format!(
            "{}（{}×{} @ {}Hz）",
            display.name, display.width, display.height, display.refresh_hz
        ));
        let stable_id = SharedString::from(format!("session-display-tab-{display_id}"));

        tabs_row = tabs_row.child(
            div()
                .id(stable_id)
                .h(px(31.0))
                .px(px(13.0))
                .rounded_t(px(7.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .cursor_pointer()
                .text_size(theme.text_xs)
                .when(is_active, |tab| {
                    tab.bg(theme.background)
                        .text_color(theme.foreground)
                        .font_weight(FontWeight::SEMIBOLD)
                })
                .when(!is_active, |tab| {
                    tab.text_color(theme.muted)
                        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
                })
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.select_display(display_id, cx);
                }))
                .when(display.is_virtual, |tab| {
                    tab.child(Icon::new(IconName::MonitorPlay).size(px(13.0)))
                })
                .child(label),
        );
    }

    div()
        .id("session-topbar")
        .h(height)
        .w_full()
        .flex_shrink_0()
        .pl(px(10.0))
        .bg(theme.sidebar)
        .border_b_1()
        .border_color(theme.border)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .items_center()
                .h_full()
                .gap(px(8.0))
                .flex_shrink_0()
                .child(brand_mark(theme, 20.0))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .pr(px(4.0))
                        .child(view.device_name.clone()),
                )
                .child(tabs_row)
                .child(
                    div()
                        .id("session-net-indicator")
                        .ml(px(8.0))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .tooltip(move |window, cx| {
                            Tooltip::new(net_tooltip.clone()).build(window, cx)
                        })
                        .child(render_signal_bars(signal_level, signal_color, theme))
                        .child(elapsed_text),
                )
                .when(view_only, |left| left.child(soft_tag(theme, "观看模式"))),
        )
        .child(
            div()
                .id("session-topbar-drag-space")
                .flex_1()
                .min_w(px(36.0))
                .h_full()
                .window_control_area(WindowControlArea::Drag),
        )
        .child(
            div()
                .flex()
                .items_center()
                .h_full()
                .flex_shrink_0()
                .gap(px(4.0))
                .child(
                    div()
                        .id("session-mic-toggle")
                        .w(px(30.0))
                        .h(px(26.0))
                        .rounded(theme.radius_ctrl)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(if mic_enabled {
                            theme.accent
                        } else {
                            theme.muted
                        })
                        .when(mic_enabled, |btn| btn.bg(theme.accent_soft))
                        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
                        .tooltip(move |window, cx| {
                            let label = if mic_enabled {
                                "麦克风透传（已开启）"
                            } else {
                                "麦克风透传（已静音）"
                            };
                            Tooltip::new(label).build(window, cx)
                        })
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.toggle_mic_passthrough(cx);
                        }))
                        .child(
                            Icon::new(if mic_enabled {
                                IconName::Mic
                            } else {
                                IconName::MicOff
                            })
                            .size(px(15.0)),
                        ),
                )
                .child(
                    div()
                        .id("session-control-center-trigger")
                        .h(px(26.0))
                        .px(px(10.0))
                        .rounded(theme.radius_ctrl)
                        .border_1()
                        .border_color(if cc_open {
                            theme.border
                        } else {
                            theme.background.opacity(0.0)
                        })
                        .bg(if cc_open {
                            theme.hover
                        } else {
                            theme.background.opacity(0.0)
                        })
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .cursor_pointer()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .hover(move |style| style.bg(theme.hover).border_color(theme.border))
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.toggle_control_center(cx);
                            cx.stop_propagation();
                        }))
                        .child(Icon::new(IconName::SlidersHorizontal).size(px(14.0)))
                        .child("控制中心"),
                )
                .child(titlebar_separator(theme))
                .child(native_window_controls(
                    "session-win-ctrl",
                    height,
                    window,
                    theme,
                )),
        )
        .into_any_element()
}

/// 渲染三格信号强度条，低于当前质量等级的格以弱灰显式呈现，禁止恒满格假象。
fn render_signal_bars(level: u8, active_color: gpui_kit::Hsla, theme: ThemeTokens) -> AnyElement {
    let inactive = theme.border_strong;
    div()
        .flex()
        .items_end()
        .gap(px(2.0))
        .h(px(11.0))
        .child(
            div()
                .w(px(2.5))
                .h(px(4.0))
                .rounded(px(1.0))
                .bg(if level >= 1 { active_color } else { inactive }),
        )
        .child(
            div()
                .w(px(2.5))
                .h(px(7.0))
                .rounded(px(1.0))
                .bg(if level >= 2 { active_color } else { inactive }),
        )
        .child(
            div()
                .w(px(2.5))
                .h(px(10.0))
                .rounded(px(1.0))
                .bg(if level >= 3 { active_color } else { inactive }),
        )
        .into_any_element()
}

/// 按真实延迟、丢包与直连/中继状态计算 1..=3 格信号强度。
fn compute_signal_bars(telemetry: &nndesk_domain::TelemetrySnapshot) -> u8 {
    if telemetry.path_kind == TransportPathKind::Connecting {
        return 0;
    }
    if telemetry.packet_loss_pct >= 3.0 || telemetry.rtt_ms >= 120 {
        1
    } else if telemetry.path_kind == TransportPathKind::Relay
        || telemetry.packet_loss_pct >= 0.5
        || telemetry.rtt_ms >= 45
    {
        2
    } else {
        3
    }
}

/// 构造信号格悬停提示文本，如实反映传输路径、RTT 与丢包率。
fn network_tooltip(telemetry: &nndesk_domain::TelemetrySnapshot) -> String {
    let path = match telemetry.path_kind {
        TransportPathKind::DirectLan => "Iroh P2P Direct (LAN)",
        TransportPathKind::DirectWan => "Iroh P2P Direct (WAN)",
        TransportPathKind::Relay => "Iroh Relay (端到端加密中继)",
        TransportPathKind::Connecting => "正在建立传输路径",
    };
    format!(
        "传输路径：{path} · RTT {} ms · 丢包 {:.1}%",
        telemetry.rtt_ms, telemetry.packet_loss_pct
    )
}

/// 拓扑未下发前提供基础主屏占位标签；拓扑到达后按真实显示器清单渲染。
fn effective_display_tabs(displays: &[DisplayDescriptor]) -> Vec<DisplayDescriptor> {
    if !displays.is_empty() {
        return displays.to_vec();
    }
    vec![DisplayDescriptor {
        id: 0,
        name: "显示器 1".to_owned(),
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 100,
    }]
}

/// 格式化顶栏显示器标签：虚拟屏显示`超级屏`，Win32 内核路径 `\\.\DISPLAY<N>` 转为友好标签 `显示器 <N>`。
///
/// 原始系统设备名与分辨率刷新率继续保留在悬停 Tooltip 中供排障查看。
pub fn display_tab_label(display: &DisplayDescriptor) -> String {
    if display.is_virtual {
        return "超级屏".to_owned();
    }
    let trimmed = display.name.trim();
    if trimmed.is_empty() {
        return format!("显示器 {}", display.id.saturating_add(1));
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix(r"\\.\display")
        .or_else(|| lower.strip_prefix(r"\\?\display"))
    {
        let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
        if !digits.is_empty() {
            return format!("显示器 {digits}");
        }
        return format!("显示器 {}", display.id.saturating_add(1));
    }
    trimmed.to_owned()
}
