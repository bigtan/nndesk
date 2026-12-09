//! 远程会话控制中心与安全回执专项回归测试：
//! 覆盖 8 秒 Ack 超时清理、连点防反转、全量 `SystemControlKind` 分支、`BitrateChoice` 自动高亮保活、
//! 自适应当前窗口分辨率防抖计算与新平台能力矩阵门控。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::{HostPlatformCapabilities, SystemControlKind};
use nndesk_domain::{
    ChromaSubsampling, ColorDepth, DeviceOs, PrivacyScreenMode, QualityPreset, StreamProfile,
};
use nndesk_ui::{
    BannerTone, InputBridge, SessionFeature, SystemControlAck, SystemControlAckTracker,
    evaluate_feature_capability,
    session::{
        BitrateChoice,
        capabilities::{SYSTEM_CONTROL_ACK_TIMEOUT, compute_adaptive_resolution_target},
    },
};

#[test]
fn ack_tracker_expires_stale_pending_after_eight_seconds_without_inverting_state() {
    assert_eq!(SYSTEM_CONTROL_ACK_TIMEOUT, Duration::from_secs(8));

    let mut tracker = SystemControlAckTracker::default();
    assert!(tracker.restore_host_audio);
    assert!(tracker.hardware_codec_enabled);
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);
    assert!(!tracker.has_any_pending());

    let t0 = Instant::now();
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::BlackoutCurtain, t0);
    let _ = tracker.begin_host_mute_at(true, t0);
    let _ = tracker.begin_mic_passthrough_at(true, t0);
    let _ = tracker.begin_hardware_codec_at(false, t0);
    tracker.begin_display_mode_at(t0);
    tracker.begin_display_scale_at(t0);
    assert!(tracker.has_any_pending());

    // 7 秒内绝不提前清理，且已提交状态保持原值不被乐观翻转
    let before_timeout = tracker.expire_stale_pending(t0 + Duration::from_secs(7));
    assert!(before_timeout.is_empty());
    assert!(tracker.pending_privacy_screen.is_some());
    assert!(tracker.pending_host_mute.is_some());
    assert!(tracker.pending_mic_passthrough.is_some());
    assert!(!tracker.privacy_screen_enabled);
    assert!(!tracker.host_muted);
    assert!(!tracker.mic_passthrough_enabled);
    assert!(tracker.hardware_codec_enabled);

    // 到达 8 秒超时：全部挂起态自动清空并返回 Error 告警，绝不永久停留在「正在等待被控端确认…」
    let expired = tracker.expire_stale_pending(t0 + Duration::from_secs(8));
    assert_eq!(expired.len(), 6);
    assert!(expired.iter().all(|o| o.tone == BannerTone::Error));
    assert!(expired.iter().all(|o| o.message.contains("超时")));
    assert!(!tracker.has_any_pending());
    assert!(!tracker.privacy_screen_enabled);
    assert!(!tracker.host_muted);
    assert!(!tracker.mic_passthrough_enabled);
    assert!(tracker.hardware_codec_enabled);
}

#[test]
fn ack_tracker_commits_all_extended_control_kinds_and_prevents_in_flight_inversion() {
    let mut tracker = SystemControlAckTracker::default();
    let t0 = Instant::now();

    // 1. 隐私防窥三态（BlackoutCurtain -> MonitorPowerOff -> Off）
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::BlackoutCurtain, t0);
    // 挂起态存在时，UI 与 actions 层据此屏蔽重复点击，确保目标态不会在等待期间被连点反转
    assert_eq!(
        tracker.pending_privacy_screen.map(|op| op.target),
        Some(PrivacyScreenMode::BlackoutCurtain)
    );
    let ok_curtain = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        accepted: true,
        detail: None,
    });
    assert_eq!(ok_curtain.tone, BannerTone::Success);
    assert!(tracker.privacy_screen_enabled);
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::BlackoutCurtain);
    assert!(tracker.pending_privacy_screen.is_none());

    // 2. 切换至 MonitorPowerOff 失败时原状态保持不变
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::MonitorPowerOff, t0);
    let fail_power = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        accepted: false,
        detail: Some("显示器不支持 DDC/CI 关闭".to_owned()),
    });
    assert_eq!(fail_power.tone, BannerTone::Error);
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::BlackoutCurtain);
    assert!(tracker.pending_privacy_screen.is_none());

    // 3. MicPassthrough 成功与失败回执
    let _ = tracker.begin_mic_passthrough_at(true, t0);
    let ok_mic = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::MicPassthrough,
        accepted: true,
        detail: None,
    });
    assert_eq!(ok_mic.tone, BannerTone::Success);
    assert!(tracker.mic_passthrough_enabled);

    // 4. HardwareCodec / DisplayMode / DisplayScale / LaunchApp 全部无遗漏处理
    let _ = tracker.begin_hardware_codec_at(false, t0);
    let ok_hw = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::HardwareCodec,
        accepted: true,
        detail: None,
    });
    assert_eq!(ok_hw.tone, BannerTone::Success);
    assert!(!tracker.hardware_codec_enabled);

    tracker.begin_display_mode_at(t0);
    let ok_mode = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::DisplayMode,
        accepted: true,
        detail: Some("已切换至 1920×1080 @ 60Hz".to_owned()),
    });
    assert_eq!(ok_mode.tone, BannerTone::Success);
    assert!(tracker.pending_display_mode.is_none());

    tracker.begin_display_scale_at(t0);
    let err_scale = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::DisplayScale,
        accepted: false,
        detail: Some("Wayland 暂不支持动态缩放".to_owned()),
    });
    assert_eq!(err_scale.tone, BannerTone::Error);
    assert!(tracker.pending_display_scale.is_none());

    let ok_launch = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::LaunchApp,
        accepted: true,
        detail: None,
    });
    assert_eq!(ok_launch.tone, BannerTone::Success);
}

