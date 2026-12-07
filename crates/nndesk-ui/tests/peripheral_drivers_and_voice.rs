//! 虚拟外设驱动设置卡片与会话语音控制（虚拟麦克风 / 语音对讲）专项单元测试。
//!
//! 覆盖：
//! 1. `SessionFeature::MicPassthrough` 与 `SessionFeature::VoiceIntercom` 能力矩阵独立判定及引导文案；
//! 2. `SystemControlAckTracker` 对 `VoiceIntercom` 回执、8 秒超时、会话重置及与 `MicPassthrough` 互斥联动；
//! 3. 设置页「虚拟外设与驱动」状态格式化、动作决策矩阵与 `InMemoryUiBridge` 驱动维护闭环。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::{HostPlatformCapabilities, SystemControlKind, ports::storage::AppSettings};
use nndesk_domain::{DeviceOs, EndpointIdentity};
use nndesk_ui::{
    BannerTone, DriverReadiness, InMemoryUiBridge, PeripheralDriverSnapshot, SessionFeature,
    SystemControlAck, SystemControlAckTracker, UiAppBridge, VirtualAudioDriverSummary,
    VirtualDisplayDriverSummary,
    console::settings_drivers::{
        AudioDriverAction, DisplayDriverAction, format_virtual_audio_status,
        format_virtual_display_status, resolve_audio_driver_action, resolve_display_driver_action,
    },
    evaluate_feature_capability,
};

#[test]
fn voice_capability_matrix_independently_gates_virtual_mic_and_voice_intercom() {
    // 典型场景：Windows 被控端有物理扬声器但未装虚拟声卡 -> 禁用虚拟麦克风，放行语音对讲
    let no_virtual_mic_caps = HostPlatformCapabilities {
        supports_mic_passthrough: false,
        supports_voice_intercom: true,
        supports_virtual_display: false,
        ..Default::default()
    };

    let mic_decision = evaluate_feature_capability(
        SessionFeature::MicPassthrough,
        Some(DeviceOs::Windows),
        Some(&no_virtual_mic_caps),
    );
    assert!(!mic_decision.enabled);
    assert_eq!(mic_decision.badge_or_default(), "需虚拟声卡");
    let mic_reason = mic_decision.disabled_reason.as_deref().unwrap_or_default();
    assert!(
        mic_reason.contains("设置 → 常规 → 虚拟外设与驱动"),
        "虚拟麦克风禁用原因应引导至被控端设置页：{mic_reason}"
    );

    let intercom_decision = evaluate_feature_capability(
        SessionFeature::VoiceIntercom,
        Some(DeviceOs::Windows),
        Some(&no_virtual_mic_caps),
    );
    assert!(
        intercom_decision.enabled,
        "无虚拟声卡时仍应允许扬声器语音对讲"
    );

    // 虚拟显示器禁用提示同步引导到被控端「设置 → 常规 → 虚拟外设与驱动」一键安装
    let vd_decision = evaluate_feature_capability(
        SessionFeature::VirtualDisplay,
        Some(DeviceOs::Windows),
        Some(&no_virtual_mic_caps),
    );
    assert!(!vd_decision.enabled);
    assert_eq!(vd_decision.badge_or_default(), "需虚拟屏驱动");
    let vd_reason = vd_decision.disabled_reason.as_deref().unwrap_or_default();
    assert!(vd_reason.contains("设置 → 常规 → 虚拟外设与驱动"));

    // 反向场景：无扬声器但具备虚拟声卡 -> 允许虚拟麦克风，禁用语音对讲
    let no_speaker_caps = HostPlatformCapabilities {
        supports_mic_passthrough: true,
        supports_voice_intercom: false,
        ..Default::default()
    };
    assert!(
        evaluate_feature_capability(
            SessionFeature::MicPassthrough,
            Some(DeviceOs::Windows),
            Some(&no_speaker_caps)
        )
        .enabled
    );
    let disabled_intercom = evaluate_feature_capability(
        SessionFeature::VoiceIntercom,
        Some(DeviceOs::Windows),
        Some(&no_speaker_caps),
    );
    assert!(!disabled_intercom.enabled);
    assert_eq!(disabled_intercom.badge_or_default(), "不支持");
}

