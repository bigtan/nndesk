//! 远程协助视图：双栏分享本机票据/临时 PIN 与连接对端设备 + 底部 mDNS 局域网自动发现列表。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::{AccessMode, DeviceOs};

use crate::{
    bridge::SessionLaunchRequest,
    console::{MainConsoleView, NoticeKind},
    theme::{
        ThemeTokens,
        ui_surface::{empty_state, panel_card, section_header},
    },
};

/// 渲染双栏远程协助主内容区与局域网 mDNS 自动发现列表。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let ticket_full = view.share_ticket.clone();
    let ticket_display = compact_ticket(&ticket_full);
    let pin_formatted = format_pin(&view.temporary_pin);

    div()
        .id("console-pane-quick-assist")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .px(theme.metrics.main_padding_x)
        .py(theme.metrics.main_padding_y)
        .bg(theme.background)
        .flex()
        .flex_col()
        .gap(theme.metrics.section_gap)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(theme.text_title)
                        .font_weight(FontWeight::BOLD)
                        .child("远程协助"),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child("基于 Iroh P2P 端到端加密直连，无需账号与公网固定 IP，NAT 穿透失败时自动走加密中继。"),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(16.0))
                .child(render_local_share_card(
                    ticket_full,
                    ticket_display,
                    pin_formatted,
                    theme,
                    cx,
                ))
                .child(render_connect_remote_card(view, theme, cx)),
        )
        .child(render_lan_discovery_card(view, theme, cx))
        .into_any_element()
}

/// 渲染左栏“允许他人控制此设备”卡片：本机 `nnd1:...` 协助票据复制 + 6 位临时 PIN 刷新。
fn render_local_share_card(
    ticket_full: String,
    ticket_display: String,
    pin_formatted: String,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    panel_card(theme)
        .flex_1()
        .min_w_0()
        .child(section_header(theme, "允许他人控制此设备", None))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child("本机协助票据（Iroh Ticket）"),
                )
                .child(
                    div()
                        .px(px(12.0))
                        .py(px(10.0))
                        .rounded(theme.radius_ctrl)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.background)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(ThemeTokens::mono_font_family())
                                .text_size(px(16.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(theme.foreground)
                                .child(ticket_display),
                        )
                        .child(
                            Button::new("assist-copy-ticket")
                                .small()
                                .icon(IconName::Copy)
                                .label("复制")
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.copy_text(&ticket_full, "已复制完整 Iroh 协助票据", cx);
                                })),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child("临时访问 PIN（15 分钟自动刷新）"),
                )
                .child(
                    div()
                        .px(px(12.0))
                        .py(px(10.0))
                        .rounded(theme.radius_ctrl)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.background)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .font_family(ThemeTokens::mono_font_family())
                                .text_size(px(18.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(theme.foreground)
                                .child(pin_formatted),
                        )
                        .child(
                            Button::new("assist-refresh-pin")
                                .small()
                                .icon(IconName::RefreshCw)
                                .label("刷新")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    match view.bridge.refresh_temporary_pin() {
                                        Ok(pin) => {
                                            view.temporary_pin = pin;
                                            view.show_notice(
                                                NoticeKind::Success,
                                                "已刷新 6 位临时访问 PIN",
                                                cx,
                                            );
                                        }
                                        Err(err) => {
                                            view.show_notice(NoticeKind::Error, err, cx);
                                        }
                                    }
                                })),
                        ),
                ),
        )
        .into_any_element()
}