#[test]
fn bitrate_choice_auto_highlight_survives_fps_and_chroma_changes_and_custom_clamps() {
    let mut choice = BitrateChoice::default();
    assert!(choice.is_auto());
    assert_eq!(choice.max_bitrate_kbps(), 45_000);

    // 模拟在自动码率下调整帧率与开启真彩 4:4:4 / 10-bit HDR：显式 BitrateChoice 保持 Auto 高亮不变
    let mut profile = StreamProfile::balanced();
    choice.apply_to_profile(&mut profile);
    assert_eq!(profile.quality_preset, QualityPreset::Balanced);

    profile.target_fps = 144;
    profile.chroma = ChromaSubsampling::Yuv444;
    profile.color_depth = ColorDepth::Bit10;
    profile.quality_preset = QualityPreset::Custom;
    assert!(
        choice.is_auto(),
        "切换帧率或 4:4:4 绝不能破坏「自动」码率高亮"
    );

    // 预设档位：原画 30M / 超清 14M / 高清 8M
    let preset_30m = BitrateChoice::Preset(BitrateChoice::ORIGINAL_KBPS);
    preset_30m.apply_to_profile(&mut profile);
    assert_eq!(profile.max_bitrate_kbps, 30_000);
    assert!(!preset_30m.is_auto());

    // 自定义码率步进与 1M..=500M 钳制
    choice = BitrateChoice::Custom(1_000).step_custom(-10);
    assert_eq!(choice, BitrateChoice::Custom(1_000));
    choice = BitrateChoice::Custom(496_000).step_custom(10);
    assert_eq!(choice, BitrateChoice::Custom(500_000));
    assert_eq!(choice.display_mbps(), 500);
}

#[test]
fn adaptive_window_resolution_target_clamps_even_min_size_and_hysteresis() {
    // 1.5x DPI 换算并向下取偶数，最小保底 640×480
    assert_eq!(
        compute_adaptive_resolution_target(1281.0, 721.0, 1.5, None),
        Some((1922, 1082))
    );
    assert_eq!(
        compute_adaptive_resolution_target(300.0, 200.0, 1.0, None),
        Some((640, 480))
    );
    // 宽高变化均小于 16px 时忽略抖动
    assert_eq!(
        compute_adaptive_resolution_target(1285.0, 725.0, 1.0, Some((1280, 720))),
        None
    );
    // 变化 >= 16px 时触发新分辨率同步
    assert_eq!(
        compute_adaptive_resolution_target(1300.0, 720.0, 1.0, Some((1280, 720))),
        Some((1300, 720))
    );
    // 非法输入安全返回 None
    assert_eq!(
        compute_adaptive_resolution_target(f32::NAN, 720.0, 1.0, None),
        None
    );
}

