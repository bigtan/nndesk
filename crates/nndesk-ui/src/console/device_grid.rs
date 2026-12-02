//! 全部设备 / 收藏设备分组清单视图（`电脑 N`）与设备规格元数据格式化辅助函数。
//!
//! 每行展示在线点、OS 徽标、设备名、`本机` 或 `LAN/P2P` 轻标签、收藏指示与右侧 `›` 箭头，点击直达设备详情。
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
use nndesk_domain::{
    ChromaSubsampling, ColorDepth, Device, DeviceDiscoverySource, DeviceOs, DeviceStatus,
    VideoCodecKind,
};

use crate::{
    console::{ConsoleNav, MainConsoleView},
    theme::{
        ThemeTokens,
        ui_surface::{empty_state, os_badge, soft_tag, status_dot},
    },
};

/// 渲染`全部设备`或`收藏设备`分组设备清单视图（`电脑 N`），点击任意行切入对应设备详情页。
pub fn render_device_grid(
    view: &MainConsoleView,
    favorites_only: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let filtered: Vec<&Device> = view
        .devices
        .iter()
        .filter(|device| !favorites_only || device.favorite)
        .collect();
    let title = if favorites_only {
        "收藏设备"
    } else {
        "全部设备"
    };
    let online_count = filtered
        .iter()
        .filter(|item| item.status == DeviceStatus::Online)
        .count();
    let subtitle = format!(
        "共 {} 台电脑（{} 在线 / {} 离线）",
        filtered.len(),
        online_count,
        filtered.len().saturating_sub(online_count)
    );
    let local_endpoint = &view.node_status.endpoint_id;
    let card_bg = if theme.is_dark() {
        theme.surface
    } else {
        theme.surface_subtle
    };

    let body: AnyElement = if filtered.is_empty() {
        div()
            .rounded(theme.radius_panel)
            .border_1()
            .border_color(theme.border)
            .bg(card_bg)
            .child(empty_state(
                theme,
                if favorites_only {
                    IconName::Star
                } else {
                    IconName::Monitor
                },
                if favorites_only {
                    "暂无收藏设备"
                } else {
                    "设备簿为空"
                },
                Some(SharedString::from(
                    "可在设备详情右上角“⋮”菜单中将常用主机加入收藏，或在“开始协助”中发现局域网设备",
                )),
            ))
            .into_any_element()
    } else {
        let mut list = div()
            .rounded(theme.radius_panel)
            .border_1()
            .border_color(if theme.is_dark() {
                theme.border_strong
            } else {
                theme.border
            })
            .bg(card_bg)
            .overflow_hidden()
            .flex()
            .flex_col();

        for (idx, device) in filtered.iter().enumerate() {
            let is_last = idx + 1 == filtered.len();
            let is_local = &device.endpoint_id == local_endpoint;
            list = list.child(render_device_list_row(device, is_local, is_last, theme, cx));
        }

        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(theme.text_sm)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(Icon::new(IconName::Monitor).small().text_color(theme.muted))
                    .child(format!("电脑 {}", filtered.len())),
            )
            .child(list)
            .into_any_element()
    };

    div()
        .id("console-pane-device-grid")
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
                        .child(title),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(subtitle),
                ),
        )
        .child(body)
        .into_any_element()
}