#[test]
fn ack_tracker_voice_intercom_mutual_exclusion_timeout_and_reset() {
    let mut tracker = SystemControlAckTracker::default();
    let t0 = Instant::now();

    // 1. 先开启虚拟麦克风并收到成功回执
    let _ = tracker.begin_mic_passthrough_at(true, t0);
    let mic_ok = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::MicPassthrough,
        accepted: true,
        detail: None,
    });
    assert_eq!(mic_ok.tone, BannerTone::Success);
    assert!(tracker.mic_passthrough_enabled);
    assert!(!tracker.voice_intercom_enabled);

    // 2. 开启语音对讲：若被控端拒绝，绝不撕裂已开启的虚拟麦克风状态
    let _ = tracker.begin_voice_intercom_at(true, t0);
    assert!(tracker.pending_voice_intercom.is_some());
    assert!(tracker.mic_passthrough_enabled);
    let intercom_err = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::VoiceIntercom,
        accepted: false,
        detail: Some("被控端扬声器设备忙".to_owned()),
    });
    assert_eq!(intercom_err.tone, BannerTone::Error);
    assert!(!tracker.voice_intercom_enabled);
    assert!(tracker.mic_passthrough_enabled);
    assert!(tracker.pending_voice_intercom.is_none());

    // 3. 再次开启语音对讲并收到成功回执 -> 语音对讲开启且虚拟麦克风同步互斥关闭
    let _ = tracker.begin_voice_intercom_at(true, t0);
    let intercom_ok = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::VoiceIntercom,
        accepted: true,
        detail: None,
    });
    assert_eq!(intercom_ok.tone, BannerTone::Success);
    assert!(tracker.voice_intercom_enabled);
    assert!(!tracker.mic_passthrough_enabled);

    // 4. 再开启虚拟麦克风并收到成功回执 -> 虚拟麦克风开启且语音对讲同步互斥关闭
    let _ = tracker.begin_mic_passthrough_at(true, t0);
    let mic_again = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::MicPassthrough,
        accepted: true,
        detail: None,
    });
    assert_eq!(mic_again.tone, BannerTone::Success);
    assert!(tracker.mic_passthrough_enabled);
    assert!(!tracker.voice_intercom_enabled);

    // 5. 语音对讲挂起超 8 秒自动超时清理，不翻转状态
    let _ = tracker.begin_voice_intercom_at(true, t0);
    assert!(tracker.has_any_pending());
    let expired = tracker.expire_stale_pending(t0 + Duration::from_secs(8));
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].tone, BannerTone::Error);
    assert!(expired[0].message.contains("语音对讲"));
    assert!(!tracker.has_any_pending());
    assert!(!tracker.voice_intercom_enabled);
    assert!(tracker.mic_passthrough_enabled);

    // 6. 新会话代次重置两个语音开关及挂起态
    let _ = tracker.begin_voice_intercom_at(true, t0);
    let _ = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::VoiceIntercom,
        accepted: true,
        detail: None,
    });
    assert!(tracker.voice_intercom_enabled);
    tracker.reset_for_new_session();
    assert!(!tracker.voice_intercom_enabled);
    assert!(!tracker.mic_passthrough_enabled);
    assert!(!tracker.has_any_pending());
}