#[test]
fn new_platform_capabilities_and_input_capture_forwarding_work() {
    let caps = HostPlatformCapabilities {
        supports_privacy_screen: true,
        supports_lock_input: true,
        supports_host_mute: true,
        supports_virtual_display: true,
        supports_ctrl_alt_del: true,
        supports_system_audio: true,
        supports_clipboard: true,
        supports_mic_passthrough: false,
        supports_voice_intercom: true,
        supports_display_mode_switch: false,
        supports_display_scale_switch: false,
        supports_quick_launch: false,
        supports_remote_terminal: false,
        missing_permissions: Vec::new(),
    };

    assert!(
        !evaluate_feature_capability(
            SessionFeature::MicPassthrough,
            Some(DeviceOs::Windows),
            Some(&caps)
        )
        .enabled
    );
    assert!(
        !evaluate_feature_capability(
            SessionFeature::DisplayModeSwitch,
            Some(DeviceOs::Linux),
            Some(&caps)
        )
        .enabled
    );
    assert!(
        !evaluate_feature_capability(
            SessionFeature::DisplayScaleSwitch,
            Some(DeviceOs::MacOs),
            Some(&caps)
        )
        .enabled
    );

    let mut bridge = InputBridge::with_local_os(DeviceOs::Windows);
    assert!(!bridge.should_forward_system_shortcuts());
    bridge.set_capturing(true);
    assert!(bridge.should_forward_system_shortcuts());
}

#[test]
fn ack_tracker_reset_for_new_session_clears_committed_and_pending_states() {
    let mut tracker = SystemControlAckTracker::default();
    let t0 = Instant::now();

    // 先将全部主机作用域开关提交为非默认值，并挂起多个在途请求
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::MonitorPowerOff, t0);
    let _ = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        accepted: true,
        detail: None,
    });
    let _ = tracker.begin_host_mute_at(true, t0);
    let _ = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::MuteHostAudio,
        accepted: true,
        detail: None,
    });
    let _ = tracker.begin_lock_remote_input_at(true, t0);
    let _ = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::LockRemoteInput,
        accepted: true,
        detail: None,
    });
    let _ = tracker.begin_mic_passthrough_at(true, t0);
    let _ = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::MicPassthrough,
        accepted: true,
        detail: None,
    });
    let _ = tracker.begin_hardware_codec_at(false, t0);
    let _ = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::HardwareCodec,
        accepted: true,
        detail: None,
    });
    tracker.restore_host_audio = false;

    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::Off, t0);
    let _ = tracker.begin_host_mute_at(false, t0);
    tracker.begin_virtual_display_at(t0);
    tracker.begin_restore_displays_at(t0);
    tracker.begin_display_mode_at(t0);
    tracker.begin_display_scale_at(t0);
    assert!(tracker.has_any_pending());
    assert!(tracker.privacy_screen_enabled);
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::MonitorPowerOff);
    assert!(tracker.host_muted);
    assert!(tracker.remote_input_locked);
    assert!(tracker.mic_passthrough_enabled);
    assert!(!tracker.hardware_codec_enabled);
    assert!(!tracker.restore_host_audio);

    // 模拟重连新会话代次：所有主机作用域已提交开关与全部挂起操作必须归位
    tracker.reset_for_new_session();

    assert!(!tracker.has_any_pending());
    assert!(!tracker.privacy_screen_enabled);
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);
    assert!(!tracker.host_muted);
    assert!(!tracker.remote_input_locked);
    assert!(!tracker.mic_passthrough_enabled);
    assert!(tracker.hardware_codec_enabled);
    assert!(tracker.restore_host_audio);
}

/// 回归测试：`VideoFrameStore::push_decoded_frame_owned` 直接接管紧致 BGRA 帧零拷贝构造 `RenderImage`，
/// 并保留完整像素数据供按需截屏通过 `as_bytes(0)` 读取。
#[test]
fn video_frame_store_push_owned_zero_copy_preserves_bgra_pixels_for_screenshot() {
    use nndesk_application::ports::media::{DecodedFrame, PixelFormat};
    use nndesk_ui::VideoFrameStore;

    let mut store = VideoFrameStore::default();
    let pixels = vec![
        10u8, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
    ];
    let frame = DecodedFrame {
        frame_seq: 7,
        capture_timestamp_us: 100_000,
        decode_time_us: 500,
        width: 2,
        height: 2,
        stride: 8,
        pixel_format: PixelFormat::Bgra8,
        data: pixels.clone(),
    };
    let rendered = store
        .push_decoded_frame_owned(frame)
        .expect("owned push must succeed");
    assert_eq!(store.resolution(), (2, 2));
    assert_eq!(store.last_frame_seq(), 7);
    assert_eq!(rendered.as_bytes(0), Some(pixels.as_slice()));
}

