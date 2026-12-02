//! 一体化 `270px` Hero 桌面预览卡与紧贴 5 格动作条（文件传输、观看模式、终端、端口映射、⊞ 更多）。
//!
//! 严格维持单层圆角容器，不拆分成割裂双卡。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, BoxShadow, Context, FontWeight,
    assets::IconName,
    component::{Icon, Sizable as _},
    div, point,
    prelude::*,
    px,
};
use nndesk_application::RemotePowerAction;
use nndesk_domain::{AccessMode, Device, StreamProfile};

use crate::{
    console::{MainConsoleView, NoticeKind},
    theme::{
        ThemeTokens,
        ui_popup::{menu_item_row, popup_divider, popup_surface},
    },
};

/// 渲染一体化 Hero 桌面预览卡与紧贴 5 格动作条。
pub fn render_hero_card(
    view: &MainConsoleView,
    device: &Device,
    online: bool,
    spec_summary: String,
    default_profile: StreamProfile,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = device.id;
    let has_wol = device.wol.is_some();
    let profile_for_hero = default_profile.clone();
    let profile_for_view = default_profile.clone();
    let profile_for_more = default_profile;

    let cta_label = if online {
        "进入桌面"
    } else if has_wol {
        "设备离线 · 发送 WoL 唤醒"
    } else {
        "设备离线 · 未配置 WoL"
    };

    div()
        .relative()
        .rounded(theme.radius_panel)
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .id("device-hero-preview")
                .relative()
                .h(theme.metrics.hero_preview_height)
                .w_full()
                .rounded_t(px(9.0))
                .overflow_hidden()
                .bg(if online {
                    theme.hero_canvas_bg
                } else {
                    theme.hero_canvas_offline_bg
                })
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .on_click(cx.listener(move |view, _, _, cx| {
                    if online {
                        view.launch_device_session(
                            device_id,
                            AccessMode::FullControl,
                            profile_for_hero.clone(),
                            None,
                            cx,
                        );
                    } else {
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
                .when(online, |preview| {
                    preview
                        .child(
                            div()
                                .absolute()
                                .w(px(340.0))
                                .h(px(340.0))
                                .rounded_full()
                                .bg(theme.hero_orb_outer)
                                .shadow(vec![BoxShadow {
                                    color: theme.hero_orb_glow,
                                    offset: point(px(0.0), px(0.0)),
                                    blur_radius: px(72.0),
                                    spread_radius: px(12.0),
                                    inset: false,
                                }]),
                        )
                        .child(
                            div()
                                .absolute()
                                .w(px(236.0))
                                .h(px(236.0))
                                .rounded_full()
                                .border_1()
                                .border_color(theme.hero_orb_border)
                                .bg(theme.hero_orb_fill)
                                .shadow(vec![
                                    BoxShadow {
                                        color: theme.hero_orb_glow,
                                        offset: point(px(0.0), px(0.0)),
                                        blur_radius: px(42.0),
                                        spread_radius: px(2.0),
                                        inset: false,
                                    },
                                    BoxShadow {
                                        color: theme.hero_orb_inner,
                                        offset: point(px(0.0), px(0.0)),
                                        blur_radius: px(32.0),
                                        spread_radius: px(0.0),
                                        inset: true,
                                    },
                                ]),
                        )
                        .child(
                            div()
                                .absolute()
                                .w(px(148.0))
                                .h(px(148.0))
                                .rounded_full()
                                .bg(theme.hero_orb_inner),
                        )
                })
                .child(
                    div()
                        .absolute()
                        .top(px(12.0))
                        .left(px(14.0))
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(5.0))
                        .border_1()
                        .border_color(theme.hero_spec_border)
                        .bg(theme.hero_spec_bg)
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.5))
                        .text_color(theme.primary_foreground)
                        .child(spec_summary),
                )
                .child(
                    div()
                        .px(px(22.0))
                        .py(px(10.0))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.hero_cta_border)
                        .bg(theme.hero_cta_bg)
                        .shadow_md()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .text_size(px(15.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.primary_foreground)
                        .hover(move |style| {
                            if online {
                                style.bg(theme.accent)
                            } else {
                                style
                            }
                        })
                        .child(cta_label)
                        .when(online, |cta| {
                            cta.child(Icon::new(IconName::ArrowRight).small())
                        }),
                ),
        )
        .child(
            div()
                .w_full()
                .h(theme.metrics.hero_action_height)
                .border_t_1()
                .border_color(theme.border)
                .bg(theme.surface)
                .flex()
                .flex_row()
                .child(hero_action_cell(
                    "hero-act-files",
                    IconName::FolderOpen,
                    Some("文件传输"),
                    true,
                    false,
                    theme,
                    cx.listener(move |view, _, _, cx| {
                        view.open_file_drawer(device_id, cx);
                    }),
                ))
                .child(hero_action_cell(
                    "hero-act-viewonly",
                    IconName::Eye,
                    Some("观看模式"),
                    true,
                    false,
                    theme,
                    cx.listener(move |view, _, _, cx| {
                        view.launch_device_session(
                            device_id,
                            AccessMode::ViewOnly,
                            profile_for_view.clone(),
                            None,
                            cx,
                        );
                    }),
                ))
                .child(hero_action_cell(
                    "hero-act-terminal",
                    IconName::SquareTerminal,
                    Some("终端"),
                    true,
                    false,
                    theme,
                    cx.listener(
                        move |view, _, _, cx| match view.bridge.open_terminal(device_id) {
                            Ok(()) => view.show_notice(
                                NoticeKind::Success,
                                "已通过独立 QUIC 批量流打开远端终端",
                                cx,
                            ),
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        },
                    ),
                ))
                .child(hero_action_cell(
                    "hero-act-port-forward",
                    IconName::Network,
                    Some("端口映射"),
                    true,
                    false,
                    theme,
                    cx.listener(move |view, _, _, cx| {
                        match view.bridge.open_port_forward(device_id) {
                            Ok(()) => view.show_notice(
                                NoticeKind::Info,
                                "端口映射面板已打开：支持 TCP/UDP 经 Iroh 安全转发",
                                cx,
                            ),
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        }
                    }),
                ))
                .child(hero_action_cell(
                    "hero-act-more",
                    IconName::Grid2x2,
                    None,
                    false,
                    true,
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.more_actions_open = !view.more_actions_open;
                        view.device_menu_open = false;
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )),
        )
        .when(view.more_actions_open, |card| {
            card.child(render_more_actions_popover(
                device_id,
                profile_for_more,
                theme,
                cx,
            ))
        })
        .into_any_element()
}

