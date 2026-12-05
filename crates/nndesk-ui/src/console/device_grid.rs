//! 全部设备 / 收藏设备分组清单视图（`电脑 N`）与设备规格元数据格式化辅助函数。
//!
//! - `全部设备`（`!favorites_only`）：`电脑 N` 计数包含本机（`1 + 远端设备数`），首行固定渲染 `[本机]`
//!   （支持一键点击铅笔图标修改本机名称，无 `›` 箭头且不跳转远控详情）；
//! - `收藏设备`（`favorites_only`）：仅展示已收藏的远端设备。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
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
    session::input_bridge::current_local_os,
    theme::{
        ThemeTokens,
        ui_surface::{empty_state, os_badge, soft_tag, status_dot},
    },
};

/// 渲染`全部设备`或`收藏设备`分组设备清单视图（`电脑 N`）。
pub fn render_device_grid(
    view: &MainConsoleView,
    favorites_only: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let local_endpoint = &view.node_status.endpoint_id;
    let filtered: Vec<&Device> = view
        .devices
        .iter()
        .filter(|device| &device.endpoint_id != local_endpoint)
        .filter(|device| !favorites_only || device.favorite)
        .collect();
    let title = if favorites_only {
        "收藏设备"
    } else {
        "全部设备"
    };
    let remote_online = filtered
        .iter()
        .filter(|item| item.status == DeviceStatus::Online)
        .count();
    let remote_offline = filtered.len().saturating_sub(remote_online);
    let total_computers = if favorites_only {
        filtered.len()
    } else {
        1 + filtered.len()
    };
    let total_online = if favorites_only {
        remote_online
    } else {
        1 + remote_online
    };
    let subtitle =
        format!("共 {total_computers} 台电脑（{total_online} 在线 / {remote_offline} 离线）");
    let card_bg = if theme.is_dark() {
        theme.surface
    } else {
        theme.surface_subtle
    };

    let body: AnyElement = if favorites_only && filtered.is_empty() {
        div()
            .rounded(theme.radius_panel)
            .border_1()
            .border_color(theme.border)
            .bg(card_bg)
            .child(empty_state(
                theme,
                IconName::Star,
                "暂无收藏设备",
                Some(SharedString::from(
                    "可在设备详情右上角“⋮”菜单或“开始协助 → 最近连接”星标中将常用主机加入收藏",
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

        if !favorites_only {
            list = list.child(render_local_self_row(view, filtered.is_empty(), theme, cx));
        }

        for (idx, device) in filtered.iter().enumerate() {
            let is_last = idx + 1 == filtered.len();
            list = list.child(render_device_list_row(device, is_last, theme, cx));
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
                    .child(format!("电脑 {total_computers}")),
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

/// 渲染「全部设备」固定首行 `[本机]`：在线绿点 + 本机 OS 徽标 + 本机名称 + `本机` 轻标签 + 修改名称铅笔按钮 + `在线`（无 `›` 且点击不跳转）。
fn render_local_self_row(
    view: &MainConsoleView,
    is_last: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let local_os = current_local_os();
    let os_label = match local_os {
        DeviceOs::Windows => "Windows",
        DeviceOs::MacOs => "macOS",
        DeviceOs::Linux => "Linux",
        DeviceOs::Unknown => "Local Host",
    };
    let local_name = view.settings_draft.device_name.clone();
    let local_spec = format!("{os_label} · {}", view.node_status.path_summary);

    div()
        .id("device-list-row-local")
        .h(px(54.0))
        .px(px(16.0))
        .when(!is_last, |row| row.border_b_1().border_color(theme.border))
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
                .child(status_dot(theme, true))
                .child(os_badge(theme, local_os, true))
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
                                        .text_color(theme.foreground)
                                        .truncate()
                                        .child(local_name),
                                )
                                .child(soft_tag(theme, "本机")),
                        )
                        .child(
                            div()
                                .font_family(ThemeTokens::mono_font_family())
                                .text_size(px(11.5))
                                .text_color(theme.subtle)
                                .truncate()
                                .child(local_spec),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .flex_shrink_0()
                .child(
                    Button::new("local-device-rename-btn")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Pencil)
                        .tooltip("修改本机名称")
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.open_rename_local_modal(window, cx);
                        })),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.success)
                        .child("在线"),
                ),
        )
        .into_any_element()
}

/// 渲染分组设备清单中的单台远端电脑行：在线点 + OS 徽标 + 名称 + 规格 + `›` 箭头。
fn render_device_list_row(
    device: &Device,
    is_last: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let id = device.id;
    let online = device.status == DeviceStatus::Online;
    let name = device.name.clone();
    let spec = device_spec_summary(device);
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