/// 回归测试（B1 + B2）：
/// 1. `VirtualDisplay` 二级子菜单宽度扩至 `288px`，容纳 `显示屏 1 (PHL 279P1)（3840 × 2160）` + `✓` 不截断；
/// 2. 二/三级面板最大高度收敛在 36px 顶栏下方安全区，`OtherResolutions` 封顶 `440px` 且对齐 `sub_top`，
///    经 `snap_to_window_with_margin(8.0)` 贴边修正后顶部 `y` 仍恒 `>= top_offset_px > 36.0`，绝不遮挡顶栏页签。
#[test]
fn control_center_cascade_geometry_keeps_flyout_below_topbar_and_widens_display_submenu() {
    use nndesk_ui::{
        ThemeTokens,
        gpui_kit::px,
        session::{
            OTHER_RESOLUTIONS_FLYOUT_MAX_HEIGHT_PX, compute_control_center_cascade_geometry,
            control_center::{ControlCenterEntry, ControlCenterFlyout, submenu_top_offset},
            control_center_submenus::submenu_width_for,
        },
    };

    let theme = ThemeTokens::from_dark(true, px(16.0));
    assert_eq!(
        submenu_width_for(ControlCenterEntry::VirtualDisplay, theme),
        px(288.0)
    );
    assert_eq!(
        submenu_width_for(ControlCenterEntry::Peripherals, theme),
        px(264.0)
    );

    let vdisp_offset = f32::from(submenu_top_offset(
        ControlCenterEntry::VirtualDisplay,
        theme,
    ));
    for (vh, top_offset_px) in [
        (340.0_f32, 40.0_f32),
        (720.0, 40.0),
        (800.0, 40.0),
        (1080.0, 40.0),
        (1080.0, 44.0),
        (2160.0, 44.0),
    ] {
        let geom = compute_control_center_cascade_geometry(
            vh,
            top_offset_px,
            vdisp_offset,
            Some(ControlCenterFlyout::OtherResolutions),
        );
        assert!(geom.flyout_max_height_px <= OTHER_RESOLUTIONS_FLYOUT_MAX_HEIGHT_PX);
        assert_eq!(geom.flyout_top_px, geom.submenu_top_px);
        assert!(geom.flyout_top_px >= top_offset_px);

        let snapped_sub_top = geom
            .submenu_top_px
            .min(vh - 8.0 - geom.submenu_max_height_px);
        let snapped_flyout_top = geom.flyout_top_px.min(vh - 8.0 - geom.flyout_max_height_px);
        assert!(
            snapped_sub_top >= top_offset_px && snapped_sub_top > 36.0,
            "submenu overlapped 36px topbar at vh={vh}: y={snapped_sub_top}"
        );
        assert!(
            snapped_flyout_top >= top_offset_px && snapped_flyout_top > 36.0,
            "OtherResolutions overlapped 36px topbar at vh={vh}: y={snapped_flyout_top}"
        );
    }
}

/// 回归测试（B3）：
/// 二级子菜单 4 种模式勾选保持严格互斥，同时三级「其他分辨率」列表在 `!adaptive_window_resolution` 时
/// 对当前生效分辨率（含 `FollowRemote` / `FollowLocalDisplay` 态）单选高亮 `✓`。
#[test]
fn other_resolutions_flyout_marks_active_resolution_while_keeping_level2_modes_exclusive() {
    use nndesk_ui::session::{
        DisplayResolutionMode, is_flyout_resolution_selected, resolve_resolution_menu_selection,
    };

    let follow_remote_sel = resolve_resolution_menu_selection(DisplayResolutionMode::FollowRemote);
    assert!(follow_remote_sel.follow_remote_checked);
    assert!(!follow_remote_sel.follow_local_checked);
    assert!(!follow_remote_sel.adaptive_window_checked);
    assert_eq!(follow_remote_sel.custom_selected, None);

    // 跟随被控端 4K 时：二级级联行不标 Custom 摘要，但三级飞出列表内的 3840×2160 高亮 `✓`
    assert!(is_flyout_resolution_selected(
        follow_remote_sel.custom_selected,
        false,
        (3840, 2160),
        (3840, 2160),
    ));
    assert!(!is_flyout_resolution_selected(
        follow_remote_sel.custom_selected,
        false,
        (3840, 2160),
        (1920, 1080),
    ));

    // 显式切往 1920×1080 在途（快照仍为 3840×2160）时：仅目标 1920×1080 单选高亮，绝不出现双 `✓`
    assert!(is_flyout_resolution_selected(
        Some((1920, 1080)),
        false,
        (3840, 2160),
        (1920, 1080),
    ));
    assert!(!is_flyout_resolution_selected(
        Some((1920, 1080)),
        false,
        (3840, 2160),
        (3840, 2160),
    ));

    // 自适应当前窗口开启时：三级飞出列表内不勾选固定档位
    assert!(!is_flyout_resolution_selected(
        None,
        true,
        (1920, 1080),
        (1920, 1080),
    ));
}