#[test]
fn settings_drivers_snapshot_presentation_and_bridge_actions_closed_loop() {
    let endpoint = EndpointIdentity::parse("nnd1drvtest01").expect("valid endpoint");
    let bridge = InMemoryUiBridge::new(endpoint, Vec::new(), Vec::new(), AppSettings::default());

    // 初始快照：随包虚拟屏可安装 + 检测到本机 Steam 声卡可启用
    let initial = PeripheralDriverSnapshot {
        virtual_display: VirtualDisplayDriverSummary {
            readiness: DriverReadiness::NeedsInstall,
            driver_label: String::new(),
            detail: "启用后可使用超级屏与无头远控".to_owned(),
            can_install_bundled: true,
        },
        virtual_audio: VirtualAudioDriverSummary {
            readiness: DriverReadiness::ActionAvailable,
            driver_label: "Steam 虚拟声卡".to_owned(),
            detail: "检测到本机 Steam 驱动 · 可一键启用虚拟声卡".to_owned(),
            can_enable_steam_audio: true,
            vb_cable_url: Some("https://vb-audio.com/Cable/".to_owned()),
        },
        busy_action: None,
        last_error: None,
    };
    bridge.set_peripheral_driver_snapshot(initial.clone());

    assert_eq!(
        format_virtual_display_status(&initial.virtual_display),
        "未安装 · 启用后可使用超级屏与无头远控"
    );
    assert_eq!(
        resolve_display_driver_action(&initial, None),
        DisplayDriverAction::InstallBundled
    );
    assert_eq!(
        resolve_audio_driver_action(&initial, None),
        AudioDriverAction::EnableSteamAudio
    );

    // 操作进行中时两行均切换为 Busy 禁用态
    assert_eq!(
        resolve_display_driver_action(&initial, Some("正在安装…")),
        DisplayDriverAction::Busy("正在安装…".to_owned())
    );
    assert_eq!(
        resolve_audio_driver_action(&initial, Some("正在安装…")),
        AudioDriverAction::Busy("正在安装…".to_owned())
    );

    // 执行一键安装虚拟显示器驱动 + 启用 Steam 虚拟声卡，验证状态流转至 Ready
    let vdd_msg = bridge
        .install_virtual_display_driver()
        .expect("bundled vdd install succeeds");
    assert!(vdd_msg.contains("虚拟显示器驱动"));
    let audio_msg = bridge
        .enable_steam_virtual_audio()
        .expect("steam audio enable succeeds");
    assert!(audio_msg.contains("Steam 虚拟声卡"));

    let ready_snap = bridge
        .refresh_peripheral_drivers()
        .expect("refresh succeeds");
    assert_eq!(
        format_virtual_display_status(&ready_snap.virtual_display),
        "已就绪 · MttVDD"
    );
    assert_eq!(
        format_virtual_audio_status(&ready_snap.virtual_audio),
        "已就绪 · Steam 虚拟声卡"
    );
    assert_eq!(
        resolve_display_driver_action(&ready_snap, None),
        DisplayDriverAction::Refresh
    );
    assert_eq!(
        resolve_audio_driver_action(&ready_snap, None),
        AudioDriverAction::RefreshOnly
    );

    // 未装 Steam 场景：回退展示「获取 VB-Cable」且外链校验仅允许 HTTPS
    let vb_snap = PeripheralDriverSnapshot {
        virtual_display: VirtualDisplayDriverSummary {
            readiness: DriverReadiness::Unsupported,
            driver_label: String::new(),
            detail: "macOS 使用原生显示接口".to_owned(),
            can_install_bundled: false,
        },
        virtual_audio: VirtualAudioDriverSummary {
            readiness: DriverReadiness::NeedsInstall,
            driver_label: "未配置".to_owned(),
            detail: "仅可使用扬声器对讲".to_owned(),
            can_enable_steam_audio: false,
            vb_cable_url: Some("https://vb-audio.com/Cable/".to_owned()),
        },
        busy_action: None,
        last_error: None,
    };
    assert_eq!(
        resolve_display_driver_action(&vb_snap, None),
        DisplayDriverAction::None
    );
    assert_eq!(
        format_virtual_audio_status(&vb_snap.virtual_audio),
        "未配置 · 仅可使用扬声器对讲"
    );
    assert_eq!(
        resolve_audio_driver_action(&vb_snap, None),
        AudioDriverAction::OpenVbCable("https://vb-audio.com/Cable/".to_owned())
    );

    assert!(
        bridge
            .open_external_driver_url("http://insecure.example.com")
            .is_err()
    );
    bridge
        .open_external_driver_url("https://vb-audio.com/Cable/")
        .expect("https driver url allowed");
    assert_eq!(
        bridge.opened_driver_urls(),
        vec!["https://vb-audio.com/Cable/".to_owned()]
    );
}
