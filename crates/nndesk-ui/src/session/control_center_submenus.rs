//! 控制中心左侧二级级联子菜单面板：去商业化实用分层，覆盖显示器/超级屏、画质、窗口、声音、安全、外设、工具与更多。
//!
//! 全部能力敏感选项按 `remote_capabilities` 动态启用/置灰并附可读中文原因；
//! 快捷键提示按本机平台自适应展示 `⌃⌥` 或 `Ctrl+Alt`；超级屏使用真实本机显示器规格。
//!
//! @author kongweiguang

use gpui_kit::{AnyElement, Context, SharedString, prelude::*, px};
use nndesk_application::{IdrReason, RemotePowerAction, ports::media::VirtualDisplaySpec};
use nndesk_domain::{AccessMode, CursorMode};

use crate::{
    session::{
        RemoteSessionView, ResolutionPreset,
        capabilities::SessionFeature,
        control_center::ControlCenterEntry,
        control_center_quality::render_quality_submenu,
        input_bridge::{LocalShortcutAction, format_local_shortcut},
        topbar::display_tab_label,
        video_canvas::ScaleMode,
    },
    theme::{
        ThemeTokens,
        ui_popup::{
            popup_divider, popup_surface, submenu_group_title, submenu_option_row,
            submenu_option_row_disabled,
        },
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
            let hud_label = format!(
                "性能监控浮窗 ({})",
                format_local_shortcut(LocalShortcutAction::ToggleTelemetryHud)
            );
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
                .child(popup_divider(theme))
                .child(
                    submenu_option_row("sub-win-hud", theme, hud_label, view.hud_visible, false)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.toggle_telemetry_hud(cx);
                        })),
                );
        }
        ControlCenterEntry::Audio => {
            let audio_cap = view.feature_capability(SessionFeature::SystemAudio);
            let host_mute_cap = view.feature_capability(SessionFeature::HostMute);
            let mute_label = if view.control_ack.pending_host_mute.is_some() {
                "被控端静音（确认中…）"
            } else {
                "被控端静音"
            };
            panel = panel.child(submenu_group_title(theme, "音频控制"));
            panel = if audio_cap.enabled {
                panel.child(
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
                        let note = if next.audio_enabled {
                            "已开启远端声音"
                        } else {
                            "已静音远端声音"
                        };
                        view.apply_profile_with_note(next, note, cx);
                    })),
                )
            } else {
                panel.child(submenu_option_row_disabled(
                    "sub-audio-opus",
                    theme,
                    "远端声音",
                    audio_cap
                        .disabled_reason
                        .unwrap_or_else(|| "远端未就绪音频采集".to_owned()),
                ))
            };
            panel = if host_mute_cap.enabled {
                panel.child(
                    submenu_option_row(
                        "sub-audio-host-mute",
                        theme,
                        mute_label,
                        view.control_ack.host_muted,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.toggle_host_muted(cx);
                    })),
                )
            } else {
                panel.child(submenu_option_row_disabled(
                    "sub-audio-host-mute",
                    theme,
                    "被控端静音",
                    host_mute_cap
                        .disabled_reason
                        .unwrap_or_else(|| "远端不支持静音外放".to_owned()),
                ))
            };
        }
        ControlCenterEntry::Security => {
            let privacy_cap = view.feature_capability(SessionFeature::PrivacyScreen);
            let lock_cap = view.feature_capability(SessionFeature::LockRemoteInput);
            let cad_cap = view.feature_capability(SessionFeature::CtrlAltDel);
            let privacy_label = if view.control_ack.pending_privacy_screen.is_some() {
                "隐私防窥黑屏（确认中…）"
            } else {
                "隐私防窥黑屏"
            };
            let lock_label = if view.control_ack.pending_remote_input_lock.is_some() {
                "锁定远端键鼠（确认中…）"
            } else {
                "锁定远端键鼠"
            };
            let cad_label = format!(
                "发送 Ctrl+Alt+Del ({})",
                format_local_shortcut(LocalShortcutAction::SendCtrlAltDel)
            );

            panel = panel.child(submenu_group_title(theme, "隐私与安全控制"));
            panel = if privacy_cap.enabled {
                panel.child(
                    submenu_option_row(
                        "sub-sec-privacy",
                        theme,
                        privacy_label,
                        view.control_ack.privacy_screen_enabled,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.toggle_privacy_screen(cx);
                    })),
                )
            } else {
                panel.child(submenu_option_row_disabled(
                    "sub-sec-privacy",
                    theme,
                    "隐私防窥黑屏",
                    privacy_cap
                        .disabled_reason
                        .unwrap_or_else(|| "远端不支持隐私防窥黑屏".to_owned()),
                ))
            };
            panel = if lock_cap.enabled {
                panel.child(
                    submenu_option_row(
                        "sub-sec-lock-input",
                        theme,
                        lock_label,
                        view.control_ack.remote_input_locked,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.toggle_lock_remote_input(cx);
                    })),
                )
            } else {
                panel.child(submenu_option_row_disabled(
                    "sub-sec-lock-input",
                    theme,
                    "锁定远端键鼠",
                    lock_cap
                        .disabled_reason
                        .unwrap_or_else(|| "远端不支持锁定键鼠".to_owned()),
                ))
            };
            panel = panel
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
                .child(popup_divider(theme));
            panel = if cad_cap.enabled {
                panel.child(
                    submenu_option_row("sub-sec-cad", theme, cad_label, false, false).on_click(
                        cx.listener(|view, _, _, cx| {
                            view.send_ctrl_alt_del(cx);
                        }),
                    ),
                )
            } else {
                panel.child(submenu_option_row_disabled(
                    "sub-sec-cad",
                    theme,
                    "发送 Ctrl+Alt+Del",
                    cad_cap
                        .disabled_reason
                        .unwrap_or_else(|| "远端不支持 Ctrl+Alt+Del".to_owned()),
                ))
            };
        }
        ControlCenterEntry::Peripherals => {
            let clip_cap = view.feature_capability(SessionFeature::Clipboard);
            let game_label = format!(
                "游戏相对锁鼠 ({})",
                format_local_shortcut(LocalShortcutAction::ToggleCursorMode)
            );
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
                        game_label,
                        profile.cursor_mode == CursorMode::GameRelativeLocked,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        let mut next = view.snapshot.profile.clone();
                        next.cursor_mode = CursorMode::GameRelativeLocked;
                        view.apply_profile(next, cx);
                    })),
                )
                .child(popup_divider(theme));
            panel = if clip_cap.enabled {
                panel.child(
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
            } else {
                panel.child(submenu_option_row_disabled(
                    "sub-periph-clip",
                    theme,
                    "双向剪贴板同步",
                    clip_cap
                        .disabled_reason
                        .unwrap_or_else(|| "远端未启用剪贴板同步".to_owned()),
                ))
            };
            panel = panel.child(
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
                                Err(err) => view.show_error_banner(err, cx),
                            }
                        }),
                    ),
                )
                .child(
                    submenu_option_row("sub-tool-port", theme, "端口映射", false, false).on_click(
                        cx.listener(|view, _, _, cx| {
                            view.close_control_center(cx);
                            match view.bridge.open_port_forward() {
                                Ok(()) => view.show_banner_note("已打开端口映射抽屉", cx),
                                Err(err) => view.show_error_banner(err, cx),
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
                                Err(err) => view.show_error_banner(err, cx),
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
                                Err(err) => view.show_error_banner(err, cx),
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
                            view.sync_local_cursor_visibility();
                            cx.notify();
                        })),
                )
                .child(
                    submenu_option_row("sub-more-shutdown", theme, "关闭远端设备…", false, true)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.close_control_center(cx);
                            view.release_input_guard(cx);
                            view.pending_power_confirm = Some(RemotePowerAction::Shutdown);
                            view.sync_local_cursor_visibility();
                            cx.notify();
                        })),
                )
                .child(
                    submenu_option_row("sub-more-diag", theme, "导出诊断日志", false, false)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.close_control_center(cx);
                            match view.bridge.export_diagnostics() {
                                Ok(msg) => view.show_banner_note(msg, cx),
                                Err(err) => view.show_error_banner(err, cx),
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

/// 渲染`显示器 / 超级屏`子菜单：包含全部物理显示器切换与真实本机分辨率匹配的虚拟屏（受平台能力门控）。
fn render_display_submenu(
    mut panel: gpui_kit::Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> gpui_kit::Div {
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let has_virtual = view.snapshot.displays.iter().any(|d| d.is_virtual);
    let vd_cap = view.feature_capability(SessionFeature::VirtualDisplay);
    let local_spec = view.local_display_spec;
    let match_local_label = format!(
        "匹配本机 ({}×{}@{}Hz)",
        local_spec.width, local_spec.height, local_spec.refresh_hz
    );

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

    panel = panel.child(submenu_group_title(theme, "超级屏虚拟显示器"));
    if vd_cap.enabled {
        panel
            .child(
                submenu_option_row("sub-vd-match", theme, match_local_label, has_virtual, false)
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.request_virtual_display(local_spec, None, cx);
                    })),
            )
            .child(
                submenu_option_row("sub-vd-4k", theme, "3840×2160 · 120Hz", false, false).on_click(
                    cx.listener(|view, _, _, cx| {
                        view.request_virtual_display(
                            VirtualDisplaySpec {
                                width: 3840,
                                height: 2160,
                                refresh_hz: 120,
                                make_primary: true,
                            },
                            Some(ResolutionPreset::P2160),
                            cx,
                        );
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
    } else {
        let reason = vd_cap
            .disabled_reason
            .unwrap_or_else(|| "远端不支持虚拟超级屏".to_owned());
        panel
            .child(submenu_option_row_disabled(
                "sub-vd-match",
                theme,
                match_local_label,
                reason.clone(),
            ))
            .child(submenu_option_row_disabled(
                "sub-vd-4k",
                theme,
                "3840×2160 · 120Hz",
                reason.clone(),
            ))
            .child(submenu_option_row_disabled(
                "sub-vd-physical",
                theme,
                "仅使用物理显示器",
                reason,
            ))
    }
}
