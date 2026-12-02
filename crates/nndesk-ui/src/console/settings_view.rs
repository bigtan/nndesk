//! 自动保存设置视图：遵循乐观 `revision` 门禁，修改即保存、异常在固定区域告警且保留草稿。
//!
//! 覆盖 Iroh Relay 策略、局域网 mDNS 开关、硬件编解码优先级、外观三态、减动效与快捷键速查。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    component::{Sizable as _, button::Button, input::Input, switch::Switch},
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::{storage::ThemePreference, transport::RelayPolicy};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};

use crate::{
    console::MainConsoleView,
    theme::{
        ThemeTokens,
        ui_surface::{mono_meta_badge, panel_card, section_header},
    },
};

/// 渲染主控制台设置页，所有控件更改立即触发自动保存而不设总保存按钮。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let settings = &view.settings_draft;
    let is_custom_relay =
        view.editing_custom_relay || matches!(settings.relay_policy, RelayPolicy::Custom(_));

    div()
        .id("console-pane-settings")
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
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(theme.text_title)
                        .font_weight(FontWeight::BOLD)
                        .child("设置"),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child("修改自动保存，遵循版本修订门禁；敏感凭据仅存入系统加密 Vault。"),
                )
                .child(render_save_status_banner(view, theme)),
        )
        .child(render_network_section(view, is_custom_relay, theme, cx))
        .child(render_codec_section(view, theme, cx))
        .child(render_appearance_section(view, theme, cx))
        .child(render_shortcuts_section(theme))
        .into_any_element()
}

/// 固定高度的自动保存状态条：失败显示语义危险红并保留草稿，正常显示最新 revision，绝不引起抖动。
fn render_save_status_banner(view: &MainConsoleView, theme: ThemeTokens) -> AnyElement {
    let (color, text) = if let Some(err) = &view.settings_save_error {
        (theme.danger, format!("自动保存失败（已保留草稿）：{err}"))
    } else if let Some(note) = &view.settings_status_note {
        (theme.success, note.clone())
    } else {
        (
            theme.subtle,
            format!(
                "当前已同步修订号 #{} · 任意更改将自动保存",
                view.settings_committed_revision
            ),
        )
    };

    div()
        .h(px(22.0))
        .flex()
        .items_center()
        .text_size(theme.text_xs)
        .text_color(color)
        .child(text)
        .into_any_element()
}

/// 渲染“网络与 Iroh 传输”设置卡片：Relay 策略切换与 mDNS 局域网发现开关。
fn render_network_section(
    view: &MainConsoleView,
    is_custom_relay: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let relay_policy = &view.settings_draft.relay_policy;
    let mdns_enabled = view.settings_draft.enable_lan_discovery;

    panel_card(theme)
        .child(section_header(theme, "网络与 Iroh 传输", None))
        .child(setting_row(
            "中继策略（Relay Policy）",
            "优先 UDP P2P 打洞直连，仅穿透失败时自动走端到端加密中继",
            true,
            theme,
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(choice_button(
                    "settings-relay-n0",
                    "默认 N0",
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
                    "自定义私有",
                    is_custom_relay,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.editing_custom_relay = true;
                        let urls = parse_relay_urls(&view.custom_relay_input.read(cx).value());
                        if urls.is_empty() {
                            view.settings_save_error = None;
                            view.settings_status_note = Some(
                                "请输入自定义私有 iroh-relay 地址并点击“应用地址”保存".to_owned(),
                            );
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
                    "仅局域网",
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
                    .pb(px(10.0))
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
                        Button::new("settings-relay-apply")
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
            "同局域网设备免配置直连，不经外网中继",
            false,
            theme,
            Switch::new("settings-mdns-switch")
                .checked(mdns_enabled)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let next = *checked;
                    view.commit_settings_change(
                        |draft| draft.enable_lan_discovery = next,
                        window,
                        cx,
                    );
                }))
                .into_any_element(),
        ))
        .into_any_element()
}

/// 渲染“编解码与画质”设置卡片：硬件编解码器优先级、4:4:4 真彩与 10-bit HDR 默认项。
fn render_codec_section(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let profile = &view.settings_draft.default_profile;
    let is_444 = profile.chroma == ChromaSubsampling::Yuv444;
    let is_hdr10 = profile.color_depth == ColorDepth::Bit10;

    panel_card(theme)
        .child(section_header(theme, "编解码与零拷贝渲染", None))
        .child(setting_row(
            "硬件编解码器优先级",
            "默认按 GPU 硬编硬解能力协商，不支持时自动平滑降级",
            true,
            theme,
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(choice_button(
                    "settings-codec-hevc",
                    "HEVC",
                    profile.preferred_codec == VideoCodecKind::Hevc,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_settings_change(
                            |draft| draft.default_profile.preferred_codec = VideoCodecKind::Hevc,
                            window,
                            cx,
                        );
                    }),
                ))
                .child(choice_button(
                    "settings-codec-av1",
                    "AV1",
                    profile.preferred_codec == VideoCodecKind::Av1,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_settings_change(
                            |draft| draft.default_profile.preferred_codec = VideoCodecKind::Av1,
                            window,
                            cx,
                        );
                    }),
                ))
                .child(choice_button(
                    "settings-codec-h264",
                    "H.264",
                    profile.preferred_codec == VideoCodecKind::H264,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_settings_change(
                            |draft| draft.default_profile.preferred_codec = VideoCodecKind::H264,
                            window,
                            cx,
                        );
                    }),
                ))
                .into_any_element(),
        ))
        .child(setting_row(
            "默认启用真彩 4:4:4（文字锐利）",
            "专治代码与文档小号红蓝字发虚，对端不支持硬件 4:4:4 时自动回退 4:2:0",
            true,
            theme,
            Switch::new("settings-chroma-444")
                .checked(is_444)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let chroma = if *checked {
                        ChromaSubsampling::Yuv444
                    } else {
                        ChromaSubsampling::Yuv420
                    };
                    view.commit_settings_change(
                        |draft| draft.default_profile.chroma = chroma,
                        window,
                        cx,
                    );
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            "默认请求 10-bit HDR 管线",
            "在支持 P010 硬件加速的 GPU 上保留高色深与广色域",
            false,
            theme,
            Switch::new("settings-hdr10")
                .checked(is_hdr10)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let depth = if *checked {
                        ColorDepth::Bit10
                    } else {
                        ColorDepth::Bit8
                    };
                    view.commit_settings_change(
                        |draft| draft.default_profile.color_depth = depth,
                        window,
                        cx,
                    );
                }))
                .into_any_element(),
        ))
        .into_any_element()
}

