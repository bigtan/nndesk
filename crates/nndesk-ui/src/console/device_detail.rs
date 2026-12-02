//! 设备详情页主视图：状态行、`⋮` 上下文菜单、一体化 Hero 卡引用与快速启动预设栅格。
//!
//! 精确对齐 `design.md` §2.1 与交互原型布局比例，所有色值仅从 `ThemeTokens` 读取。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{Icon, Sizable as _},
    div,
    prelude::*,
    px,
};
use nndesk_application::RemotePowerAction;
use nndesk_domain::{
    AccessMode, ChromaSubsampling, ColorDepth, Device, DeviceId, DeviceStatus, QuickLaunchPreset,
    StreamProfile,
};
use uuid::Uuid;

use crate::{
    console::{
        MainConsoleView, NoticeKind,
        device_grid::{device_codec_badge, device_path_badge, device_spec_summary},
        device_hero::render_hero_card,
    },
    theme::{
        ThemeTokens,
        ui_popup::{menu_item_row, popup_divider, popup_surface},
        ui_surface::{empty_state, mono_meta_badge, section_header, soft_tag, status_pill},
    },
};

pub use crate::console::device_grid::render_device_grid;

/// 渲染单台选中设备的详情主内容区。
pub fn render_device_detail(
    view: &MainConsoleView,
    device_id: DeviceId,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let Some(device) = view.devices.iter().find(|item| item.id == device_id) else {
        return div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .px(theme.metrics.main_padding_x)
            .py(theme.metrics.main_padding_y)
            .child(empty_state(
                theme,
                IconName::Monitor,
                "尚未选择设备",
                Some(SharedString::from(
                    "请在左侧选择一台已配对设备，或前往“开始协助”通过 P2P 票据直连",
                )),
            ))
            .into_any_element();
    };

    let online = device.status == DeviceStatus::Online;
    let route_badge = device_path_badge(device);
    let codec_badge = device_codec_badge(device);
    let spec_summary = device_spec_summary(device);
    let default_profile = device.default_profile.clone();

    div()
        .id("console-pane-device-detail")
        .relative()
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
        .on_click(cx.listener(|view, _, _, cx| {
            if view.device_menu_open || view.more_actions_open {
                view.device_menu_open = false;
                view.more_actions_open = false;
                cx.notify();
            }
        }))
        .child(render_device_header(
            view,
            device,
            online,
            route_badge,
            codec_badge,
            theme,
            cx,
        ))
        .child(render_hero_card(
            view,
            device,
            online,
            spec_summary,
            default_profile,
            theme,
            cx,
        ))
        .child(render_quick_launch_section(device, theme, cx))
        .into_any_element()
}

/// 渲染设备顶部状态行：状态胶囊 + 设备名 + `⋮` 上下文菜单触发器 + 右侧路径/编解码轻徽标。
fn render_device_header(
    view: &MainConsoleView,
    device: &Device,
    online: bool,
    route_badge: String,
    codec_badge: String,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = device.id;
    let endpoint_str = device.endpoint_id.as_str().to_owned();
    let endpoint_short = device.endpoint_id.short_label();
    let favorite = device.favorite;
    let has_wol = device.wol.is_some();

    div()
        .relative()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .min_w_0()
                .child(status_pill(
                    theme,
                    online,
                    if online { "在线" } else { "离线" },
                ))
                .child(
                    div()
                        .text_size(theme.text_title)
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme.foreground)
                        .truncate()
                        .child(device.name.clone()),
                )
                .child(
                    div()
                        .id("device-more-menu-trigger")
                        .w(px(30.0))
                        .h(px(30.0))
                        .rounded(theme.radius_ctrl)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(theme.muted)
                        .when(view.device_menu_open, |btn| btn.bg(theme.hover))
                        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.device_menu_open = !view.device_menu_open;
                            view.more_actions_open = false;
                            cx.stop_propagation();
                            cx.notify();
                        }))
                        .child(Icon::new(IconName::EllipsisVertical).small()),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .flex_shrink_0()
                .child(mono_meta_badge(theme, route_badge))
                .child(mono_meta_badge(theme, codec_badge)),
        )
        .when(view.device_menu_open, |header| {
            header.child(render_device_context_menu(
                device_id,
                endpoint_str,
                endpoint_short,
                favorite,
                has_wol,
                theme,
                cx,
            ))
        })
        .into_any_element()
}