#[test]
fn cascade_geometry_respects_topbar_in_short_viewports_and_positions_horizontally_in_narrow_windows()
 {
    use nndesk_ui::session::{
        compute_control_center_cascade_geometry, compute_control_center_horizontal_positions,
        control_center::ControlCenterFlyout,
    };

    // 极扁视口（vh = 160 / 200 / 230）仍严格约束二级与三级面板不得侵入 36px 顶栏
    for vh in [160.0_f32, 200.0, 230.0] {
        let geom = compute_control_center_cascade_geometry(
            vh,
            40.0,
            60.0,
            Some(ControlCenterFlyout::OtherResolutions),
        );
        let snapped_sub_top = geom
            .submenu_top_px
            .min(vh - 8.0 - geom.submenu_max_height_px);
        let snapped_flyout_top = geom.flyout_top_px.min(vh - 8.0 - geom.flyout_max_height_px);
        assert!(
            snapped_sub_top >= 40.0 && snapped_flyout_top >= 40.0,
            "short viewport vh={vh} overlapped topbar: sub={snapped_sub_top}, flyout={snapped_flyout_top}"
        );
    }

    // 常规 1280px 窗口：三级菜单向左顺序展开，互不重叠
    let (sub_x, flyout_x) =
        compute_control_center_horizontal_positions(1280.0, 1044.0, 224.0, 236.0, 176.0);
    assert!(sub_x + 236.0 <= 1044.0);
    assert!(flyout_x + 176.0 <= sub_x);
    assert!(flyout_x >= 8.0);

    // 520px 极窄小窗：二级与三级面板均留在视口安全边距 [8, vw - w - 8] 内且水平阶梯错位，不会重叠盖死
    let (narrow_sub_x, narrow_flyout_x) =
        compute_control_center_horizontal_positions(520.0, 288.0, 224.0, 236.0, 176.0);
    assert!(narrow_sub_x >= 8.0 && narrow_sub_x + 236.0 <= 520.0 - 8.0);
    assert!(narrow_flyout_x >= 8.0 && narrow_flyout_x + 176.0 <= 520.0 - 8.0);
    assert!((narrow_sub_x - narrow_flyout_x).abs() >= 32.0);
}

/// 回归测试：顶缘 UIPI/UAC 告警横幅仅在 `SessionPhase::Streaming` 展示，绝不与终态 `Failed`/`Closed` 卡片重叠。
#[test]
fn uac_warning_bar_suppressed_outside_streaming_phase() {
    use nndesk_domain::SessionPhase;
    use nndesk_ui::session::should_show_uac_warning_bar_for_phase;

    assert!(should_show_uac_warning_bar_for_phase(
        SessionPhase::Streaming,
        true,
        false
    ));
    assert!(!should_show_uac_warning_bar_for_phase(
        SessionPhase::Streaming,
        true,
        true
    ));
    assert!(!should_show_uac_warning_bar_for_phase(
        SessionPhase::Failed,
        true,
        false
    ));
    assert!(!should_show_uac_warning_bar_for_phase(
        SessionPhase::Closed,
        true,
        false
    ));
    assert!(!should_show_uac_warning_bar_for_phase(
        SessionPhase::Reconnecting { attempt: 1 },
        true,
        false
    ));
}

/// 回归测试：520×340 紧凑小窗模式显式提供一键「还原」按钮并压缩次要元素，防止顶栏右侧动作簇溢出裁切。
#[test]
fn mini_mode_topbar_layout_exposes_restore_and_prevents_520px_overflow() {
    use nndesk_ui::session::compute_topbar_layout_policy;

    let mini = compute_topbar_layout_policy(520.0, true);
    assert!(mini.compact_bar);
    assert!(mini.show_mini_restore_button);
    assert!(!mini.show_elapsed_timer);
    assert!(!mini.show_device_name);
    assert!(!mini.show_security_trigger);
    assert!(mini.show_control_center_label);

    let regular = compute_topbar_layout_policy(1280.0, false);
    assert!(!regular.compact_bar);
    assert!(!regular.show_mini_restore_button);
    assert!(regular.show_elapsed_timer);
    assert!(regular.show_device_name);
    assert!(regular.show_security_trigger);
    assert!(regular.show_control_center_label);
}

