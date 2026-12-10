//! 远程桌面会话生命周期覆盖层：多阶段连接卡片、断线重连顶缘条、失败态与可交互 UIPI 高权限提示横幅。
//!
//! 全部覆盖层均挂载 `.occlude()` 阻断底层画布鼠标穿透，且不在包裹子级 `Button` 的外层遮罩上注册冗余 `on_click`/`on_mouse_down` 抢占点击识别；
//! 危险电源二次确认弹层拆离至 `overlays_power.rs` 以保持单文件 `< 500` 行。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::{AccessMode, DeviceOs, SessionPhase};

#[path = "overlays_offered_files.rs"]
mod offered_files;
#[path = "overlays_power.rs"]
mod power;

pub use offered_files::render_offered_files_bar;
pub use power::render_power_confirm_overlay;

use crate::{session::RemoteSessionView, theme::ThemeTokens};

/// UIPI / 安全桌面高权限提示横幅的简明左侧说明文案。
pub const UIPI_WARNING_BANNER_COPY: &str =
    "远端当前为高权限窗口（如任务管理器），需启用被控端系统服务方可操控";

/// UIPI 高权限提示横幅的一键提权动作按钮文案。
pub const UIPI_ELEVATION_ACTION_LABEL: &str = "启用高权限控制";

/// 已建链等待首帧过渡卡片的说明文案，向用户明确解释锁屏/息屏/受保护桌面解锁后将自动出画。
pub const WAITING_FIRST_FRAME_COPY: &str =
    "已建立加密连接，正在等待远端画面… 若远端处于锁屏、息屏或受保护桌面，解锁后将自动出画";

/// 判定等待首帧过渡卡片是否应展示「启用高权限控制」快捷按钮：
/// 仅当远端为 Windows、处于完全控制权限且尚未发起在途提权请求时展示。
pub const fn should_show_waiting_frame_elevation_button(
    remote_os: Option<DeviceOs>,
    access_mode: AccessMode,
    elevation_pending: bool,
) -> bool {
    matches!(remote_os, Some(DeviceOs::Windows))
        && matches!(access_mode, AccessMode::FullControl)
        && !elevation_pending
}

/// 根据当前会话阶段与首帧到达态渲染连接中、等待首帧、断线重连或失败恢复覆盖层。
///
/// 彻底杜绝 `Streaming` 无首帧或 `Closed` 携带异常原因时留下无解释纯黑画布。
pub fn render_phase_overlay(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Option<AnyElement> {
    match view.snapshot.phase {
        SessionPhase::ResolvingPeer
        | SessionPhase::ConnectingTransport
        | SessionPhase::Authenticating
        | SessionPhase::NegotiatingStream => Some(render_connecting_card(view, theme, cx)),
        SessionPhase::Streaming if view.frame_store.current_image().is_none() => {
            Some(render_waiting_first_frame_card(view, theme, cx))
        }
        SessionPhase::Failed => Some(render_failed_card(view, "连接失败", theme, cx)),
        SessionPhase::Closed if view.snapshot.last_error.is_some() => {
            Some(render_failed_card(view, "会话已中断", theme, cx))
        }
        _ => None,
    }
}

/// 渲染已建立加密连接但尚未收到首帧解码画面时的可操作过渡卡片，首帧到达立即自动消失。
///
/// 设计原因：当远端处于锁屏、息屏或 Windows 安全桌面导致采集器以延迟恢复态保活会话时，
/// 避免仅展示无出口提示造成死胡同感；明确解释解锁后自动出画，并提供 Windows 提权与断开连接快捷操作。
fn render_waiting_first_frame_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let show_elevation_btn = should_show_waiting_frame_elevation_button(
        view.snapshot.remote_os,
        view.snapshot.access_mode,
        view.uipi_elevation.is_pending(),
    );

    div()
        .id("session-waiting-first-frame-overlay")
        .occlude()
        .absolute()
        .inset_0()
        .p(px(16.0))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("session-waiting-card-scroll")
                .w(px(440.0))
                .max_w_full()
                .max_h_full()
                .overflow_y_scroll()
                .px(px(20.0))
                .py(px(16.0))
                .rounded(theme.radius_panel)
                .border_1()
                .border_color(theme.popup_border)
                .bg(theme.popup_surface)
                .shadow_md()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(WAITING_FIRST_FRAME_COPY),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(format!("目标主机：{}", view.device_name)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .when(show_elevation_btn, |row| {
                            row.child(
                                Button::new("session-waiting-request-elevation")
                                    .xsmall()
                                    .primary()
                                    .label(UIPI_ELEVATION_ACTION_LABEL)
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.request_remote_input_elevation(window, cx);
                                    })),
                            )
                        })
                        .child(
                            Button::new("session-waiting-disconnect")
                                .xsmall()
                                .ghost()
                                .label("断开连接")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.disconnect_session("用户在等待首帧期间主动断开", cx);
                                })),
                        ),
                ),
        )
        .into_any_element()
}