/// 渲染设备标题旁 `⋮` 弹出菜单（复制 EndpointId / 收藏 / 局域网唤醒 / 锁屏 / 移除设备）。
fn render_device_context_menu(
    device_id: DeviceId,
    endpoint_str: String,
    endpoint_short: String,
    favorite: bool,
    has_wol: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    div()
        .id("device-context-menu-popover")
        .absolute()
        .top(px(36.0))
        .left(px(120.0))
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(
            popup_surface(theme, px(224.0))
                .child(
                    menu_item_row(
                        "dev-menu-copy-id",
                        theme,
                        IconName::Copy,
                        "复制 EndpointId",
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.device_menu_open = false;
                        view.copy_text(
                            &endpoint_str,
                            format!("已复制设备 EndpointId：{endpoint_short}"),
                            cx,
                        );
                    })),
                )
                .child(
                    menu_item_row(
                        "dev-menu-toggle-fav",
                        theme,
                        IconName::Star,
                        if favorite {
                            "取消收藏设备"
                        } else {
                            "加入收藏设备"
                        },
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.device_menu_open = false;
                        match view.bridge.toggle_favorite(device_id) {
                            Ok(updated) => {
                                view.refresh_snapshots(cx);
                                view.show_notice(
                                    NoticeKind::Success,
                                    if updated.favorite {
                                        "已加入收藏设备"
                                    } else {
                                        "已取消收藏"
                                    },
                                    cx,
                                );
                            }
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        }
                    })),
                )
                .child(
                    menu_item_row(
                        "dev-menu-wol",
                        theme,
                        IconName::Wifi,
                        if has_wol {
                            "局域网唤醒 (WoL)"
                        } else {
                            "局域网唤醒（未配置 MAC）"
                        },
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.device_menu_open = false;
                        match view.bridge.wake_device(device_id) {
                            Ok(()) => view.show_notice(
                                NoticeKind::Success,
                                "已发送 Wake-on-LAN 唤醒魔术包",
                                cx,
                            ),
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        }
                    })),
                )
                .child(
                    menu_item_row(
                        "dev-menu-lock",
                        theme,
                        IconName::Shield,
                        "锁定远端屏幕",
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.device_menu_open = false;
                        match view
                            .bridge
                            .send_power_action(device_id, RemotePowerAction::LockScreen)
                        {
                            Ok(()) => {
                                view.show_notice(NoticeKind::Info, "已向远端发送锁屏指令", cx)
                            }
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        }
                    })),
                )
                .child(popup_divider(theme))
                .child(
                    menu_item_row(
                        "dev-menu-remove",
                        theme,
                        IconName::X,
                        "移除此设备",
                        None,
                        false,
                        true,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.device_menu_open = false;
                        match view.bridge.remove_device(device_id) {
                            Ok(()) => {
                                view.refresh_snapshots(cx);
                                view.show_notice(NoticeKind::Info, "已从设备簿移除该设备", cx);
                            }
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        }
                    })),
                ),
        )
        .into_any_element()
}

