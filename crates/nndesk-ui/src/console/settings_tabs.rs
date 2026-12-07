//! 设置页`键盘`与`网络`两个分页实现，以及复用的设置行与分段按钮构造器。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
        switch::Switch,
    },
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::transport::RelayPolicy;

use crate::{
    bridge::{MacKeyMapping, MacModifierTarget},
    console::{MainConsoleView, NoticeKind, actions::relay_policy_matches_url},
    session::input_bridge::{current_local_os, settings_shortcut_labels_for_os},
    theme::{
        ThemeTokens,
        ui_surface::{mono_meta_badge, panel_card, section_header, status_dot},
    },
};

/// 渲染「键盘」分页：平台自适应本地保留功能快捷键速查、`还原默认按键` 与跨平台 macOS 按键映射。
pub(crate) fn render_keyboard_tab(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let mapping = view.ui_prefs.mac_key_mapping;
    let local_os = current_local_os();
    let shortcuts = settings_shortcut_labels_for_os(local_os);
    let swap_active = mapping == MacKeyMapping::ctrl_command_swap();

    let mut shortcut_card = panel_card(theme).child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(section_header(
                theme,
                "功能快捷键",
                Some(SharedString::from("本地最高优先级保留，绝不误传远端")),
            ))
            .child(
                Button::new("settings-reset-keybinds")
                    .ghost()
                    .xsmall()
                    .icon(IconName::RotateCw)
                    .label("还原默认按键")
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.commit_ui_prefs_change(
                            |p| p.mac_key_mapping = MacKeyMapping::default(),
                            cx,
                        );
                        view.show_notice(NoticeKind::Info, "已还原默认快捷键与 macOS 键位映射", cx);
                    })),
            ),
    );

    for (idx, (label, shortcut)) in shortcuts.iter().enumerate() {
        let is_last = idx + 1 == shortcuts.len();
        shortcut_card = shortcut_card.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .py(px(7.0))
                .when(!is_last, |row| row.border_b_1().border_color(theme.border))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.foreground)
                        .child(*label),
                )
                .child(mono_meta_badge(theme, SharedString::from(*shortcut))),
        );
    }

    let mac_card = panel_card(theme)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(section_header(
                    theme,
                    "跨平台 macOS 按键映射",
                    Some(SharedString::from(
                        "Windows / Linux 与 macOS 互控时自动双向转换修饰键",
                    )),
                ))
                .child(choice_button(
                    "settings-mac-swap-preset",
                    "智能互换 Ctrl ↔ ⌘",
                    swap_active,
                    theme,
                    cx.listener(move |view, _, _, cx| {
                        let next = if swap_active {
                            MacKeyMapping::default()
                        } else {
                            MacKeyMapping::ctrl_command_swap()
                        };
                        view.commit_ui_prefs_change(|p| p.mac_key_mapping = next, cx);
                        view.show_notice(
                            NoticeKind::Info,
                            if swap_active {
                                "已恢复直觉映射（Win → ⌘、Ctrl → ⌃）"
                            } else {
                                "已启用智能互换（Ctrl ↔ ⌘，保持复制粘贴肌肉记忆）"
                            },
                            cx,
                        );
                    }),
                )),
        )
        .child(mac_modifier_row(
            "Win / Super 键映射为",
            "settings-mac-win",
            mapping.win_key,
            true,
            theme,
            |view, target, cx| {
                view.commit_ui_prefs_change(|p| p.mac_key_mapping.win_key = target, cx);
            },
            cx,
        ))
        .child(mac_modifier_row(
            "Alt 键映射为",
            "settings-mac-alt",
            mapping.alt_key,
            true,
            theme,
            |view, target, cx| {
                view.commit_ui_prefs_change(|p| p.mac_key_mapping.alt_key = target, cx);
            },
            cx,
        ))
        .child(mac_modifier_row(
            "Ctrl 键映射为",
            "settings-mac-ctrl",
            mapping.ctrl_key,
            false,
            theme,
            |view, target, cx| {
                view.commit_ui_prefs_change(|p| p.mac_key_mapping.ctrl_key = target, cx);
            },
            cx,
        ));

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(shortcut_card)
        .child(mac_card)
        .into_any_element()
}

