//! 控制中心左侧二级级联子菜单面板（宽 `236px`），覆盖超级屏、画质、窗口、声音、安全、外设、工具与更多。
//!
//! @author kongweiguang

use gpui_kit::{AnyElement, Context, prelude::*, px};
use nndesk_application::{IdrReason, RemotePowerAction, ports::media::VirtualDisplaySpec};
use nndesk_domain::{
    ChromaSubsampling, ColorDepth, CursorMode, QualityPreset, StreamProfile, VideoCodecKind,
};

use crate::{
    session::{RemoteSessionView, control_center::ControlCenterEntry, video_canvas::ScaleMode},
    theme::{
        ThemeTokens,
        ui_popup::{popup_divider, popup_surface, submenu_group_title, submenu_option_row},
    },
};

/// 根据选中的主菜单条目渲染对应的左侧二级级联子菜单。
pub fn render_submenu(
    view: &RemoteSessionView,
    entry: ControlCenterEntry,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let mut panel = popup_surface(theme, theme.metrics.cc_submenu_width).p(px(8.0));
    let profile = &view.snapshot.profile;

    match entry {
        ControlCenterEntry::VirtualDisplay => {
            let has_virtual = view.snapshot.displays.iter().any(|d| d.is_virtual);
            panel = panel
                .child(submenu_group_title(theme, "虚拟显示器与分辨率匹配"))
                .child(
                    submenu_option_row(
                        "sub-vd-match",
                        theme,
                        "匹配本机分辨率 (2560×1440)",
                        has_virtual,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.request_virtual_display(
                            VirtualDisplaySpec {
                                width: 2560,
                                height: 1440,
                                refresh_hz: 144,
                                make_primary: true,
                            },
                            cx,
                        );
                    })),
                )
                .child(
                    submenu_option_row("sub-vd-4k", theme, "3840×2160 · 120Hz", false, false)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.request_virtual_display(
                                VirtualDisplaySpec {
                                    width: 3840,
                                    height: 2160,
                                    refresh_hz: 120,
                                    make_primary: true,
                                },
                                cx,
                            );
                        })),
                )
                .child(
                    submenu_option_row(
                        "sub-vd-physical",
                        theme,
                        "仅使用物理显示器",
                        !has_virtual,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.restore_physical_displays(cx);
                    })),
                );
        }
        ControlCenterEntry::Quality => {
            panel = panel
                .child(submenu_group_title(theme, "画质预设与帧率"))
                .child(
                    submenu_option_row(
                        "sub-q-hdr",
                        theme,
                        "原画（120Hz · 10-bit HDR）",
                        profile.quality_preset == QualityPreset::UltraHdr,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.apply_profile(StreamProfile::ultra_hdr(), cx);
                    })),
                )
                .child(
                    submenu_option_row(
                        "sub-q-office",
                        theme,
                        "真彩办公（4:4:4 文字锐利）",
                        profile.chroma == ChromaSubsampling::Yuv444,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.apply_profile(StreamProfile::office_true_color(), cx);
                    })),
                )
                .child(
                    submenu_option_row(
                        "sub-q-balanced",
                        theme,
                        "高清（60Hz · 均衡）",
                        profile.quality_preset == QualityPreset::Balanced,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.apply_profile(StreamProfile::balanced(), cx);
                    })),
                )
                .child(
                    submenu_option_row(
                        "sub-q-game",
                        theme,
                        "极速高刷（144Hz · 低延迟）",
                        profile.quality_preset == QualityPreset::LowLatencyGame,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.apply_profile(StreamProfile::high_refresh_game(), cx);
                    })),
                )
                .child(popup_divider(theme))
                .child(submenu_group_title(theme, "编码器热切换"))
                .child(codec_option(
                    "sub-codec-hevc",
                    "HEVC（硬件优先）",
                    VideoCodecKind::Hevc,
                    profile,
                    theme,
                    cx,
                ))
                .child(codec_option(
                    "sub-codec-av1",
                    "AV1（硬件优先）",
                    VideoCodecKind::Av1,
                    profile,
                    theme,
                    cx,
                ))
                .child(codec_option(
                    "sub-codec-h264",
                    "H.264（极速兼容）",
                    VideoCodecKind::H264,
                    profile,
                    theme,
                    cx,
                ));
        }
        ControlCenterEntry::Window => {
            panel = panel
                .child(submenu_group_title(theme, "缩放与浮窗"))
                .child(
                    submenu_option_row(
                        "sub-win-fit",
                        theme,
                        "自适应缩放",
                        view.scale_mode == ScaleMode::Fit,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.set_scale_mode(ScaleMode::Fit, cx);
                    })),
                )
                .child(
                    submenu_option_row(
                        "sub-win-native",
                        theme,
                        "1:1 原始尺寸",
                        view.scale_mode == ScaleMode::NativeOneToOne,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.set_scale_mode(ScaleMode::NativeOneToOne, cx);
                    })),
                )
                .child(
                    submenu_option_row("sub-win-top", theme, "窗口置顶", view.always_on_top, false)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.toggle_always_on_top(cx);
                        })),
                )
                .child(popup_divider(theme))
                .child(
                    submenu_option_row(
                        "sub-win-hud",
                        theme,
                        "性能监控浮窗 (HUD)",
                        view.hud_visible,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.toggle_telemetry_hud(cx);
                    })),
                );
        }
        ControlCenterEntry::Audio => {
            panel = panel
                .child(submenu_group_title(theme, "声音与静音"))
                .child(
                    submenu_option_row(
                        "sub-audio-opus",
                        theme,
                        "远端音频（Opus）",
                        profile.audio_enabled,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        let mut next = view.snapshot.profile.clone();
                        next.audio_enabled = !next.audio_enabled;
                        view.apply_profile(next, cx);
                    })),
                )
                .child(
                    submenu_option_row(
                        "sub-audio-host-mute",
                        theme,
                        "被控端静音",
                        view.host_muted,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.toggle_host_muted(cx);
                    })),
                );
        }
        ControlCenterEntry::Security => {
            panel = panel
                .child(submenu_group_title(theme, "隐私与安全控制"))
                .child(
                    submenu_option_row(
                        "sub-sec-privacy",
                        theme,
                        "开启隐私防窥黑屏",
                        view.privacy_screen_enabled,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.toggle_privacy_screen(cx);
                    })),
                )
                .child(
                    submenu_option_row(
                        "sub-sec-lock-input",
                        theme,
                        "锁定远端键鼠",
                        view.remote_input_locked,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.toggle_lock_remote_input(cx);
                    })),
                )
                .child(
                    submenu_option_row(
                        "sub-sec-autolock",
                        theme,
                        "断开自动锁屏",
                        view.lock_on_disconnect,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.lock_on_disconnect = !view.lock_on_disconnect;
                        cx.notify();
                    })),
                )
                .child(popup_divider(theme))
                .child(
                    submenu_option_row("sub-sec-cad", theme, "发送 Ctrl+Alt+Del", false, false)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.send_ctrl_alt_del(cx);
                        })),
                );
        }
        ControlCenterEntry::Peripherals => {
            panel = panel
                .child(submenu_group_title(theme, "光标与剪贴板"))
                .child(
                    submenu_option_row(
                        "sub-periph-desktop",
                        theme,
                        "桌面模式（本地 0ms 光标）",
                        profile.cursor_mode == CursorMode::DesktopLocal,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        let mut next = view.snapshot.profile.clone();
                        next.cursor_mode = CursorMode::DesktopLocal;
                        view.apply_profile(next, cx);
                    })),
                )
                .child(
                    submenu_option_row(
                        "sub-periph-game",
                        theme,
                        "游戏模式（相对锁鼠）",
                        profile.cursor_mode == CursorMode::GameRelativeLocked,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        let mut next = view.snapshot.profile.clone();
                        next.cursor_mode = CursorMode::GameRelativeLocked;
                        view.apply_profile(next, cx);
                    })),
                )
                .child(popup_divider(theme))
                .child(
                    submenu_option_row(
                        "sub-periph-clip",
                        theme,
                        "双向剪贴板同步",
                        profile.clipboard_sync,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        let mut next = view.snapshot.profile.clone();
                        next.clipboard_sync = !next.clipboard_sync;
                        view.apply_profile(next, cx);
                    })),
                );
        }
        ControlCenterEntry::Tools => {
            panel = panel
                .child(submenu_group_title(theme, "会话工具"))
                .child(
                    submenu_option_row("sub-tool-files", theme, "文件传输", false, false).on_click(
                        cx.listener(|view, _, _, cx| {
                            view.close_control_center(cx);
                            match view.bridge.open_file_transfer() {
                                Ok(()) => view.show_banner_note("已打开文件传输抽屉", cx),
                                Err(err) => view.show_banner_note(err, cx),
                            }
                        }),
                    ),
                )
                .child(
                    submenu_option_row("sub-tool-shot", theme, "截屏", false, false).on_click(
                        cx.listener(|view, _, _, cx| {
                            view.close_control_center(cx);
                            match view.bridge.capture_screenshot() {
                                Ok(msg) => view.show_banner_note(msg, cx),
                                Err(err) => view.show_banner_note(err, cx),
                            }
                        }),
                    ),
                )
                .child(
                    submenu_option_row("sub-tool-idr", theme, "强制刷新关键帧 (IDR)", false, false)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.close_control_center(cx);
                            match view.bridge.request_idr(IdrReason::ManualRefresh) {
                                Ok(()) => view.show_banner_note("已发送强制关键帧 (IDR) 请求", cx),
                                Err(err) => view.show_banner_note(err, cx),
                            }
                        })),
                )
                .child(
                    submenu_option_row("sub-tool-port", theme, "端口映射", false, false).on_click(
                        cx.listener(|view, _, _, cx| {
                            view.close_control_center(cx);
                            match view.bridge.open_port_forward() {
                                Ok(()) => view.show_banner_note("已打开端口映射面板", cx),
                                Err(err) => view.show_banner_note(err, cx),
                            }
                        }),
                    ),
                );
        }
        ControlCenterEntry::More => {
            panel = panel
                .child(submenu_group_title(theme, "设备维护与诊断"))
                .child(
                    submenu_option_row("sub-more-restart", theme, "重启远端设备…", false, false)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.close_control_center(cx);
                            match view.bridge.send_power_action(RemotePowerAction::Restart) {
                                Ok(()) => view.show_banner_note("已发送远端重启请求", cx),
                                Err(err) => view.show_banner_note(err, cx),
                            }
                        })),
                )
                .child(
                    submenu_option_row("sub-more-diag", theme, "导出诊断日志", false, false)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.close_control_center(cx);
                            match view.bridge.export_diagnostics() {
                                Ok(msg) => view.show_banner_note(msg, cx),
                                Err(err) => view.show_banner_note(err, cx),
                            }
                        })),
                );
        }
        ControlCenterEntry::NextDisplay
        | ControlCenterEntry::Fullscreen
        | ControlCenterEntry::Disconnect => {}
    }

    panel.into_any_element()
}

/// 构造编码器热切换选项行，并在切换至 H.264 时将位深回退至兼容的 8-bit。
fn codec_option(
    id: &'static str,
    label: &'static str,
    codec: VideoCodecKind,
    profile: &StreamProfile,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    submenu_option_row(id, theme, label, profile.preferred_codec == codec, false)
        .on_click(cx.listener(move |view, _, _, cx| {
            let mut next = view.snapshot.profile.clone();
            next.preferred_codec = codec;
            if codec == VideoCodecKind::H264 {
                next.color_depth = ColorDepth::Bit8;
            }
            view.apply_profile(next, cx);
        }))
        .into_any_element()
}
