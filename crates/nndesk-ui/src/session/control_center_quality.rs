//! 控制中心`画质`二级子菜单：紧凑分段胶囊行覆盖帧率、分辨率、色彩编码（HEVC/H.264 + 4:4:4 / 10-bit HDR 开关）与码率档位。
//!
//! 诚实展示当前真实实现的编码器（HEVC / H.264），开启 4:4:4 或 10-bit HDR 时自动切换至 HEVC，
//! 切回 H.264 时同步关闭 4:4:4 与 10-bit HDR 并给出明确提示。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    component::{switch::Switch, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, QualityPreset, StreamProfile, VideoCodecKind};

use crate::{
    session::{RemoteSessionView, ResolutionPreset, capabilities::SessionFeature},
    theme::{
        ThemeTokens,
        ui_popup::{popup_divider, submenu_group_title},
    },
};

/// 渲染精炼版`画质`子菜单内容并注入传入的浮层容器。
pub fn render_quality_submenu(
    panel: gpui_kit::Div,
    view: &RemoteSessionView,
    profile: &StreamProfile,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> gpui_kit::Div {
    let fps_row = div()
        .px(px(6.0))
        .pb(px(4.0))
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(fps_pill(
            "sub-fps-30",
            "30",
            30,
            profile.target_fps,
            theme,
            cx,
        ))
        .child(fps_pill(
            "sub-fps-60",
            "60",
            60,
            profile.target_fps,
            theme,
            cx,
        ))
        .child(fps_pill(
            "sub-fps-120",
            "120",
            120,
            profile.target_fps,
            theme,
            cx,
        ))
        .child(fps_pill(
            "sub-fps-144",
            "144",
            144,
            profile.target_fps,
            theme,
            cx,
        ));

    let vd_cap = view.feature_capability(SessionFeature::VirtualDisplay);
    let vd_disabled_reason = if vd_cap.enabled {
        None
    } else {
        Some(
            vd_cap
                .disabled_reason
                .unwrap_or_else(|| "远端不支持虚拟超级屏".to_owned()),
        )
    };
    let res_row = div()
        .px(px(6.0))
        .pb(px(4.0))
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(res_pill(
            "sub-res-auto",
            "自适应",
            ResolutionPreset::Auto,
            view.resolution_preset,
            None,
            theme,
            cx,
        ))
        .child(res_pill(
            "sub-res-native",
            "原始",
            ResolutionPreset::Native,
            view.resolution_preset,
            None,
            theme,
            cx,
        ))
        .child(res_pill(
            "sub-res-1080",
            "1080P",
            ResolutionPreset::P1080,
            view.resolution_preset,
            vd_disabled_reason.clone(),
            theme,
            cx,
        ))
        .child(res_pill(
            "sub-res-2k",
            "2K",
            ResolutionPreset::P1440,
            view.resolution_preset,
            vd_disabled_reason.clone(),
            theme,
            cx,
        ))
        .child(res_pill(
            "sub-res-4k",
            "4K",
            ResolutionPreset::P2160,
            view.resolution_preset,
            vd_disabled_reason,
            theme,
            cx,
        ));

    let codec_row = div()
        .px(px(6.0))
        .pb(px(4.0))
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(codec_pill(
            "sub-codec-hevc",
            "HEVC",
            VideoCodecKind::Hevc,
            profile.preferred_codec,
            theme,
            cx,
        ))
        .child(codec_pill(
            "sub-codec-h264",
            "H.264",
            VideoCodecKind::H264,
            profile.preferred_codec,
            theme,
            cx,
        ));

    let is_auto_bitrate =
        profile.quality_preset == QualityPreset::Balanced && profile.max_bitrate_kbps == 25_000;
    let bitrate_row = div()
        .px(px(6.0))
        .pb(px(2.0))
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(bitrate_pill(
            "sub-br-auto",
            "自动",
            25_000,
            is_auto_bitrate,
            theme,
            cx,
        ))
        .child(bitrate_pill(
            "sub-br-8m",
            "8M",
            8_000,
            profile.max_bitrate_kbps == 8_000,
            theme,
            cx,
        ))
        .child(bitrate_pill(
            "sub-br-25m",
            "25M",
            25_000,
            !is_auto_bitrate && profile.max_bitrate_kbps == 25_000,
            theme,
            cx,
        ))
        .child(bitrate_pill(
            "sub-br-60m",
            "60M",
            60_000,
            profile.max_bitrate_kbps == 60_000,
            theme,
            cx,
        ))
        .child(bitrate_pill(
            "sub-br-120m",
            "120M",
            120_000,
            profile.max_bitrate_kbps >= 120_000,
            theme,
            cx,
        ));

    panel
        .child(submenu_group_title(theme, "帧率 (FPS)"))
        .child(fps_row)
        .child(submenu_group_title(theme, "分辨率"))
        .child(res_row)
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "色彩与编码"))
        .child(codec_row)
        .child(quality_switch_row(
            "sub-q-444",
            "真彩 4:4:4（文字锐利）",
            profile.chroma == ChromaSubsampling::Yuv444,
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                let enable = *checked;
                let mut next = view.snapshot.profile.clone();
                next.chroma = if enable {
                    ChromaSubsampling::Yuv444
                } else {
                    ChromaSubsampling::Yuv420
                };
                let mut note = if enable {
                    "已开启真彩 4:4:4"
                } else {
                    "已关闭真彩 4:4:4"
                };
                if enable && next.preferred_codec == VideoCodecKind::H264 {
                    next.preferred_codec = VideoCodecKind::Hevc;
                    note = "已开启真彩 4:4:4，编码器已自动切换为 HEVC";
                }
                next.quality_preset = QualityPreset::Custom;
                view.apply_profile_with_note(next, note, cx);
            }),
        ))
        .child(quality_switch_row(
            "sub-q-hdr10",
            "10-bit HDR",
            profile.color_depth == ColorDepth::Bit10,
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                let enable = *checked;
                let mut next = view.snapshot.profile.clone();
                next.color_depth = if enable {
                    ColorDepth::Bit10
                } else {
                    ColorDepth::Bit8
                };
                let mut note = if enable {
                    "已开启 10-bit HDR"
                } else {
                    "已关闭 10-bit HDR"
                };
                if enable && next.preferred_codec == VideoCodecKind::H264 {
                    next.preferred_codec = VideoCodecKind::Hevc;
                    note = "已开启 10-bit HDR，编码器已自动切换为 HEVC";
                }
                next.quality_preset = QualityPreset::Custom;
                view.apply_profile_with_note(next, note, cx);
            }),
        ))
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "码率档位"))
        .child(bitrate_row)
}