/// 渲染「网络」分页：自建服务器地址与连通性测试、Iroh 中继策略、自定义 Relay 地址与 mDNS 开关。
pub(crate) fn render_network_tab(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let settings = &view.settings_draft;
    let relay_policy = &settings.relay_policy;
    let is_custom_relay =
        view.editing_custom_relay || matches!(relay_policy, RelayPolicy::Custom(_));
    let mdns_enabled = settings.enable_lan_discovery;
    let probe_busy = view.server_probe_busy;
    let relay_busy = view.relay_switch_busy;
    let probe_note = view.server_probe_note.clone();
    let candidate_relay = view
        .probed_relay_url
        .as_deref()
        .or(view.account_snapshot.advertised_relay_url.as_deref())
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned);
    let candidate_quic_port = view
        .probed_relay_quic_port
        .or(view.account_snapshot.relay_quic_port);
    let candidate_relay_active = candidate_relay
        .as_deref()
        .is_some_and(|url| relay_policy_matches_url(relay_policy, url));

    let server_card = panel_card(theme)
        .child(section_header(
            theme,
            "自建服务器（nnDesk Server）",
            Some(SharedString::from(
                "可选配置；不填仍支持局域网与 P2P 票据直连",
            )),
        ))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&view.server_url_input)),
                )
                .child(
                    Button::new("settings-save-server-url")
                        .small()
                        .label("保存地址")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let url = view.server_url_input.read(cx).value().trim().to_owned();
                            view.commit_ui_prefs_change(|p| p.server_url = url.clone(), cx);
                            view.account_snapshot.server_url = url;
                            view.show_notice(NoticeKind::Success, "已保存自建服务器地址", cx);
                        })),
                )
                .child(
                    Button::new("settings-test-server")
                        .primary()
                        .small()
                        .disabled(probe_busy)
                        .label(if probe_busy {
                            "探测中…"
                        } else {
                            "测试连通性"
                        })
                        .on_click(cx.listener(|view, _, _, cx| {
                            if view.server_probe_busy {
                                return;
                            }
                            let url = view.server_url_input.read(cx).value().trim().to_owned();
                            let url_for_probe = url.clone();
                            let bridge = Arc::clone(&view.bridge);
                            view.server_probe_busy = true;
                            view.server_probe_note = None;
                            cx.notify();
                            cx.spawn(async move |this, cx| {
                                let res =
                                    cx.background_executor()
                                        .spawn(async move {
                                            bridge.test_server_connection(&url_for_probe)
                                        })
                                        .await;
                                let _ = this.update(cx, |view, cx| {
                                    view.server_probe_busy = false;
                                    match res {
                                        Ok(probe) => {
                                            view.probed_relay_url = probe.relay_url.clone();
                                            view.probed_relay_quic_port = probe.relay_quic_port;
                                            let port_suffix = match probe.relay_quic_port {
                                                Some(port) => format!(" · UDP {port}"),
                                                None => String::new(),
                                            };
                                            view.server_probe_note = Some((
                                                true,
                                                format!(
                                                    "连通正常 · 延迟 {} ms · {}{port_suffix}",
                                                    probe.latency_ms, probe.relay_status
                                                ),
                                            ));
                                            view.commit_ui_prefs_change(
                                                |p| p.server_url = url.clone(),
                                                cx,
                                            );
                                            view.account_snapshot.server_url = url;
                                            cx.notify();
                                        }
                                        Err(err) => {
                                            view.probed_relay_url = None;
                                            view.probed_relay_quic_port = None;
                                            view.server_probe_note = Some((false, err));
                                            cx.notify();
                                        }
                                    }
                                });
                            })
                            .detach();
                        })),
                ),
        )
        .when_some(probe_note, |card, (ok, text)| {
            card.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(if ok { theme.success } else { theme.danger })
                    .child(text),
            )
        })
        .when_some(candidate_relay, |card, relay_url| {
            if candidate_relay_active {
                let active_label = match candidate_quic_port {
                    Some(port) => {
                        format!("已启用该自建中继：{relay_url}（UDP {port} P2P 打洞就绪）")
                    }
                    None => format!("已启用该自建中继：{relay_url}"),
                };
                card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(theme.text_xs)
                        .text_color(theme.success)
                        .child(status_dot(theme, true))
                        .child(active_label),
                )
            } else {
                let relay_for_click = relay_url.clone();
                let desc = match candidate_quic_port {
                    Some(port) => format!("检测到可用自建中继：{relay_url}（UDP {port}）"),
                    None => format!("检测到可用自建中继：{relay_url}"),
                };
                card.child(
                    div()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(theme.radius_ctrl)
                        .border_1()
                        .border_color(theme.accent)
                        .bg(theme.accent_soft)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(ThemeTokens::mono_font_family())
                                .text_size(theme.text_xs)
                                .text_color(theme.foreground)
                                .child(desc),
                        )
                        .child(
                            Button::new("settings-switch-probed-relay")
                                .primary()
                                .xsmall()
                                .disabled(relay_busy)
                                .label(if relay_busy {
                                    "切换中…"
                                } else {
                                    "切换至该自建中继"
                                })
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.apply_custom_relay_async(
                                        relay_for_click.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                )
            }
        });

    let relay_card = panel_card(theme)
        .child(section_header(theme, "P2P 传输与中继策略", None))
        .child(setting_row(
            "Iroh 中继策略",
            "优先 UDP 打洞直连，仅穿透失败时自动走端到端加密中继",
            true,
            theme,
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(choice_button(
                    "settings-relay-n0",
                    "默认公共中继 N0",
                    !is_custom_relay && matches!(relay_policy, RelayPolicy::DefaultN0),
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.editing_custom_relay = false;
                        view.commit_settings_change(
                            |draft| draft.relay_policy = RelayPolicy::DefaultN0,
                            window,
                            cx,
                        );
                    }),
                ))
                .child(choice_button(
                    "settings-relay-custom",
                    "自建私有中继",
                    is_custom_relay,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.editing_custom_relay = true;
                        let urls = parse_relay_urls(&view.custom_relay_input.read(cx).value());
                        if urls.is_empty() {
                            view.settings_save_error = None;
                            view.settings_status_note =
                                Some("请输入自建 iroh-relay 地址并点击“应用地址”保存".to_owned());
                            cx.notify();
                        } else {
                            view.commit_settings_change(
                                |draft| draft.relay_policy = RelayPolicy::Custom(urls),
                                window,
                                cx,
                            );
                        }
                    }),
                ))
                .child(choice_button(
                    "settings-relay-off",
                    "仅局域网直连",
                    !is_custom_relay && matches!(relay_policy, RelayPolicy::Disabled),
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.editing_custom_relay = false;
                        view.commit_settings_change(
                            |draft| draft.relay_policy = RelayPolicy::Disabled,
                            window,
                            cx,
                        );
                    }),
                ))
                .into_any_element(),
        ))
        .when(is_custom_relay, |card| {
            card.child(
                div()
                    .pb(px(12.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&view.custom_relay_input)),
                    )
                    .child(
                        Button::new("settings-apply-custom-relay")
                            .small()
                            .label("应用地址")
                            .on_click(cx.listener(|view, _, window, cx| {
                                let urls =
                                    parse_relay_urls(&view.custom_relay_input.read(cx).value());
                                view.commit_settings_change(
                                    |draft| draft.relay_policy = RelayPolicy::Custom(urls),
                                    window,
                                    cx,
                                );
                            })),
                    ),
            )
        })
        .child(setting_row(
            "局域网 mDNS 自动发现",
            "同子网自动探测其他 nnDesk 设备，实现零延迟局域网直连",
            false,
            theme,
            Switch::new("settings-mdns-switch")
                .checked(mdns_enabled)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let enabled = *checked;
                    view.commit_settings_change(
                        |draft| draft.enable_lan_discovery = enabled,
                        window,
                        cx,
                    );
                }))
                .into_any_element(),
        ));

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(server_card)
        .child(relay_card)
        .into_any_element()
}