/// 渲染第 5 格 `⊞ 更多` 实用设备操作菜单（文件传输 / 观看模式 / 终端 / 端口映射 / WoL / 重启 / 关机）。
fn render_more_actions_popover(
    device_id: nndesk_domain::DeviceId,
    default_profile: StreamProfile,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    div()
        .id("hero-more-menu-popover")
        .absolute()
        .right(px(8.0))
        .bottom(px(52.0))
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(
            popup_surface(theme, px(216.0))
                .child(
                    menu_item_row(
                        "hero-more-files",
                        theme,
                        IconName::FolderOpen,
                        "文件传输",
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.more_actions_open = false;
                        view.open_file_drawer(device_id, cx);
                    })),
                )
                .child(
                    menu_item_row(
                        "hero-more-viewonly",
                        theme,
                        IconName::Eye,
                        "观看模式",
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.more_actions_open = false;
                        view.launch_device_session(
                            device_id,
                            AccessMode::ViewOnly,
                            default_profile.clone(),
                            None,
                            cx,
                        );
                    })),
                )
                .child(
                    menu_item_row(
                        "hero-more-terminal",
                        theme,
                        IconName::SquareTerminal,
                        "终端",
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.more_actions_open = false;
                        match view.bridge.open_terminal(device_id) {
                            Ok(()) => view.show_notice(
                                NoticeKind::Success,
                                "已通过独立 QUIC 批量流打开远端终端",
                                cx,
                            ),
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        }
                    })),
                )
                .child(
                    menu_item_row(
                        "hero-more-port",
                        theme,
                        IconName::Network,
                        "端口映射",
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.more_actions_open = false;
                        match view.bridge.open_port_forward(device_id) {
                            Ok(()) => view.show_notice(
                                NoticeKind::Info,
                                "端口映射面板已打开：支持 TCP/UDP 经 Iroh 安全转发",
                                cx,
                            ),
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        }
                    })),
                )
                .child(popup_divider(theme))
                .child(
                    menu_item_row(
                        "hero-more-wol",
                        theme,
                        IconName::Wifi,
                        "远程开机 (WoL)",
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.more_actions_open = false;
                        match view.bridge.wake_device(device_id) {
                            Ok(()) => {
                                view.show_notice(NoticeKind::Success, "已发送局域网唤醒魔术包", cx)
                            }
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        }
                    })),
                )
                .child(
                    menu_item_row(
                        "hero-more-restart",
                        theme,
                        IconName::RotateCw,
                        "重启",
                        None,
                        false,
                        true,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.more_actions_open = false;
                        match view
                            .bridge
                            .send_power_action(device_id, RemotePowerAction::Restart)
                        {
                            Ok(()) => {
                                view.show_notice(NoticeKind::Info, "已向远端下发重启请求", cx)
                            }
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        }
                    })),
                )
                .child(
                    menu_item_row(
                        "hero-more-shutdown",
                        theme,
                        IconName::Power,
                        "关机",
                        None,
                        false,
                        true,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.more_actions_open = false;
                        match view
                            .bridge
                            .send_power_action(device_id, RemotePowerAction::Shutdown)
                        {
                            Ok(()) => {
                                view.show_notice(NoticeKind::Info, "已向远端下发关机请求", cx)
                            }
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        }
                    })),
                ),
        )
        .into_any_element()
}

/// 渲染 Hero 下方紧贴动作条的单个等分格（前 4 格 `flex_1`，第 5 格固定 `56px`）。
fn hero_action_cell(
    id: &'static str,
    icon: IconName,
    label: Option<&'static str>,
    border_right: bool,
    compact_width: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .h_full()
        .when(compact_width, |cell| cell.w(px(56.0)).flex_shrink_0())
        .when(!compact_width, |cell| cell.flex_1().min_w_0())
        .when(border_right, |cell| {
            cell.border_r_1().border_color(theme.border)
        })
        .flex()
        .items_center()
        .justify_center()
        .gap(px(7.0))
        .cursor_pointer()
        .text_size(theme.text_sm)
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .hover(move |style| style.bg(theme.hover))
        .on_click(on_click)
        .child(Icon::new(icon).small().text_color(theme.muted))
        .when_some(label, |cell, text| cell.child(text))
        .into_any_element()
}
