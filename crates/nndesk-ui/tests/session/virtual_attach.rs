//! 宿主机权威虚拟显示器单互斥操作（`pending_virtual_display_op`）回执、并发防冲突与 8 秒超时回归测试。
//!
//! @author kongweiguang

use std::time::Duration;

use nndesk_application::SystemControlKind;

use super::{
    BannerTone, Instant, PendingVirtualDisplayOp, SystemControlAckTracker,
    VIRTUAL_DISPLAY_ACK_TIMEOUT, VirtualDisplayOpKind,
};
use crate::bridge::SystemControlAck;

/// 构造系统控制回执测试夹具。
fn ack(action: SystemControlKind, accepted: bool) -> SystemControlAck {
    SystemControlAck {
        action,
        accepted,
        detail: None,
    }
}

/// 任一虚拟显示器操作在途期间，禁止发起并发冲突指令，且仅对应类别的 Ack 才能消费并清理该挂起态。
#[test]
fn pending_virtual_display_op_prevents_concurrent_commands_and_matches_exact_ack_kind() {
    let mut tracker = SystemControlAckTracker::default();
    let t0 = Instant::now();

    assert!(tracker.begin_virtual_display_op_at(VirtualDisplayOpKind::CreateExtend, t0));
    assert_eq!(
        tracker.pending_virtual_display_op,
        Some(PendingVirtualDisplayOp {
            kind: VirtualDisplayOpKind::CreateExtend,
            sent_at: t0,
        })
    );
    assert!(tracker.virtual_display_wait_message().is_some());

    // 并发发起移除或恢复均被拒绝，且不会篡改原发送时间与操作类型
    assert!(
        !tracker
            .begin_virtual_display_op_at(VirtualDisplayOpKind::Remove, t0 + Duration::from_secs(1))
    );
    assert!(!tracker.begin_virtual_display_op_at(
        VirtualDisplayOpKind::Restore {
            include_resident: false
        },
        t0 + Duration::from_secs(2)
    ));
    assert_eq!(
        tracker.pending_virtual_display_op,
        Some(PendingVirtualDisplayOp {
            kind: VirtualDisplayOpKind::CreateExtend,
            sent_at: t0,
        })
    );

    // 错配的 DetachVirtualDisplay / RestoreDisplays 回执必须忽略，不能提前释放 CreateExtend
    for mismatch in [
        ack(SystemControlKind::DetachVirtualDisplay, true),
        ack(SystemControlKind::RestoreDisplays, true),
    ] {
        let out = tracker.apply_ack(&mismatch);
        assert!(out.message.is_empty());
        assert!(!out.virtual_display_accepted);
        assert!(!out.displays_restored);
        assert!(tracker.has_any_pending());
    }

    // 收到匹配的 VirtualDisplay 成功回执 -> 立即清理挂起态并解锁下一次操作
    let ok = tracker.apply_ack(&ack(SystemControlKind::VirtualDisplay, true));
    assert_eq!(ok.tone, BannerTone::Success);
    assert!(ok.virtual_display_accepted);
    assert!(tracker.pending_virtual_display_op.is_none());
    assert!(tracker.virtual_display_wait_message().is_none());
    assert!(!tracker.has_any_pending());

    // 迟到的重复 VirtualDisplay 回执应被安全忽略
    let late = tracker.apply_ack(&ack(SystemControlKind::VirtualDisplay, true));
    assert!(late.message.is_empty());
    assert!(!late.virtual_display_accepted);
}

/// 单独移除与恢复物理屏（含/不含常驻）各自消费对应回执并在拒绝时给出明确错误反馈。
#[test]
fn remove_and_restore_ops_clear_cleanly_on_accept_reject_and_timeout() {
    let mut tracker = SystemControlAckTracker::default();
    let t0 = Instant::now();

    // 1. Remove 被拒绝
    assert!(tracker.begin_virtual_display_op_at(VirtualDisplayOpKind::Remove, t0));
    let remove_err = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::DetachVirtualDisplay,
        accepted: false,
        detail: Some("外部虚拟屏不可移除".to_owned()),
    });
    assert_eq!(remove_err.tone, BannerTone::Error);
    assert!(remove_err.message.contains("外部虚拟屏不可移除"));
    assert!(tracker.pending_virtual_display_op.is_none());

    // 2. Restore { include_resident: false } 与 Restore { include_resident: true } 区分成功文案
    assert!(tracker.begin_virtual_display_op_at(
        VirtualDisplayOpKind::Restore {
            include_resident: false,
        },
        t0,
    ));
    let restore_keep = tracker.apply_ack(&ack(SystemControlKind::RestoreDisplays, true));
    assert_eq!(restore_keep.tone, BannerTone::Success);
    assert!(restore_keep.displays_restored);
    assert_eq!(restore_keep.message, "已恢复物理显示器拓扑");

    assert!(tracker.begin_virtual_display_op_at(
        VirtualDisplayOpKind::Restore {
            include_resident: true,
        },
        t0,
    ));
    let purge_all = tracker.apply_ack(&ack(SystemControlKind::RestoreDisplays, true));
    assert_eq!(purge_all.tone, BannerTone::Success);
    assert!(purge_all.displays_restored);
    assert_eq!(purge_all.message, "已清除全部虚拟显示器");

    // 3. 18 秒超时自动释放挂起锁并允许重试（常规控制仍为 8 秒，虚拟屏 PnP 操作专用 18 秒）
    assert_eq!(VIRTUAL_DISPLAY_ACK_TIMEOUT, Duration::from_secs(18));
    assert!(tracker.begin_virtual_display_op_at(VirtualDisplayOpKind::CreateExclusive, t0));
    assert!(
        tracker
            .expire_stale_pending(t0 + VIRTUAL_DISPLAY_ACK_TIMEOUT - Duration::from_millis(1))
            .is_empty()
    );
    let expired = tracker.expire_stale_pending(t0 + VIRTUAL_DISPLAY_ACK_TIMEOUT);
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].tone, BannerTone::Error);
    assert!(expired[0].message.contains("超时"));
    assert!(!tracker.has_any_pending());
    assert!(tracker.virtual_display_wait_message().is_none());

    // 超时后可立即重试，且迟到的旧 Restore 回执不会影响新操作
    assert!(tracker.begin_virtual_display_op_at(
        VirtualDisplayOpKind::CreateExtend,
        t0 + VIRTUAL_DISPLAY_ACK_TIMEOUT,
    ));
    let stale_restore = tracker.apply_ack(&ack(SystemControlKind::RestoreDisplays, true));
    assert!(stale_restore.message.is_empty());
    assert!(!stale_restore.displays_restored);
    assert!(tracker.pending_virtual_display_op.is_some());
}

/// 断线清理或新会话换代时必须清空在途虚拟显示器互斥状态。
#[test]
fn clear_and_session_reset_release_pending_virtual_display_op() {
    let mut tracker = SystemControlAckTracker::default();
    let t0 = Instant::now();
    assert!(tracker.begin_virtual_display_op_at(VirtualDisplayOpKind::CreateExtend, t0));
    tracker.clear_virtual_display_op();
    assert!(tracker.pending_virtual_display_op.is_none());
    assert!(!tracker.has_any_pending());

    assert!(tracker.begin_virtual_display_op_at(
        VirtualDisplayOpKind::Restore {
            include_resident: true
        },
        t0
    ));
    tracker.reset_for_new_session();
    assert!(tracker.pending_virtual_display_op.is_none());
    assert!(!tracker.has_any_pending());
}