/// 渲染帧率分段选择胶囊按钮。
fn fps_pill(
    id: &'static str,
    label: &'static str,
    fps: u16,
    current_fps: u16,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    compact_pill(
        id,
        label,
        current_fps == fps,
        theme,
        cx.listener(move |view, _, _, cx| {
            let mut next = view.snapshot.profile.clone();
            next.target_fps = fps;
            next.quality_preset = QualityPreset::Custom;
            view.apply_profile(next, cx);
        }),
    )
}

/// 渲染分辨率分段选择胶囊按钮，虚拟屏档位在远端不支持时自动灰显并附原因提示。
fn res_pill(
    id: &'static str,
    label: &'static str,
    preset: ResolutionPreset,
    current: ResolutionPreset,
    disabled_reason: Option<String>,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    if let Some(reason) = disabled_reason {
        let tip = SharedString::from(reason);
        return div()
            .id(id)
            .flex_1()
            .h(px(26.0))
            .rounded(px(5.0))
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .opacity(0.45)
            .cursor_not_allowed()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(11.5))
            .text_color(theme.subtle)
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .child(label)
            .into_any_element();
    }
    compact_pill(
        id,
        label,
        current == preset,
        theme,
        cx.listener(move |view, _, _, cx| {
            view.apply_resolution_preset(preset, cx);
        }),
    )
}

/// 渲染视频编码器分段选择胶囊按钮；切回 H.264 时同步关闭 4:4:4 与 10-bit HDR 并给出明确提示。
fn codec_pill(
    id: &'static str,
    label: &'static str,
    codec: VideoCodecKind,
    current: VideoCodecKind,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    compact_pill(
        id,
        label,
        current == codec,
        theme,
        cx.listener(move |view, _, _, cx| {
            let mut next = view.snapshot.profile.clone();
            next.preferred_codec = codec;
            let mut note = "串流配置已热切换生效";
            if codec == VideoCodecKind::H264 {
                let downgraded = next.chroma == ChromaSubsampling::Yuv444
                    || next.color_depth == ColorDepth::Bit10;
                next.chroma = ChromaSubsampling::Yuv420;
                next.color_depth = ColorDepth::Bit8;
                if downgraded {
                    note = "已切换为 H.264，真彩 4:4:4 与 10-bit HDR 已自动关闭";
                }
            }
            next.quality_preset = QualityPreset::Custom;
            view.apply_profile_with_note(next, note, cx);
        }),
    )
}

/// 渲染带右侧 `Switch` 控件的画质特性开关行，使开启/关闭双态一目了然。
fn quality_switch_row(
    id: &'static str,
    label: &'static str,
    checked: bool,
    theme: ThemeTokens,
    on_toggle: impl Fn(&bool, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .h(px(32.0))
        .px(px(8.0))
        .rounded(px(6.0))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .hover(move |style| style.bg(theme.hover))
        .child(
            div()
                .text_size(theme.text_sm)
                .text_color(theme.foreground)
                .child(label),
        )
        .child(
            Switch::new(SharedString::from(id))
                .checked(checked)
                .on_click(on_toggle),
        )
        .into_any_element()
}

/// 渲染码率档位分段选择胶囊按钮。
fn bitrate_pill(
    id: &'static str,
    label: &'static str,
    max_kbps: u32,
    selected: bool,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    compact_pill(
        id,
        label,
        selected,
        theme,
        cx.listener(move |view, _, _, cx| {
            let mut next = view.snapshot.profile.clone();
            next.max_bitrate_kbps = max_kbps;
            next.min_bitrate_kbps = (max_kbps / 6).max(1_000);
            next.quality_preset = if label == "自动" {
                QualityPreset::Balanced
            } else {
                QualityPreset::Custom
            };
            view.apply_profile(next, cx);
        }),
    )
}

/// 渲染画质子菜单内紧凑分段选项按钮，兼顾高密度可读性与清晰选中态。
fn compact_pill(
    id: &'static str,
    label: &'static str,
    selected: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .flex_1()
        .h(px(26.0))
        .rounded(px(5.0))
        .border_1()
        .border_color(if selected { theme.accent } else { theme.border })
        .bg(if selected {
            theme.selected
        } else {
            theme.background
        })
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(px(11.5))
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
