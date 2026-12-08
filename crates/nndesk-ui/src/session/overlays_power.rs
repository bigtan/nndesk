//! 远程桌面会话危险电源操作（重启/关机/锁屏/注销/安全组合键）二次确认模态覆盖层。
//!
//! 拆离自 `session/overlays.rs` 以保持单文件 `< 500` 行高内聚：
//! 严禁点击背景遮罩误关闭弹窗，提供右上角 `X` 关闭按钮、`Escape` 键及明确「取消 / 确认」按钮。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px,
};
use nndesk_application::RemotePowerAction;

use crate::{session::RemoteSessionView, theme::ThemeTokens};

/// 渲染会话窗口内危险电源操作（重启/关机）二次确认弹层，确认后才向远端下发真实指令。
///
/// 设计原因与约束：电源动作具有破坏性或中断会话后果，点击背景遮罩不自动关闭，确认或取消后均归还画布焦点与系统输入钩子。
pub fn render_power_confirm_overlay(
    view: &RemoteSessionView,
    action: RemotePowerAction,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let device_name = view.device_name.clone();
    let (title, body, confirm_label, sent_msg) = match action {
        RemotePowerAction::Restart => (
            "确认重启远端设备",
            format!(
                "即将向「{device_name}」下发系统重启指令，远端未保存的工作可能会丢失并暂时断开本次远控。"
            ),
            "确认重启",
            "已向远端发送重启指令，等待被控端确认…",
        ),
        RemotePowerAction::Shutdown => (
            "确认关闭远端设备",
            format!(
                "即将向「{device_name}」下发关机指令，关机后需物理开机或通过局域网唤醒 (WoL) 重新连接。"
            ),
            "确认关机",
            "已向远端发送关机指令，等待被控端确认…",
        ),
        RemotePowerAction::LockScreen => (
            "确认锁定远端屏幕",
            format!("即将锁定「{device_name}」的操作系统桌面。"),
            "确认锁屏",
            "已向远端发送锁屏指令，等待被控端确认…",
        ),
        RemotePowerAction::SignOut => (
            "确认注销远端会话",
            format!("即将注销「{device_name}」当前操作系统登录会话，未保存的应用数据可能丢失。"),
            "确认注销",
            "已向远端发送注销指令，等待被控端确认…",
        ),
        RemotePowerAction::SendCtrlAltDel => (
            "确认发送 Ctrl+Alt+Del",
            format!("即将向「{device_name}」发送安全组合键 Ctrl+Alt+Del。"),
            "确认发送",
            "已发送 Ctrl+Alt+Del 安全组合键，等待被控端确认…",
        ),
    };

    div()
        .id("session-power-confirm-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("session-power-confirm-card")
                .occlude()
                .w(px(388.0))
                .p(px(18.0))
                .rounded(theme.radius_panel)
                .border_1()
                .border_color(theme.popup_border)
                .bg(theme.popup_surface)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .min_w_0()
                                .child(
                                    Icon::new(IconName::TriangleAlert)
                                        .small()
                                        .text_color(theme.danger),
                                )
                                .child(
                                    div()
                                        .text_size(theme.text_heading)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.foreground)
                                        .child(title),
                                ),
                        )
                        .child(
                            div()
                                .id("session-power-close-btn")
                                .w(px(26.0))
                                .h(px(26.0))
                                .rounded(theme.radius_ctrl)
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .text_color(theme.muted)
                                .hover(move |s| s.bg(theme.hover).text_color(theme.foreground))
                                .tooltip(|window, cx| Tooltip::new("关闭").build(window, cx))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.pending_power_confirm = None;
                                    view.sync_local_cursor_visibility();
                                    window.focus(&view.focus_handle, cx);
                                    view.sync_os_input_hooks(window);
                                    cx.notify();
                                    cx.stop_propagation();
                                }))
                                .child(Icon::new(IconName::X).size(px(14.0))),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(body),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("session-power-cancel")
                                .small()
                                .label("取消")
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.pending_power_confirm = None;
                                    view.sync_local_cursor_visibility();
                                    window.focus(&view.focus_handle, cx);
                                    view.sync_os_input_hooks(window);
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("session-power-confirm")
                                .danger()
                                .small()
                                .label(confirm_label)
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.execute_confirmed_power_action(
                                        action, sent_msg, window, cx,
                                    );
                                })),
                        ),
                ),
        )
        .into_any_element()
}
