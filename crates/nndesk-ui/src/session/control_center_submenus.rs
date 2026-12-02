//! 控制中心左侧二级级联子菜单面板：去商业化实用分层，覆盖显示器/超级屏、画质、窗口、声音、安全、外设、工具与更多。
//!
//! `画质` 分段子菜单拆离至 `control_center_quality.rs`，保持单文件简洁高内聚。
//!
//! @author kongweiguang

use gpui_kit::{AnyElement, Context, SharedString, prelude::*, px};
use nndesk_application::{IdrReason, RemotePowerAction, ports::media::VirtualDisplaySpec};
use nndesk_domain::{AccessMode, CursorMode};

use crate::{
    session::{
        RemoteSessionView, control_center::ControlCenterEntry,
        control_center_quality::render_quality_submenu, topbar::display_tab_label,
        video_canvas::ScaleMode,
    },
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
    let width = if entry == ControlCenterEntry::Quality {
        px(268.0)
    } else {
        theme.metrics.cc_submenu_width
    };
    let mut panel = popup_surface(theme, width).p(px(8.0));
    let profile = &view.snapshot.profile;

    match entry {
        ControlCenterEntry::VirtualDisplay => {
            panel = render_display_submenu(panel, view, theme, cx);
        }
        ControlCenterEntry::Quality => {
            panel = render_quality_submenu(panel, view, profile, theme, cx);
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
                        "性能监控浮窗 (Ctrl+Alt+H)",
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
                .child(submenu_group_title(theme, "音频与麦克风"))
                .child(
                    submenu_option_row(
                        "sub-audio-opus",
                        theme,
                        "远端声音",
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
                )
                .child(
                    submenu_option_row(
                        "sub-audio-mic",
                        theme,
                        "麦克风透传",
                        view.mic_passthrough_enabled,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.toggle_mic_passthrough(cx);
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
                        "隐私防窥黑屏",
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
                .child(submenu_group_title(theme, "光标与外设"))
                .child(
                    submenu_option_row(
                        "sub-periph-desktop",
                        theme,
                        "桌面模式（本地光标）",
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
                        "游戏相对锁鼠 (Ctrl+Alt+G)",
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
                )
                .child(
                    submenu_option_row(
                        "sub-periph-syskeys",
                        theme,
                        "捕获系统组合键",
                        view.capture_system_combos,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.toggle_capture_system_combos(cx);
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
                    submenu_option_row("sub-tool-terminal", theme, "远程终端", false, false)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.close_control_center(cx);
                            match view.bridge.open_remote_terminal() {
                                Ok(()) => view.show_banner_note("已打开独立远程终端", cx),
                                Err(err) => view.show_banner_note(err, cx),
                            }
                        })),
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
                    submenu_option_row("sub-tool-idr", theme, "强制刷新画面 (IDR)", false, false)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.close_control_center(cx);
                            match view.bridge.request_idr(IdrReason::ManualRefresh) {
                                Ok(()) => view.show_banner_note("已发送强制关键帧 (IDR) 请求", cx),
                                Err(err) => view.show_banner_note(err, cx),
                            }
                        })),
                );
        }
        ControlCenterEntry::More => {
            let is_view_only = view.snapshot.access_mode == AccessMode::ViewOnly;
            panel = panel
                .child(submenu_group_title(theme, "模式与设备维护"))
                .child(
                    submenu_option_row("sub-more-viewonly", theme, "观看模式", is_view_only, false)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.toggle_view_only_mode(cx);
                        })),
                )
                .child(popup_divider(theme))
                .child(
                    submenu_option_row("sub-more-restart", theme, "重启远端设备…", false, true)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.close_control_center(cx);
                            view.release_input_guard(cx);
                            view.pending_power_confirm = Some(RemotePowerAction::Restart);
                            cx.notify();
                        })),
                )
                .child(
                    submenu_option_row("sub-more-shutdown", theme, "关闭远端设备…", false, true)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.close_control_center(cx);
                            view.release_input_guard(cx);
                            view.pending_power_confirm = Some(RemotePowerAction::Shutdown);
                            cx.notify();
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

/// 渲染`显示器 / 超级屏`子菜单：包含全部物理显示器切换与虚拟屏分辨率匹配。
fn render_display_submenu(
    mut panel: gpui_kit::Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> gpui_kit::Div {
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let has_virtual = view.snapshot.displays.iter().any(|d| d.is_virtual);

    if !view.snapshot.displays.is_empty() {
        panel = panel.child(submenu_group_title(theme, "切换显示器"));
        for display in &view.snapshot.displays {
            let display_id = display.id;
            let label = format!(
                "{}（{}×{}）",
                display_tab_label(display),
                display.width,
                display.height
            );
            let stable_id = SharedString::from(format!("sub-disp-{display_id}"));
            panel = panel.child(
                submenu_option_row(stable_id, theme, label, display_id == active_id, false)
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.select_display(display_id, cx);
                        view.close_control_center(cx);
                    })),
            );
        }
        panel = panel.child(popup_divider(theme));
    }

    panel
        .child(submenu_group_title(theme, "超级屏虚拟显示器"))
        .child(
            submenu_option_row(
                "sub-vd-match",
                theme,
                "匹配本机分辨率 (2K@144Hz)",
                has_virtual,
                false,
            )
            .on_click(cx.listener(|view, _, _, cx| {
                if view.request_virtual_display(
                    VirtualDisplaySpec {
                        width: 2560,
                        height: 1440,
                        refresh_hz: 144,
                        make_primary: true,
                    },
                    cx,
                ) {
                    view.resolution_preset = crate::session::ResolutionPreset::P1440;
                }
            })),
        )
        .child(
            submenu_option_row("sub-vd-4k", theme, "3840×2160 · 120Hz", false, false).on_click(
                cx.listener(|view, _, _, cx| {
                    if view.request_virtual_display(
                        VirtualDisplaySpec {
                            width: 3840,
                            height: 2160,
                            refresh_hz: 120,
                            make_primary: true,
                        },
                        cx,
                    ) {
                        view.resolution_preset = crate::session::ResolutionPreset::P2160;
                    }
                }),
            ),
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
        )
}
