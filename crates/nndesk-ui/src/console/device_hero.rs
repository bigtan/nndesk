//! 一体化 `270px` Hero 桌面预览卡与紧贴 5 格平衡动作条（`文件传输 | 观看模式 | 终端 | 端口映射 | ⊞`）。
//!
//! - 在线或已连接时呈现焦点进入/唤醒远控入口；
//! - 离线且未连接时：已配置 WoL 展示圆形唤醒按钮与 `远程开机 (WoL)`，未配置 WoL 则呈现克制静音的离线状态（无误导亮色大按钮）；
//! - 底部动作条在离线时对 `文件传输 / 观看模式 / 终端` 降饱和（`opacity(0.45)`）并点击给出清晰提示，`端口映射` 保持可点开预配。
//!
//! @author kongweiguang

use gpui_kit::{
    Anchor, AnyElement, Context, FontWeight, anchored,
    assets::IconName,
    component::{Icon, Sizable as _, button::Button},
    deferred, div,
    prelude::*,
    px,
};
use nndesk_domain::{AccessMode, Device, StreamProfile};

#[path = "device_hero_preview.rs"]
mod preview;
use preview::{render_online_orbs, render_preview_center_content};

use crate::{
    console::{
        MainConsoleView, NoticeKind, device_detail::render_more_actions_popover,
        modals::ConsoleModal,
    },
    theme::ThemeTokens,
};

/// Hero 底部动作条固定动作枚举，用于测试与审查校验 1:1 对齐 UU 远程的 5 格顺序。
pub const HERO_ACTION_LABELS: [&str; 5] = ["文件传输", "观看模式", "终端", "端口映射", "⊞"];

/// 离线且无活跃连接时点击远端实时工具格的统一提示文案。
pub const OFFLINE_HERO_ACTION_NOTE: &str = "设备当前离线，请待设备上线后再执行该操作";