/// 渲染被控端命中高完整性窗口（如任务管理器 / 管理员程序）或 UAC 安全桌面时的可操作顶缘胶囊横幅。
///
/// 设计原因与视觉取舍：
/// - 全部颜色严格消费 `ThemeTokens` 语义色（`popup_surface` + `popup_border` 克制描边 + `warning` 盾牌图标），
///   拒绝整圈高饱和黄色告警框抢夺远端桌面画面的视觉重心；
/// - 右侧提供原生 `Button`「启用高权限控制」（触发 `bridge.request_input_elevation()` 并在在途期间防连点）
///   与 `×` 关闭按钮（仅在当前高权限拦截周期内收起，离开高权限窗口再进入时重新触发）。
pub fn render_uac_warning_bar(
    view: &RemoteSessionView,
    max_bar_width: gpui_kit::Pixels,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let elevation_pending = view.uipi_elevation.is_pending();

    div()
        .id("session-uac-warning-bar")
        .occlude()
        .max_w(max_bar_width)
        .pl(px(12.0))
        .pr(px(6.0))
        .py(px(5.0))
        .rounded_full()
        .border_1()
        .border_color(theme.popup_border)
        .bg(theme.popup_surface)
        .text_size(theme.text_xs)
        .text_color(theme.foreground)
        .shadow_md()
        .flex()
        .items_center()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(
                    div().flex_shrink_0().flex().items_center().child(
                        Icon::new(IconName::Shield)
                            .size(px(14.0))
                            .text_color(theme.warning),
                    ),
                )
                .child(div().min_w_0().truncate().child(UIPI_WARNING_BANNER_COPY)),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(
                    Button::new("session-uac-request-elevation")
                        .xsmall()
                        .disabled(elevation_pending)
                        .label(if elevation_pending {
                            "正在请求…"
                        } else {
                            UIPI_ELEVATION_ACTION_LABEL
                        })
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.request_remote_input_elevation(window, cx);
                        })),
                )
                .child(
                    Button::new("session-uac-dismiss")
                        .ghost()
                        .xsmall()
                        .icon(IconName::X)
                        .tooltip("收起提示")
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.dismiss_uac_warning_bar(window, cx);
                        })),
                ),
        )
        .into_any_element()
}

/// 渲染多阶段建链居中轻卡片（寻址 → P2P 打洞 → 鉴权 → 协商画面），附带真实取消入口。
fn render_connecting_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let stage_text = match view.snapshot.phase {
        SessionPhase::ResolvingPeer => "正在解析对端节点地址…",
        SessionPhase::ConnectingTransport => "正在执行 P2P 打洞直连（失败自动回退加密中继）…",
        SessionPhase::Authenticating => "正在校验身份凭据与访问权限…",
        SessionPhase::NegotiatingStream => "正在协商显示器拓扑与硬件编解码参数…",
        _ => "",
    };

    div()
        .id("session-connecting-overlay")
        .occlude()
        .absolute()
        .inset_0()
        .p(px(16.0))
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("session-connecting-card-scroll")
                .w(px(360.0))
                .max_w_full()
                .max_h_full()
                .overflow_y_scroll()
                .p(px(20.0))
                .rounded(theme.radius_panel)
                .border_1()
                .border_color(theme.popup_border)
                .bg(theme.popup_surface)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .text_size(theme.text_heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("正在连接 {}", view.device_name)),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(stage_text),
                )
                .child(
                    div().flex().justify_end().pt(px(4.0)).child(
                        Button::new("session-connect-cancel")
                            .small()
                            .label("取消")
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.disconnect_session("用户取消连接", cx);
                            })),
                    ),
                ),
        )
        .into_any_element()
}

