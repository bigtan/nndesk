//! 主控端单连接多屏线缆序号按屏隔离回归测试：
//! 锁死「主副屏两条独立 `frame_seq` 序列交替到达绝不误判缺口」，
//! 以及缺口、回退、`StreamReset` 基线重建只影响对应 `display_id`。
//!
//! @author kongweiguang

use nndesk_desktop::viewer_wire_seq::{DisplayWireSeqTracker, WireSeqObservation};

#[test]
fn interleaved_independent_display_sequences_never_report_false_gaps() {
    let mut tracker = DisplayWireSeqTracker::new();
    // 主屏 0 与拆出副屏 1 各自从 1 开始递增并交替到达（旧全局单序号实现会在此连续误判缺口）。
    assert_eq!(tracker.observe(0, 100), WireSeqObservation::Baseline);
    assert_eq!(tracker.observe(1, 1), WireSeqObservation::Baseline);
    for step in 1..=50_u64 {
        assert_eq!(
            tracker.observe(0, 100 + step),
            WireSeqObservation::Contiguous
        );
        assert_eq!(tracker.observe(1, 1 + step), WireSeqObservation::Contiguous);
    }
}

#[test]
fn gap_is_attributed_only_to_the_display_that_lost_frames() {
    let mut tracker = DisplayWireSeqTracker::new();
    tracker.observe(0, 10);
    tracker.observe(2, 500);
    let secondary = tracker.observe(2, 504);
    assert_eq!(secondary, WireSeqObservation::Gap { missing: 3 });
    assert!(secondary.is_gap());
    // 主屏序列不受副屏缺口影响。
    assert_eq!(tracker.observe(0, 11), WireSeqObservation::Contiguous);
}

#[test]
fn rewound_sequence_rebaselines_without_gap() {
    let mut tracker = DisplayWireSeqTracker::new();
    tracker.observe(1, 900);
    let rewound = tracker.observe(1, 1);
    assert_eq!(rewound, WireSeqObservation::Rewound);
    assert!(!rewound.is_gap());
    assert_eq!(tracker.observe(1, 2), WireSeqObservation::Contiguous);
}

#[test]
fn stream_reset_clears_only_the_target_display_baseline() {
    let mut tracker = DisplayWireSeqTracker::new();
    tracker.observe(0, 7);
    tracker.observe(1, 70);
    tracker.reset_display(1);
    assert_eq!(tracker.last_seq(1), None);
    assert_eq!(tracker.last_seq(0), Some(7));
    // 副屏重置后跳号到达只建立基线，不触发 IDR 风暴。
    assert_eq!(tracker.observe(1, 95), WireSeqObservation::Baseline);
    tracker.clear();
    assert_eq!(tracker.last_seq(0), None);
}