/// 渲染快速启动预设栅格（绑定真实 `StreamProfile`）与虚线 `+ 添加预设` 槽位。
fn render_quick_launch_section(
    device: &Device,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = device.id;
    let presets: Vec<QuickLaunchPreset> = if device.presets.is_empty() {
        default_quick_launch_presets()
    } else {
        device.presets.clone()
    };

    let card_bg = if theme.is_dark() {
        theme.surface
    } else {
        theme.surface_subtle
    };
    let card_hover_bg = if theme.is_dark() {
        theme.hover
    } else {
        theme.surface
    };

    let mut grid = div().flex().flex_wrap().gap(px(12.0));
    for preset in presets {
        let preset_clone = preset.clone();
        let tag = preset_badge(&preset.profile);
        let stable_id = SharedString::from(format!("quick-preset-{}", preset.id));
        grid = grid.child(
            div()
                .id(stable_id)
                .flex_1()
                .min_w(px(180.0))
                .p(px(14.0))
                .rounded(theme.radius_panel)
                .border_1()
                .border_color(if theme.is_dark() {
                    theme.border_strong
                } else {
                    theme.border
                })
                .bg(card_bg)
                .flex()
                .flex_col()
                .gap(px(6.0))
                .cursor_pointer()
                .hover(move |style| style.border_color(theme.accent).bg(card_hover_bg))
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.launch_preset(device_id, &preset_clone, cx);
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .truncate()
                                .child(preset.name),
                        )
                        .child(soft_tag(theme, tag)),
                )
                .child(
                    div()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.5))
                        .text_color(theme.muted)
                        .truncate()
                        .child(preset.description),
                ),
        );
    }

    let next_index = device.presets.len() + 1;
    grid = grid.child(
        div()
            .id("quick-launch-add-preset")
            .flex_1()
            .min_w(px(160.0))
            .min_h(px(76.0))
            .rounded(theme.radius_panel)
            .border_1()
            .border_dashed()
            .border_color(theme.border_strong)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .cursor_pointer()
            .text_size(px(12.5))
            .text_color(theme.muted)
            .hover(move |style| {
                style
                    .border_color(theme.accent)
                    .bg(theme.accent_soft)
                    .text_color(theme.accent)
            })
            .on_click(cx.listener(move |view, _, _, cx| {
                let new_preset = QuickLaunchPreset {
                    id: Uuid::new_v4(),
                    name: format!("均衡场景 #{next_index}"),
                    description: "HEVC 60Hz · 25Mbps · 剪贴板同步".to_owned(),
                    profile: StreamProfile::balanced(),
                    preferred_display_id: None,
                    access_mode: AccessMode::FullControl,
                };
                match view.bridge.upsert_preset(device_id, new_preset) {
                    Ok(_) => {
                        view.refresh_snapshots(cx);
                        view.show_notice(NoticeKind::Success, "已新增快速启动预设", cx);
                    }
                    Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                }
            }))
            .child(
                div()
                    .w(px(28.0))
                    .h(px(28.0))
                    .rounded_full()
                    .bg(theme.hover)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Icon::new(IconName::Plus).small()),
            )
            .child("添加预设"),
    );

    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(section_header(
            theme,
            "快捷场景",
            Some(SharedString::from("绑定串流参数预设，一键直达")),
        ))
        .child(grid)
        .into_any_element()
}

/// 生成内置默认串流快捷场景，专注画质与键鼠配置、不做商业化应用启动器。
fn default_quick_launch_presets() -> Vec<QuickLaunchPreset> {
    vec![
        QuickLaunchPreset {
            id: Uuid::from_u128(1),
            name: "高刷游戏 144Hz".to_owned(),
            description: "HEVC · 144Hz · 相对锁鼠".to_owned(),
            profile: StreamProfile::high_refresh_game(),
            preferred_display_id: None,
            access_mode: AccessMode::FullControl,
        },
        QuickLaunchPreset {
            id: Uuid::from_u128(2),
            name: "真彩办公 4:4:4".to_owned(),
            description: "HEVC 4:4:4 · 60Hz · 剪贴板同步".to_owned(),
            profile: StreamProfile::office_true_color(),
            preferred_display_id: None,
            access_mode: AccessMode::FullControl,
        },
    ]
}

/// 生成预设卡片右上角紧凑特性标签。
fn preset_badge(profile: &StreamProfile) -> String {
    if profile.chroma == ChromaSubsampling::Yuv444 {
        "4:4:4".to_owned()
    } else if profile.color_depth == ColorDepth::Bit10 {
        "HDR".to_owned()
    } else {
        format!("{}Hz", profile.target_fps)
    }
}