/// 渲染“外观与动效”设置卡片：浅色/深色/跟随系统三态切换与减少动态效果开关。
fn render_appearance_section(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let pref = view.settings_draft.theme;
    let reduce_motion = view.settings_draft.reduce_motion;

    panel_card(theme)
        .child(section_header(theme, "外观与动效", None))
        .child(setting_row(
            "界面主题模式",
            "全局语义色板即时生效，严格保持 WCAG 可读对比度",
            true,
            theme,
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(choice_button(
                    "settings-theme-light",
                    "浅色",
                    pref == ThemePreference::Light,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_settings_change(
                            |draft| draft.theme = ThemePreference::Light,
                            window,
                            cx,
                        );
                    }),
                ))
                .child(choice_button(
                    "settings-theme-dark",
                    "深色",
                    pref == ThemePreference::Dark,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_settings_change(
                            |draft| draft.theme = ThemePreference::Dark,
                            window,
                            cx,
                        );
                    }),
                ))
                .child(choice_button(
                    "settings-theme-system",
                    "跟随系统",
                    pref == ThemePreference::System,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_settings_change(
                            |draft| draft.theme = ThemePreference::System,
                            window,
                            cx,
                        );
                    }),
                ))
                .into_any_element(),
        ))
        .child(setting_row(
            "减少动态效果（Reduce Motion）",
            "同时尊重系统减动效偏好；开启后浮条与过渡立即落位",
            false,
            theme,
            Switch::new("settings-reduce-motion")
                .checked(reduce_motion)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let next = *checked;
                    view.commit_settings_change(|draft| draft.reduce_motion = next, window, cx);
                }))
                .into_any_element(),
        ))
        .into_any_element()
}

/// 渲染本地保留快捷键速查卡片，与 `design.md` §5 保持单一真值一致。
fn render_shortcuts_section(theme: ThemeTokens) -> AnyElement {
    let items = [
        ("切换独占全屏", "Ctrl+Alt+F"),
        ("切换下一个远端显示器", "Ctrl+Alt+→"),
        ("打开 / 关闭控制中心菜单", "Ctrl+Alt+M"),
        ("切换桌面光标 / 游戏相对锁鼠", "Ctrl+Alt+G"),
        ("显隐性能监控浮窗 (HUD)", "Ctrl+Alt+H"),
        ("向远端发送安全组合键 Ctrl+Alt+Del", "Ctrl+Alt+End"),
    ];

    let mut card = panel_card(theme).child(section_header(
        theme,
        "本地保留快捷键（最高优先级，绝不透传给远端）",
        None,
    ));
    for (idx, (label, shortcut)) in items.iter().enumerate() {
        let is_last = idx + 1 == items.len();
        card = card.child(
            div()
                .py(px(7.0))
                .when(!is_last, |row| row.border_b_1().border_color(theme.border))
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.foreground)
                        .child(*label),
                )
                .child(mono_meta_badge(theme, SharedString::from(*shortcut))),
        );
    }
    card.into_any_element()
}

/// 渲染标准设置条目行（左侧标题 + 说明，右侧控件）。
fn setting_row(
    title: &'static str,
    description: &'static str,
    border_bottom: bool,
    theme: ThemeTokens,
    control: AnyElement,
) -> AnyElement {
    div()
        .py(px(10.0))
        .when(border_bottom, |row| {
            row.border_b_1().border_color(theme.border)
        })
        .flex()
        .items_center()
        .justify_between()
        .gap(px(16.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(title),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(description),
                ),
        )
        .child(div().flex_shrink_0().child(control))
        .into_any_element()
}

/// 渲染紧凑互斥选择按钮，选中态采用 `selected` 底色与强调描边，避免滥用刺眼主色。
fn choice_button(
    id: &'static str,
    label: &'static str,
    selected: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .h(px(30.0))
        .px(px(10.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(if selected {
            theme.accent
        } else {
            theme.border_strong
        })
        .bg(if selected {
            theme.selected
        } else {
            theme.background
        })
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(theme.text_xs)
        .font_weight(if selected {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .text_color(if selected {
            theme.accent
        } else {
            theme.foreground
        })
        .hover(move |style| {
            if selected {
                style
            } else {
                style.bg(theme.hover)
            }
        })
        .on_click(on_click)
        .child(label)
        .into_any_element()
}

/// 拆分逗号分隔的私有中继 URL 列表，去除空白项。
fn parse_relay_urls(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}
