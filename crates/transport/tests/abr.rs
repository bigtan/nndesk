//! AIMD / GCC-Lite 自适应码率控制器（`AbrController`）单元测试：验证拥塞回退、平滑恢复与路径切换约束。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::ports::transport::PeerConnectionStats;
use nndesk_domain::{StreamProfile, TransportPathKind};
use nndesk_transport::{AbrAdjustmentReason, AbrConfig, AbrController, AbrSample, CongestionLevel};

/// 构造指定路径、RTT、丢包与丢帧反馈的采样输入。
fn sample(
    path_kind: TransportPathKind,
    rtt_ms: u32,
    packet_loss_pct: f32,
    dropped_video_frames: u64,
    sampled_at: Instant,
) -> AbrSample {
    AbrSample {
        stats: PeerConnectionStats {
            path_kind,
            rtt_ms,
            packet_loss_pct,
            tx_bitrate_kbps: 0,
            rx_bitrate_kbps: 0,
        },
        dropped_video_frames,
        sampled_at,
    }
}

/// 验证局域网直连健康状态下，码率平稳加性增长至上限且每步变幅受平滑门禁约束，绝无剧烈抖动。
#[test]
fn healthy_lan_ramps_up_smoothly_without_oscillation() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 2_000,
        max_bitrate_kbps: 100_000,
        initial_bitrate_kbps: 10_000,
        lan_cap_bitrate_kbps: 100_000,
        min_fps: 30,
        max_fps: 120,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();
    let mut prev = abr.current_bitrate_kbps();

    for _ in 0..45 {
        let decision = abr.observe(&sample(TransportPathKind::DirectLan, 4, 0.0, 0, now));
        assert_eq!(decision.congestion_level, CongestionLevel::Healthy);
        assert!(decision.recommended_bitrate_kbps >= prev);
        let max_allowed_jump = ((prev as f32) * 0.35).max(600.0) as u32;
        assert!(
            decision.recommended_bitrate_kbps - prev <= max_allowed_jump,
            "单步涨幅过大造成抖动：prev={prev}, next={}",
            decision.recommended_bitrate_kbps
        );
        prev = decision.recommended_bitrate_kbps;
        now += Duration::from_millis(300);
    }

    assert_eq!(abr.current_bitrate_kbps(), 100_000);
    assert_eq!(abr.current_fps(), 120);
}

/// 验证高丢包与高排队延迟触发乘性降速、阶梯降帧率并建议请求 IDR，恢复后阶梯平滑回升。
#[test]
fn severe_congestion_backs_off_and_recovers_with_hysteresis() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 2_000,
        max_bitrate_kbps: 80_000,
        initial_bitrate_kbps: 40_000,
        min_fps: 30,
        max_fps: 120,
        fps_recovery_ticks: 3,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();

    // 先建立低延迟基线（10ms）。
    let _ = abr.observe(&sample(TransportPathKind::DirectWan, 10, 0.0, 0, now));
    now += Duration::from_millis(300);
    let before_congestion = abr.current_bitrate_kbps();

    // 注入持续 8% 丢包与排队延迟飙升（180ms）。
    let mut saw_idr_request = false;
    for _ in 0..5 {
        let decision = abr.observe(&sample(TransportPathKind::DirectWan, 180, 8.0, 0, now));
        if decision.congestion_level == CongestionLevel::Severe {
            saw_idr_request |= decision.should_request_idr;
        }
        now += Duration::from_millis(300);
    }

    assert!(saw_idr_request, "严重拥塞应触发 IDR 请求建议");
    assert!(
        abr.current_bitrate_kbps() < before_congestion / 2,
        "持续严重拥塞应显著降低码率：before={before_congestion}, after={}",
        abr.current_bitrate_kbps()
    );
    let dropped_fps = abr.current_fps();
    assert!(
        dropped_fps < 120,
        "严重拥塞应平滑降帧率，实际={dropped_fps}"
    );

    // 恢复健康链路后，帧率与码率均应稳步恢复，但不会一步骤跳回满血。
    let low_bitrate = abr.current_bitrate_kbps();
    for _ in 0..16 {
        let _ = abr.observe(&sample(TransportPathKind::DirectWan, 12, 0.0, 0, now));
        now += Duration::from_millis(300);
    }
    assert!(abr.current_bitrate_kbps() > low_bitrate);
    assert!(abr.current_fps() > dropped_fps);
}