/// 回归测试（Finding 3B）：切换小窗模式成功后必须立即关闭控制中心与全部顶栏互斥弹层
///（安全卡片、网络详情、显示器选择器、页签菜单），防止进入 `520×340` 小窗后原打开的弹层遮盖远端画布。
#[test]
fn mini_mode_toggle_clears_control_center_and_topbar_popovers() {
    use nndesk_ui::session::{
        TopbarPopover, close_blocking_popovers_for_mini_mode,
        control_center::{ControlCenterEntry, ControlCenterFlyout, ControlCenterState},
    };

    for popover in [
        TopbarPopover::Security,
        TopbarPopover::DisplayPicker,
        TopbarPopover::NetworkStats,
        TopbarPopover::TabContext(1),
    ] {
        let mut control_center = ControlCenterState::default();
        control_center.open_menu();
        control_center.set_open_submenu(Some(ControlCenterEntry::Window));
        control_center.open_flyout = Some(ControlCenterFlyout::MiniOpacity);
        let mut active_topbar_popover = Some(popover);

        close_blocking_popovers_for_mini_mode(&mut control_center, &mut active_topbar_popover);

        assert!(!control_center.open);
        assert_eq!(control_center.open_submenu, None);
        assert_eq!(control_center.open_flyout, None);
        assert_eq!(active_topbar_popover, None);
    }
}

/// 回归测试：安全状态单一真值模型消除顶栏与弹层状态分裂（macOS/Linux 不误报橙色「需关注」）。
#[test]
fn security_status_is_single_source_of_truth_across_platforms_and_protection_states() {
    use gpui_kit::assets::IconName;
    use nndesk_ui::session::{SecurityStatusLevel, resolve_security_status};

    // Windows 支持防窥但未开启任何防护项 -> 琥珀色 ShieldAlert「建议防护」
    let win_unprotected = resolve_security_status(false, false, false, true);
    assert_eq!(win_unprotected.level, SecurityStatusLevel::Attention);
    assert_eq!(win_unprotected.icon, IconName::ShieldAlert);
    assert_eq!(win_unprotected.badge_label, "建议防护");

    // macOS / Linux 原生不支持防窥且未开启自动锁屏 -> 克制中性 ShieldKeyhole「加密连接」
    let mac_standard = resolve_security_status(false, false, false, false);
    assert_eq!(mac_standard.level, SecurityStatusLevel::Standard);
    assert_eq!(mac_standard.icon, IconName::ShieldKeyhole);
    assert_eq!(mac_standard.badge_label, "加密连接");

    // 任一主动防护项开启（防窥 / 断开自动锁屏 / 锁定远端键鼠）-> 翠绿 ShieldCheck「已防护」
    for (priv_on, lock_disc, lock_in) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let protected = resolve_security_status(priv_on, lock_disc, lock_in, false);
        assert_eq!(protected.level, SecurityStatusLevel::Protected);
        assert_eq!(protected.icon, IconName::ShieldCheck);
        assert_eq!(protected.badge_label, "已防护");
    }
}