/// 渲染右栏“控制远程设备”表单卡片：票据/EndpointId 输入、PIN/密码掩码框与主提交按钮。
fn render_connect_remote_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let error_text = view.assist_error.clone();

    panel_card(theme)
        .flex_1()
        .min_w_0()
        .child(section_header(theme, "控制远程设备", None))
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child("输入对方设备 EndpointId、分享票据或粘贴完整连接码"),
        )
        .child(Input::new(&view.assist_target_input))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&view.assist_credential_input)),
                )
                .child(
                    Button::new("assist-connect-submit")
                        .primary()
                        .label("发起连接")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let target = view.assist_target_input.read(cx).value().to_string();
                            let trimmed_target = target.trim();
                            if trimmed_target.is_empty() {
                                view.assist_error =
                                    Some("请输入对端 EndpointId 或 nnd1:... 协助票据".to_owned());
                                cx.notify();
                                return;
                            }
                            let raw_cred =
                                view.assist_credential_input.read(cx).value().to_string();
                            let credential = if raw_cred.trim().is_empty() {
                                None
                            } else {
                                Some(raw_cred.trim().to_owned())
                            };
                            let req = SessionLaunchRequest {
                                device_id: None,
                                target_input: trimmed_target.to_owned(),
                                credential,
                                access_mode: AccessMode::FullControl,
                                profile: view.settings_draft.default_profile.clone(),
                                preferred_display_id: None,
                            };
                            match view.bridge.open_session(req) {
                                Ok(()) => {
                                    view.assist_error = None;
                                    view.show_notice(
                                        NoticeKind::Success,
                                        "正在建立 P2P 加密连接…",
                                        cx,
                                    );
                                }
                                Err(err) => {
                                    view.assist_error = Some(err);
                                    cx.notify();
                                }
                            }
                        })),
                ),
        )
        .child(
            div()
                .min_h(px(18.0))
                .text_size(theme.text_xs)
                .text_color(theme.danger)
                .when_some(error_text, |row, err| row.child(err)),
        )
        .into_any_element()
}

/// 渲染底部局域网 mDNS 自动发现列表，同网段设备支持一键直连。
fn render_lan_discovery_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let mut card = panel_card(theme).child(section_header(
        theme,
        "局域网自动发现（mDNS）",
        Some(SharedString::from("同网段零延迟直连")),
    ));

    if view.lan_peers.is_empty() {
        card = card.child(empty_state(
            theme,
            IconName::Wifi,
            "当前局域网未发现其他 NNDesk 设备",
            Some(SharedString::from(
                "确认对端已开启局域网发现并位于同一子网，可点击右上角铃铛静默刷新",
            )),
        ));
    } else {
        for (idx, peer) in view.lan_peers.iter().enumerate() {
            let is_last = idx + 1 == view.lan_peers.len();
            let addr_summary = peer
                .addresses
                .first()
                .cloned()
                .unwrap_or_else(|| "LAN".to_owned());
            let os_label = match peer.os {
                DeviceOs::Windows => "Windows",
                DeviceOs::MacOs => "macOS",
                DeviceOs::Linux => "Linux",
                DeviceOs::Unknown => "未知系统",
            };
            let endpoint_str = peer.endpoint_id.as_str().to_owned();
            let peer_name = peer.device_name.clone();
            let stable_id = SharedString::from(format!("lan-peer-{}", peer.endpoint_id));

            card = card.child(
                div()
                    .id(stable_id)
                    .py(px(10.0))
                    .when(!is_last, |row| row.border_b_1().border_color(theme.border))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .truncate()
                                    .child(format!("{} ({addr_summary})", peer.device_name)),
                            )
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(format!(
                                        "{os_label} · {} · 同网段直连",
                                        peer.endpoint_id.short_label()
                                    )),
                            ),
                    )
                    .child(
                        Button::new(SharedString::from(format!(
                            "lan-connect-{}",
                            peer.endpoint_id
                        )))
                        .primary()
                        .small()
                        .label("一键连接")
                        .on_click(cx.listener(move |view, _, _, cx| {
                            let req = SessionLaunchRequest {
                                device_id: None,
                                target_input: endpoint_str.clone(),
                                credential: None,
                                access_mode: AccessMode::FullControl,
                                profile: view.settings_draft.default_profile.clone(),
                                preferred_display_id: None,
                            };
                            match view.bridge.open_session(req) {
                                Ok(()) => view.show_notice(
                                    NoticeKind::Success,
                                    format!("正在通过局域网直连 {peer_name}…"),
                                    cx,
                                ),
                                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                            }
                        })),
                    ),
            );
        }
    }

    card.into_any_element()
}

/// 将 6 位数字临时 PIN 格式化为易读的 `XXX XXX` 分组形式。
fn format_pin(raw: &str) -> String {
    let clean: String = raw.chars().filter(|ch| !ch.is_whitespace()).collect();
    if clean.len() == 6 {
        format!("{} {}", &clean[..3], &clean[3..])
    } else {
        clean
    }
}

/// 压缩过长的分享票据以便展示，复制操作仍复制完整票据字符串。
fn compact_ticket(ticket: &str) -> String {
    if ticket.len() <= 24 {
        ticket.to_owned()
    } else {
        format!("{}…{}", &ticket[..14], &ticket[ticket.len() - 6..])
    }
}