/// 验证从 `DirectLan` 回落至 `Relay` 时严格限制码率与帧率上限，打洞恢复直连后再平滑回升。
#[test]
fn relay_fallback_caps_bitrate_and_fps_then_recovers_on_direct() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 1_500,
        max_bitrate_kbps: 120_000,
        initial_bitrate_kbps: 80_000,
        relay_cap_bitrate_kbps: 10_000,
        min_fps: 30,
        max_fps: 120,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();

    let _ = abr.observe(&sample(TransportPathKind::DirectLan, 3, 0.0, 0, now));
    now += Duration::from_millis(300);

    // 跌落到加密 Relay 路径。
    let switch_decision = abr.observe(&sample(TransportPathKind::Relay, 45, 0.2, 0, now));
    assert_eq!(switch_decision.reason, AbrAdjustmentReason::PathChanged);
    assert!(switch_decision.recommended_bitrate_kbps <= 10_000);
    assert!(switch_decision.recommended_fps <= 60);

    // 继续在 Relay 下运行，码率绝不超过 Relay 上限。
    for _ in 0..8 {
        now += Duration::from_millis(300);
        let d = abr.observe(&sample(TransportPathKind::Relay, 42, 0.0, 0, now));
        assert!(d.recommended_bitrate_kbps <= 10_000);
        assert!(d.recommended_fps <= 60);
    }

    // 重新打洞升级回 DirectLan，码率放开并平稳上升。
    now += Duration::from_millis(300);
    let _ = abr.observe(&sample(TransportPathKind::DirectLan, 4, 0.0, 0, now));
    let after_upgrade = abr.current_bitrate_kbps();
    for _ in 0..10 {
        now += Duration::from_millis(300);
        let _ = abr.observe(&sample(TransportPathKind::DirectLan, 4, 0.0, 0, now));
    }
    assert!(abr.current_bitrate_kbps() > after_upgrade);
}

/// 验证视频队列丢帧背压、节流门禁与 `StreamProfile` 热重配钳位边界。
#[test]
fn queue_backpressure_throttling_and_profile_reconfigure() {
    let mut abr = AbrController::from_profile(&StreamProfile::high_refresh_game());
    let t0 = Instant::now();

    let _ = abr.observe(&sample(TransportPathKind::DirectLan, 5, 0.0, 0, t0));
    // 间隔小于 250ms 的高频采样应被节流，避免无意义震荡。
    let throttled = abr.observe(&sample(
        TransportPathKind::DirectLan,
        5,
        0.0,
        0,
        t0 + Duration::from_millis(50),
    ));
    assert_eq!(throttled.reason, AbrAdjustmentReason::Throttled);

    // 队列一次丢弃 >= 3 帧触发 QueueBackpressure 严重降速。
    let before = abr.current_bitrate_kbps();
    let backpressure = abr.observe(&sample(
        TransportPathKind::DirectLan,
        5,
        0.0,
        4,
        t0 + Duration::from_millis(300),
    ));
    assert_eq!(backpressure.reason, AbrAdjustmentReason::QueueBackpressure);
    assert_eq!(backpressure.congestion_level, CongestionLevel::Severe);
    assert!(backpressure.recommended_bitrate_kbps < before);

    // 热切换为均衡画质档位，上下限立即生效。
    let balanced = StreamProfile::balanced();
    abr.reconfigure_from_profile(&balanced);
    assert!(abr.current_bitrate_kbps() >= balanced.min_bitrate_kbps);
    assert!(abr.current_bitrate_kbps() <= balanced.max_bitrate_kbps);
    assert!(abr.current_fps() <= balanced.target_fps);
}