/// 回归测试：顶栏信号格语义色与网络详情浮层模型如实反映延迟、丢包、中继、带宽单位、IP、编解码与采集方式。
#[test]
fn network_popover_signal_quality_and_model_format_truthfully() {
    use nndesk_application::StreamNegotiation;
    use nndesk_domain::{TelemetrySnapshot, TransportPathKind, VideoCodecKind};
    use nndesk_ui::session::{
        MetricSeverity, NetworkPopoverInput, NetworkPopoverModel, SignalQualityTone,
        evaluate_signal_quality, format_bandwidth_label, telemetry_hud::FrameDelaySeverity,
    };

    // 1. 连接中态：0 格灰态，动态性能数值一律诚实占位 `--`（绝不误显 `0 ms`/`0 fps`/`0.0%`）
    let connecting = TelemetrySnapshot::default();
    let q_conn = evaluate_signal_quality(&connecting);
    assert_eq!(q_conn.bars, 0);
    assert_eq!(q_conn.tone, SignalQualityTone::Connecting);
    assert_eq!(format_bandwidth_label(0), "0 Kbps");
    assert_eq!(format_bandwidth_label(342), "342 Kbps");
    assert_eq!(format_bandwidth_label(20_900), "20.9 Mbps");
    let conn_model = NetworkPopoverModel::build(NetworkPopoverInput {
        telemetry: &connecting,
        negotiated: None,
        effective_res: (0, 0),
        remote_os: None,
        hardware_codec_enabled: true,
        local_os: DeviceOs::Windows,
        local_arch: "x86_64",
        client_version: "0.1.9",
    });
    assert_eq!(conn_model.rtt_label, "--");
    assert_eq!(conn_model.frame_delay_label, "--");
    assert_eq!(conn_model.frame_delay_severity, FrameDelaySeverity::Normal);
    assert_eq!(conn_model.fps_label, "--");
    assert_eq!(conn_model.bandwidth_label, "--");
    assert_eq!(conn_model.loss_label, "--");
    assert_eq!(conn_model.loss_severity, MetricSeverity::Normal);
    assert_eq!(conn_model.channel_label, "正在连接…");
    assert_eq!(conn_model.remote_addr_row_label, "被控端 IP：");

    // 2. 直连高延迟/高丢包必须降级为 1 格 Poor（红），绝不能继续亮绿格
    let poor_direct = TelemetrySnapshot {
        path_kind: TransportPathKind::DirectWan,
        rtt_ms: 145,
        packet_loss_pct: 4.2,
        ..TelemetrySnapshot::default()
    };
    let q_poor = evaluate_signal_quality(&poor_direct);
    assert_eq!(q_poor.bars, 1);
    assert_eq!(q_poor.tone, SignalQualityTone::Poor);

    // 3. 中继路径即使低延迟也诚实降级为 2 格 Fair（琥珀色），且对端地址行诚实标注「中继节点：」
    let relay = TelemetrySnapshot {
        path_kind: TransportPathKind::Relay,
        rtt_ms: 22,
        packet_loss_pct: 0.0,
        remote_addr: Some("relay.nndesk.example".to_owned()),
        ..TelemetrySnapshot::default()
    };
    let q_relay = evaluate_signal_quality(&relay);
    assert_eq!(q_relay.bars, 2);
    assert_eq!(q_relay.tone, SignalQualityTone::Fair);
    let relay_model = NetworkPopoverModel::build(NetworkPopoverInput {
        telemetry: &relay,
        negotiated: None,
        effective_res: (1920, 1080),
        remote_os: Some(DeviceOs::Windows),
        hardware_codec_enabled: true,
        local_os: DeviceOs::Windows,
        local_arch: "x86_64",
        client_version: "0.1.9",
    });
    assert!(relay_model.channel_is_relay);
    assert_eq!(relay_model.remote_addr_row_label, "中继节点：");
    assert_eq!(relay_model.remote_ip_label, "relay.nndesk.example");

    // 4. 完整详情模型校验（macOS 被控端 SCK + H.265 4:4:4 HDR10 + 双端真实 IP）
    let snap = TelemetrySnapshot {
        path_kind: TransportPathKind::DirectWan,
        rtt_ms: 18,
        encode_ms: 14.5,
        decode_ms: 12.5,
        e2e_est_ms: 36,
        fps: 60.0,
        bitrate_kbps: 343,
        packet_loss_pct: 0.0,
        width: 2560,
        height: 1440,
        codec: Some(VideoCodecKind::Hevc),
        hw_accelerated: true,
        chroma: Some(ChromaSubsampling::Yuv444),
        remote_addr: Some("42.228.230.99".to_owned()),
        local_addr: Some("61.183.115.202".to_owned()),
    };
    let negotiated = StreamNegotiation {
        selected_codec: VideoCodecKind::Hevc,
        chroma: ChromaSubsampling::Yuv444,
        color_depth: ColorDepth::Bit10,
        width: 2560,
        height: 1440,
        target_fps: 60,
        initial_bitrate_kbps: 16_000,
        display_id: 0,
        audio_enabled: true,
        true_opus_enabled: true,
        adjustment_reasons: Vec::new(),
    };
    let model = NetworkPopoverModel::build(NetworkPopoverInput {
        telemetry: &snap,
        negotiated: Some(&negotiated),
        effective_res: (2560, 1440),
        remote_os: Some(DeviceOs::MacOs),
        hardware_codec_enabled: true,
        local_os: DeviceOs::Windows,
        local_arch: "x86_64",
        client_version: "0.1.9",
    });
    assert_eq!(model.signal.bars, 3);
    assert_eq!(model.signal.tone, SignalQualityTone::Good);
    assert_eq!(model.rtt_label, "18 ms");
    assert_eq!(model.frame_delay_label, "27.0 ms");
    assert_eq!(model.frame_delay_severity, FrameDelaySeverity::Warning);
    assert_eq!(model.fps_label, "60 fps");
    assert_eq!(model.bandwidth_label, "343 Kbps");
    assert_eq!(model.loss_label, "0.0%");
    assert_eq!(model.loss_severity, MetricSeverity::Normal);
    assert_eq!(model.channel_label, "UDP P2P");
    assert!(!model.channel_is_relay);
    assert_eq!(model.remote_addr_row_label, "被控端 IP：");
    assert_eq!(model.remote_ip_label, "42.228.230.99");
    assert_eq!(model.local_ip_label, "61.183.115.202");
    assert_eq!(model.client_version_label, "v0.1.9");
    assert_eq!(model.local_os_label, "Windows 64-bit");
    assert_eq!(model.remote_os_label, "macOS");
    assert_eq!(model.resolution_label, "2560×1440 (2K)");
    assert_eq!(model.codec_accel_label, "硬编 / 硬解");
    assert_eq!(model.codec_mode_label, "H.265 (HEVC) · 4:4:4 · HDR10");
    assert_eq!(model.capture_method_label, "SCK");

    let summary = model.format_copy_summary();
    for expected in [
        "网络延时：18 ms",
        "帧延时：27.0 ms",
        "帧率：60 fps",
        "带宽占用：343 Kbps",
        "丢包率：0.0%",
        "加密通道：UDP P2P",
        "被控端 IP：42.228.230.99",
        "控制端 IP：61.183.115.202",
        "客户端版本：v0.1.9",
        "控制端系统：Windows 64-bit",
        "被控端系统：macOS",
        "画面分辨率：2560×1440 (2K)",
        "编解码器：硬编 / 硬解",
        "编码模式：H.265 (HEVC) · 4:4:4 · HDR10",
        "采集方式：SCK",
    ] {
        assert!(
            summary.contains(expected),
            "copy summary missing `{expected}`: {summary}"
        );
    }

    // 5. 软编软解与 Windows DXGI 场景验证
    let sw_snap = TelemetrySnapshot {
        path_kind: TransportPathKind::DirectLan,
        rtt_ms: 2,
        codec: Some(VideoCodecKind::H264),
        hw_accelerated: false,
        packet_loss_pct: 5.5,
        ..TelemetrySnapshot::default()
    };
    let sw_model = NetworkPopoverModel::build(NetworkPopoverInput {
        telemetry: &sw_snap,
        negotiated: None,
        effective_res: (1920, 1080),
        remote_os: Some(DeviceOs::Windows),
        hardware_codec_enabled: false,
        local_os: DeviceOs::MacOs,
        local_arch: "aarch64",
        client_version: "0.1.9",
    });
    assert_eq!(sw_model.codec_accel_label, "软编 / 软解");
    assert_eq!(sw_model.capture_method_label, "DXGI");
    assert_eq!(sw_model.local_os_label, "macOS Apple Silicon");
    assert_eq!(sw_model.loss_severity, MetricSeverity::Critical);
    assert_eq!(sw_model.remote_ip_label, "--");
    assert_eq!(sw_model.local_ip_label, "--");
}