/// 渲染断线重连中顶缘非破坏胶囊（由父级顶缘垂直容器统一定位，不与 UAC 提示或全屏悬浮栏重叠）。
pub fn render_reconnecting_bar(
    attempt: u32,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    div()
        .id("session-reconnecting-bar")
        .occlude()
        .px(px(14.0))
        .py(px(8.0))
        .rounded_full()
        .border_1()
        .border_color(theme.warning)
        .bg(theme.popup_surface)
        .shadow_md()
        .flex()
        .items_center()
        .gap(px(10.0))
        .text_size(theme.text_xs)
        .child(format!(
            "连接中断，正在第 {attempt} 次重连（已保留最后一帧）"
        ))
        .child(
            Button::new("session-reconnect-now")
                .xsmall()
                .label("立即重试")
                .on_click(cx.listener(|view, _, _, cx| {
                    view.trigger_reconnect_from_overlay(cx);
                })),
        )
        .child(
            Button::new("session-reconnect-exit")
                .xsmall()
                .ghost()
                .label("退出")
                .on_click(cx.listener(|view, _, _, cx| {
                    view.disconnect_session("用户在重连期间退出", cx);
                })),
        )
        .into_any_element()
}

/// 根据失败/中断原因区分锁屏安全桌面（`0x80070005` / `E_ACCESSDENIED`）、UIPI 高权限窗口与鉴权错误，
/// 返回明确的可操作中文排障引导文案。
pub fn classify_failed_card_guidance(reason: &str) -> Option<&'static str> {
    let lower = reason.to_ascii_lowercase();
    let is_lock_screen_or_secure_desktop = lower.contains("0x80070005")
        || lower.contains("e_accessdenied")
        || lower.contains("accessdenied")
        || lower.contains("access_denied")
        || lower.contains("access is denied")
        || reason.contains("锁屏")
        || reason.contains("安全桌面")
        || reason.contains("拒绝访问");
    if is_lock_screen_or_secure_desktop {
        return Some(
            "排查建议：远端可能处于锁屏或安全桌面（0x80070005），普通进程无权采集或注入输入。请在被控端「设置 → 常规」启用「后台系统服务」以支持锁屏直控，或先在远端解锁后重试。",
        );
    }
    if lower.contains("uipi")
        || lower.contains("sendinput")
        || reason.contains("高权限窗口")
        || reason.contains("管理员")
    {
        return Some(
            "排查建议：远端前台为管理员高权限进程（UIPI 隔离），请在被控端启用「后台系统服务」或将焦点切回普通窗口后重试。",
        );
    }
    if reason.contains("鉴权")
        || reason.contains("PIN")
        || reason.contains("密码")
        || reason.contains("验证码")
    {
        return Some("提示：如需更换临时验证码或无人值守密码，请点击退出后在主控台重新发起连接。");
    }
    None
}

/// 渲染认证失败、远端拒绝接入或异常关闭后的明确中文错误与重试/退出卡片（限高防小窗按钮裁切）。
fn render_failed_card(
    view: &RemoteSessionView,
    title: &'static str,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let reason = view
        .snapshot
        .last_error
        .clone()
        .unwrap_or_else(|| "远端拒绝接入或认证失败，请检查 PIN/密码后重试".to_owned());
    let guidance = classify_failed_card_guidance(&reason);
    let retrying = view.reconnect_in_flight;

    div()
        .id("session-failed-overlay")
        .occlude()
        .absolute()
        .inset_0()
        .p(px(16.0))
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .w(px(380.0))
                .max_w_full()
                .max_h(px(300.0))
                .p(px(20.0))
                .rounded(theme.radius_panel)
                .border_1()
                .border_color(theme.danger)
                .bg(theme.popup_surface)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .text_size(theme.text_heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.danger)
                        .child(Icon::new(IconName::CircleAlert).small())
                        .child(title),
                )
                .child(
                    div()
                        .id("session-failed-reason-scroll")
                        .max_h(px(120.0))
                        .overflow_y_scroll()
                        .text_size(theme.text_sm)
                        .text_color(theme.foreground)
                        .child(reason),
                )
                .when_some(guidance, |card, hint| {
                    card.child(
                        div()
                            .flex_shrink_0()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(hint),
                    )
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("session-failed-close")
                                .small()
                                .label("退出")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.disconnect_session("关闭失败会话", cx);
                                })),
                        )
                        .child(
                            Button::new("session-failed-retry")
                                .primary()
                                .small()
                                .disabled(retrying)
                                .label(if retrying {
                                    "正在重试…"
                                } else {
                                    "重试连接"
                                })
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.trigger_reconnect_from_overlay(cx);
                                })),
                        ),
                ),
        )
        .into_any_element()
}
