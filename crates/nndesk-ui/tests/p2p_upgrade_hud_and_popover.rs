//! 覆盖实际承载路径、后台阶段与强制中继策略的组合。
//!
//! @author kongweiguang

use nndesk_domain::{DeviceOs, P2pUpgradePhase, TelemetrySnapshot, TransportPathKind};
use nndesk_ui::session::{
    NetworkPopoverInput, NetworkPopoverModel, telemetry_hud::format_hud_path_badge,
};

const PHASES: [P2pUpgradePhase; 4] = [
    P2pUpgradePhase::Idle,
    P2pUpgradePhase::Probing,
    P2pUpgradePhase::UpgradedDirect,
    P2pUpgradePhase::Cooldown,
];

/// 逐一验证路径标签，防止阶段滞后时在直连或建链状态残留探测后缀。
#[test]
fn hud_badge_reports_actual_path_in_every_phase() {
    for (path, label) in [
        (TransportPathKind::Connecting, "连接中…"),
        (TransportPathKind::DirectWan, "P2P 直连"),
        (TransportPathKind::DirectLan, "P2P 局域网"),
        (TransportPathKind::Relay, "加密中转"),
    ] {
        for phase in PHASES {
            let suffix = (path == TransportPathKind::Relay && phase == P2pUpgradePhase::Probing)
                .then_some("· 穿透中");
            assert_eq!(
                format_hud_path_badge(path, phase),
                (label, suffix),
                "{path:?} {phase:?}"
            );
        }
    }
}

/// 通过真实的模型入口注入策略，避免测试绕过强制中继的互斥判断。
fn popover(
    path_kind: TransportPathKind,
    p2p_upgrade_phase: P2pUpgradePhase,
    force_relay: bool,
) -> NetworkPopoverModel {
    NetworkPopoverModel::build(NetworkPopoverInput {
        telemetry: &TelemetrySnapshot {
            path_kind,
            p2p_upgrade_phase,
            ..Default::default()
        },
        force_relay,
        negotiated: None,
        effective_res: (0, 0),
        remote_os: None,
        hardware_codec_enabled: false,
        local_os: DeviceOs::Windows,
        local_arch: "x86_64",
        client_version: "test",
    })
}

/// 冷却期允许主动重试，但探测中的按钮须禁用，且中继不能提前宣告升级成功。
#[test]
fn relay_action_matches_phase_and_copy_summary() {
    for (phase, status, label, disabled) in [
        (
            P2pUpgradePhase::Idle,
            "可尝试直连优化",
            "尝试切换 P2P",
            false,
        ),
        (P2pUpgradePhase::Probing, "后台穿透中…", "穿透中…", true),
        (
            P2pUpgradePhase::Cooldown,
            "后台将自动重试",
            "尝试切换 P2P",
            false,
        ),
        (
            P2pUpgradePhase::UpgradedDirect,
            "可尝试直连优化",
            "尝试切换 P2P",
            false,
        ),
    ] {
        let model = popover(TransportPathKind::Relay, phase, false);
        let action = model.p2p_upgrade_action.expect("普通中继应展示操作");
        assert_eq!(
            (
                action.status_text,
                action.button_label,
                action.button_disabled
            ),
            (status, label, disabled)
        );
        let summary = model.format_copy_summary();
        assert_eq!(
            summary.contains("· 穿透中"),
            phase == P2pUpgradePhase::Probing
        );
        assert!(!summary.contains("已升级直连"));
    }
}

/// 强制中继尊重用户策略；直连和建链路径在任意后台阶段均不占用操作行。
#[test]
fn popover_hides_inapplicable_actions() {
    for phase in PHASES {
        let forced = popover(TransportPathKind::Relay, phase, true);
        assert_eq!(forced.p2p_upgrade_action, None);
        assert!(!forced.format_copy_summary().contains("· 穿透中"));
        for path in [
            TransportPathKind::DirectWan,
            TransportPathKind::DirectLan,
            TransportPathKind::Connecting,
        ] {
            for forced in [false, true] {
                let model = popover(path, phase, forced);
                assert_eq!(model.p2p_upgrade_action, None, "{path:?} {phase:?}");
                assert_eq!(
                    model.format_copy_summary().contains("已升级直连"),
                    path != TransportPathKind::Connecting
                        && phase == P2pUpgradePhase::UpgradedDirect
                );
            }
        }
    }
}