/// 回归测试（Finding 2B）：等待首帧过渡卡片明确提示锁屏/息屏解锁后自动出画，
/// 且仅在 Windows + FullControl + 未发起提权请求时展示「启用高权限控制」快捷按钮。
#[test]
fn waiting_first_frame_card_shows_elevation_button_only_for_eligible_windows_sessions() {
    use nndesk_domain::AccessMode;
    use nndesk_ui::session::{
        WAITING_FIRST_FRAME_COPY, should_show_waiting_frame_elevation_button,
    };

    assert!(WAITING_FIRST_FRAME_COPY.contains("锁屏"));
    assert!(WAITING_FIRST_FRAME_COPY.contains("解锁后将自动出画"));

    assert!(should_show_waiting_frame_elevation_button(
        Some(DeviceOs::Windows),
        AccessMode::FullControl,
        false,
    ));
    assert!(!should_show_waiting_frame_elevation_button(
        Some(DeviceOs::Windows),
        AccessMode::FullControl,
        true,
    ));
    assert!(!should_show_waiting_frame_elevation_button(
        Some(DeviceOs::Windows),
        AccessMode::ViewOnly,
        false,
    ));
    assert!(!should_show_waiting_frame_elevation_button(
        Some(DeviceOs::MacOs),
        AccessMode::FullControl,
        false,
    ));
    assert!(!should_show_waiting_frame_elevation_button(
        None,
        AccessMode::FullControl,
        false,
    ));
}