/// 渲染一体化 Hero 桌面预览卡（含活跃远控状态条与居中聚焦/离线诚实态）及紧贴 5 格平衡动作条。
pub fn render_hero_card(
    view: &MainConsoleView,
    device: &Device,
    online: bool,
    active_sessions: usize,
    default_profile: StreamProfile,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = device.id;
    let device_name = device.name.clone();
    let connected = active_sessions > 0;
    let reachable = online || connected;
    let has_wol = device.wol.is_some();
    let profile_for_hero = default_profile.clone();
    let profile_for_view = default_profile;
    let preview_interactive = reachable || has_wol;
    let pf_modal_active = matches!(
        view.active_modal,
        Some(ConsoleModal::PortForward {
            device_id: Some(id)
        }) if id == device_id
    );

    div()
        .relative()
        .flex_shrink_0()
        .rounded(theme.radius_panel)
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .overflow_hidden()
        .flex()
        .flex_col()
        .when(connected, |card| {
            let status_text = if active_sessions > 1 {
                format!("本机正在控制此电脑（{active_sessions} 个远控窗口）")
            } else {
                "本机正在控制此电脑".to_owned()
            };
            card.child(
                div()
                    .id("device-hero-connected-bar")
                    .w_full()
                    .flex_shrink_0()
                    .px(px(16.0))
                    .py(px(9.0))
                    .rounded_t(px(9.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .bg(theme.accent_soft)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .text_size(theme.text_sm)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.accent)
                            .child(Icon::new(IconName::MonitorPlay).small())
                            .child(status_text),
                    )
                    .child(
                        Button::new("hero-disconnect-all")
                            .xsmall()
                            .label("断开所有远控")
                            .on_click(cx.listener(move |view, _, _, cx| {
                                cx.stop_propagation();
                                match view.bridge.disconnect_device_sessions(&device_id) {
                                    Ok(()) => {
                                        view.refresh_snapshots(cx);
                                        view.show_notice(
                                            NoticeKind::Info,
                                            "已断开该设备的全部活跃远控会话",
                                            cx,
                                        );
                                    }
                                    Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                                }
                            })),
                    ),
            )
        })
        .child(
            div()
                .id("device-hero-preview")
                .relative()
                .h(theme.metrics.hero_preview_height)
                .w_full()
                .flex_shrink_0()
                .when(!connected, |preview| preview.rounded_t(px(9.0)))
                .overflow_hidden()
                .bg(if reachable {
                    theme.hero_canvas_bg
                } else {
                    theme.hero_canvas_offline_bg
                })
                .flex()
                .items_center()
                .justify_center()
                .when(preview_interactive, |preview| {
                    preview
                        .cursor_pointer()
                        .on_click(cx.listener(move |view, _, _, cx| {
                            if view.bridge.active_session_count(&device_id) > 0 {
                                match view.bridge.focus_device_session(&device_id) {
                                    Ok(()) => {
                                        view.show_notice(NoticeKind::Info, "已前置显示远控窗口", cx)
                                    }
                                    Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                                }
                            } else if online {
                                view.launch_device_session(
                                    device_id,
                                    AccessMode::FullControl,
                                    profile_for_hero.clone(),
                                    None,
                                    cx,
                                );
                            } else if has_wol {
                                match view.bridge.wake_device(device_id) {
                                    Ok(()) => view.show_notice(
                                        NoticeKind::Success,
                                        "已向离线设备发送 Wake-on-LAN 魔术包",
                                        cx,
                                    ),
                                    Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                                }
                            }
                        }))
                })
                .when(reachable, |preview| render_online_orbs(preview, theme))
                .child(render_preview_center_content(
                    device_id, connected, online, has_wol, theme, cx,
                )),
        )
        .child(
            div()
                .id("device-hero-action-bar")
                .w_full()
                .h(theme.metrics.hero_action_height)
                .flex_shrink_0()
                .border_t_1()
                .border_color(theme.border)
                .bg(theme.surface)
                .flex()
                .flex_row()
                .child(hero_action_cell(
                    HeroActionCellSpec {
                        id: "hero-act-files",
                        icon: IconName::FolderOpen,
                        label: Some("文件传输"),
                        border_right: true,
                        compact_width: false,
                        active: false,
                        dimmed: !reachable,
                        tip: None,
                    },
                    theme,
                    cx.listener(move |view, _, _, cx| {
                        if reachable {
                            view.open_file_transfer_for(device_id, cx);
                        } else {
                            view.show_notice(NoticeKind::Info, OFFLINE_HERO_ACTION_NOTE, cx);
                        }
                    }),
                ))
                .child(hero_action_cell(
                    HeroActionCellSpec {
                        id: "hero-act-viewonly",
                        icon: IconName::Eye,
                        label: Some("观看模式"),
                        border_right: true,
                        compact_width: false,
                        active: false,
                        dimmed: !reachable,
                        tip: None,
                    },
                    theme,
                    cx.listener(move |view, _, _, cx| {
                        if reachable {
                            view.launch_device_session(
                                device_id,
                                AccessMode::ViewOnly,
                                profile_for_view.clone(),
                                None,
                                cx,
                            );
                        } else {
                            view.show_notice(NoticeKind::Info, OFFLINE_HERO_ACTION_NOTE, cx);
                        }
                    }),
                ))
                .child(hero_action_cell(
                    HeroActionCellSpec {
                        id: "hero-act-terminal",
                        icon: IconName::SquareTerminal,
                        label: Some("终端"),
                        border_right: true,
                        compact_width: false,
                        active: reachable && view.terminal_opening_for == Some(device_id),
                        dimmed: !reachable,
                        tip: Some("打开远程持久化终端"),
                    },
                    theme,
                    cx.listener(move |view, _, _, cx| {
                        if reachable {
                            view.open_terminal_for(device_id, cx);
                        } else {
                            view.show_notice(NoticeKind::Info, OFFLINE_HERO_ACTION_NOTE, cx);
                        }
                    }),
                ))
                .child(hero_action_cell(
                    HeroActionCellSpec {
                        id: "hero-act-port-forward",
                        icon: IconName::Network,
                        label: Some("端口映射"),
                        border_right: true,
                        compact_width: false,
                        active: pf_modal_active,
                        dimmed: false,
                        tip: None,
                    },
                    theme,
                    cx.listener(move |view, _, _, cx| {
                        view.open_port_forward_modal_for(Some(device_id), cx);
                    }),
                ))
                .child(hero_action_cell(
                    HeroActionCellSpec {
                        id: "hero-act-more",
                        icon: IconName::Grid2x2,
                        label: None,
                        border_right: false,
                        compact_width: true,
                        active: view.more_actions_open,
                        dimmed: false,
                        tip: Some("更多电源与唤醒操作"),
                    },
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.more_actions_open = !view.more_actions_open;
                        view.device_menu_open = false;
                        window.focus(&view.focus_handle, cx);
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )),
        )
        .when(view.more_actions_open, |card| {
            card.child(
                div()
                    .absolute()
                    .right(px(8.0))
                    .bottom(theme.metrics.hero_action_height)
                    .child(
                        deferred(
                            anchored()
                                .anchor(Anchor::BottomRight)
                                .snap_to_window_with_margin(px(8.0))
                                .child(render_more_actions_popover(
                                    device_id,
                                    device_name,
                                    reachable,
                                    has_wol,
                                    theme,
                                    cx,
                                )),
                        )
                        .with_priority(1),
                    ),
            )
        })
        .into_any_element()
}

/// Hero 下方紧贴动作条单个等分格的布局与语义描述符。
struct HeroActionCellSpec {
    id: &'static str,
    icon: IconName,
    label: Option<&'static str>,
    border_right: bool,
    compact_width: bool,
    active: bool,
    dimmed: bool,
    tip: Option<&'static str>,
}

/// 渲染 Hero 下方紧贴动作条的单个等分格（前 4 格 `flex_1`，第 5 格固定 `52px` 容纳 `⊞`）。
fn hero_action_cell(
    spec: HeroActionCellSpec,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let dimmed = spec.dimmed;
    div()
        .id(spec.id)
        .h_full()
        .when(!dimmed, |cell| cell.cursor_pointer())
        .when(dimmed, |cell| cell.opacity(0.45))
        .when(spec.compact_width, |cell| cell.w(px(52.0)).flex_shrink_0())
        .when(!spec.compact_width, |cell| cell.flex_1().min_w_0())
        .when(spec.border_right, |cell| {
            cell.border_r_1().border_color(theme.border)
        })
        .when(spec.active && !dimmed, |cell| cell.bg(theme.selected))
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .px(px(6.0))
        .text_size(theme.text_sm)
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .when(!dimmed, |cell| {
            cell.hover(move |style| style.bg(theme.hover))
        })
        .when_some(spec.tip, |cell, text| {
            cell.tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(text).build(window, cx)
            })
        })
        .on_click(on_click)
        .child(
            Icon::new(spec.icon)
                .small()
                .text_color(if spec.active && !dimmed {
                    theme.accent
                } else {
                    theme.muted
                }),
        )
        .when_some(spec.label, |cell, text| {
            cell.child(div().truncate().child(text))
        })
        .into_any_element()
}