/// 渲染分组设备清单中的单台电脑行：在线点 + OS 徽标 + 名称 + `本机`/路由标签 + 规格 + `›` 箭头。
fn render_device_list_row(
    device: &Device,
    is_local: bool,
    is_last: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let id = device.id;
    let online = device.status == DeviceStatus::Online;
    let name = device.name.clone();
    let spec = device_spec_summary(device);
    let route_tag = if is_local {
        Some("本机")
    } else if !online {
        None
    } else if device.discovery_source == DeviceDiscoverySource::LanMdns
        || !device.lan_addresses.is_empty()
    {
        Some("LAN")
    } else {
        Some("P2P")
    };
    let stable_id = SharedString::from(format!("device-list-row-{id}"));

    div()
        .id(stable_id)
        .h(px(54.0))
        .px(px(16.0))
        .when(!is_last, |row| row.border_b_1().border_color(theme.border))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .cursor_pointer()
        .hover(move |style| style.bg(theme.hover))
        .on_click(cx.listener(move |view, _, _, cx| {
            view.select_nav(ConsoleNav::Device(id), cx);
        }))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .min_w_0()
                .child(status_dot(theme, online))
                .child(os_badge(theme, device.os, online))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .gap(px(1.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(theme.text_body)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if online {
                                            theme.foreground
                                        } else {
                                            theme.muted
                                        })
                                        .truncate()
                                        .child(name),
                                )
                                .when_some(route_tag, |row, tag| row.child(soft_tag(theme, tag))),
                        )
                        .child(
                            div()
                                .font_family(ThemeTokens::mono_font_family())
                                .text_size(px(11.5))
                                .text_color(theme.subtle)
                                .truncate()
                                .child(spec),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .flex_shrink_0()
                .when(device.favorite, |right| {
                    right.child(Icon::new(IconName::Star).small().text_color(theme.accent))
                })
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(if online { theme.success } else { theme.subtle })
                        .child(if online { "在线" } else { "离线" }),
                )
                .child(
                    Icon::new(IconName::ChevronRight)
                        .small()
                        .text_color(theme.subtle),
                ),
        )
        .into_any_element()
}

/// 生成设备顶部右侧路径状态轻徽标文本。
pub fn device_path_badge(device: &Device) -> String {
    if device.status != DeviceStatus::Online {
        return match device.last_seen_at {
            Some(ts) => format!("最后在线 {}", ts.format("%m-%d %H:%M")),
            None => "当前离线".to_owned(),
        };
    }
    if device.discovery_source == DeviceDiscoverySource::LanMdns || !device.lan_addresses.is_empty()
    {
        "Iroh Direct · LAN".to_owned()
    } else {
        "Iroh P2P · 直连优先".to_owned()
    }
}

/// 生成设备顶部右侧编解码能力轻徽标文本。
pub fn device_codec_badge(device: &Device) -> String {
    if device.status != DeviceStatus::Online {
        return if device.wol.is_some() {
            "支持 WoL 唤醒".to_owned()
        } else {
            "未配置 WoL".to_owned()
        };
    }
    let codec = match device.default_profile.preferred_codec {
        VideoCodecKind::Hevc => "HEVC",
        VideoCodecKind::Av1 => "AV1",
        VideoCodecKind::H264 => "H.264",
    };
    let depth = match device.default_profile.color_depth {
        ColorDepth::Bit10 => "10-bit",
        ColorDepth::Bit8 => "8-bit",
    };
    format!("{codec} {depth} · {}Hz", device.default_profile.target_fps)
}

/// 生成 Hero 左上角硬件/连接规格摘要，展示可读系统与串流参数而非原始十六进制节点哈希。
pub fn device_spec_summary(device: &Device) -> String {
    if device.status != DeviceStatus::Online {
        return if let Some(wol) = &device.wol {
            format!("设备离线 · WoL MAC {}", wol.mac_address)
        } else {
            "设备离线 · 请开启目标主机或配置局域网唤醒".to_owned()
        };
    }
    let os_label = match device.os {
        DeviceOs::Windows => "Windows",
        DeviceOs::MacOs => "macOS",
        DeviceOs::Linux => "Linux",
        DeviceOs::Unknown => "Remote Host",
    };
    let chroma = match device.default_profile.chroma {
        ChromaSubsampling::Yuv444 => "4:4:4",
        ChromaSubsampling::Yuv420 => "4:2:0",
    };
    format!(
        "{os_label} · {}Hz · {chroma} · {} Mbps",
        device.default_profile.target_fps,
        device.default_profile.max_bitrate_kbps / 1000
    )
}