/// 渲染单行 macOS 修饰键映射选择器（Command / Option / Control）。
fn mac_modifier_row(
    label: &'static str,
    id_prefix: &'static str,
    current: MacModifierTarget,
    border_bottom: bool,
    theme: ThemeTokens,
    on_select: impl Fn(&mut MainConsoleView, MacModifierTarget, &mut Context<MainConsoleView>)
    + Copy
    + 'static,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let options = [
        (MacModifierTarget::Command, "cmd", "Command (⌘)"),
        (MacModifierTarget::Option, "opt", "Option (⌥)"),
        (MacModifierTarget::Control, "ctrl", "Control (⌃)"),
    ];
    let mut group = div().flex().items_center().gap(px(6.0));
    for (target, suffix, text) in options {
        let id = SharedString::from(format!("{id_prefix}-{suffix}"));
        group = group.child(choice_button(
            id,
            text,
            current == target,
            theme,
            cx.listener(move |view, _, _, cx| on_select(view, target, cx)),
        ));
    }

    setting_row(
        label,
        "远控 macOS 会话内自动映射生效",
        border_bottom,
        theme,
        group.into_any_element(),
    )
}

/// 渲染标准设置项双列行（左侧主副标题 + 右侧控件）。
pub(crate) fn setting_row(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    border_bottom: bool,
    theme: ThemeTokens,
    control: AnyElement,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(16.0))
        .pb(if border_bottom { px(12.0) } else { px(0.0) })
        .when(border_bottom, |row| {
            row.border_b_1().border_color(theme.border)
        })
        .child(
            div()
                .flex()
                .flex_1()
                .flex_col()
                .gap(px(2.0))
                .min_w_0()
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(title.into()),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(description.into()),
                ),
        )
        .child(div().flex_shrink_0().child(control))
        .into_any_element()
}

/// 渲染设置页分段选择胶囊按钮，选中态采用清晰 `accent` 描边与 `accent_soft` 填充。
pub(crate) fn choice_button(
    id: impl Into<SharedString>,
    label: &'static str,
    active: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id.into())
        .h(px(28.0))
        .px(px(10.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(if active { theme.accent } else { theme.border })
        .bg(if active {
            theme.accent_soft
        } else {
            theme.background
        })
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(theme.text_xs)
        .font_weight(if active {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .text_color(if active {
            theme.accent
        } else {
            theme.foreground
        })
        .hover(
            move |style| {
                if active { style } else { style.bg(theme.hover) }
            },
        )
        .on_click(on_click)
        .child(label)
        .into_any_element()
}

/// 将逗号或换行分隔的自定义私有中继 URL 文本清洗为非空地址列表。
fn parse_relay_urls(raw: &str) -> Vec<String> {
    raw.split([',', '\n', ';'])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}
