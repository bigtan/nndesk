//! 全部设备 / 收藏设备总览栅格视图与设备规格元数据格式化辅助函数。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString, assets::IconName, div, prelude::*, px,
};
use nndesk_domain::{
    ChromaSubsampling, ColorDepth, Device, DeviceDiscoverySource, DeviceOs, DeviceStatus,
    VideoCodecKind,
};

use crate::{
    console::{ConsoleNav, MainConsoleView},
    theme::{
        ThemeTokens,
        ui_surface::{empty_state, os_badge, panel_card, soft_tag, status_dot},
    },
};

/// 渲染`全部设备`或`收藏设备`设备簿栅格视图，点击任意卡片切入对应设备详情。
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
        "共 {} 台设备（{} 在线 / {} 离线）",
        filtered.len(),
        online_count,
        filtered.len().saturating_sub(online_count)
    );

    let mut body = div().flex().flex_wrap().gap(px(12.0));
    if filtered.is_empty() {
        body = body.child(empty_state(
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
        ));
    } else {
        for device in filtered {
            let id = device.id;
            let online = device.status == DeviceStatus::Online;
            let name = device.name.clone();
            let short_ep = device.endpoint_id.short_label();
            let stable_id = SharedString::from(format!("device-grid-card-{id}"));
            body = body.child(
                panel_card(theme)
                    .id(stable_id)
                    .w(px(280.0))
                    .p(px(14.0))
                    .gap(px(10.0))
                    .cursor_pointer()
                    .hover(move |style| style.border_color(theme.accent).bg(theme.surface))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.select_nav(ConsoleNav::Device(id), cx);
                    }))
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
                                    .child(os_badge(theme, device.os, online))
                                    .child(
                                        div()
                                            .text_size(theme.text_body)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .truncate()
                                            .child(name),
                                    ),
                            )
                            .child(status_dot(theme, online)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .font_family(ThemeTokens::mono_font_family())
                                    .text_size(theme.text_xs)
                                    .text_color(theme.subtle)
                                    .child(short_ep),
                            )
                            .child(soft_tag(theme, if online { "进入详情" } else { "离线" })),
                    ),
            );
        }
    }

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
