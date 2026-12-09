//! 远程画布键鼠捕获归还策略回归测试：
//! 锁死「切屏 / 拆合窗 / 关虚拟屏收起弹层后必须恢复 `input_bridge.capturing`」的判定真值表，
//! 并校验 `InputBridge` 在暂停 → 恢复往返后状态一致，防止旧 Bug（仅收弹层不归还捕获）回归。
//!
//! @author kongweiguang

use nndesk_ui::{
    InputBridge,
    session::capture_policy::{CanvasCaptureInput, resolve_canvas_capture},
};

#[test]
fn capture_restores_only_when_all_overlays_dismissed_in_full_control_streaming() {
    // 弹层全部收起 + 控制模式 + 推流中 + 开启系统组合键捕获：必须恢复捕获。
    assert!(resolve_canvas_capture(CanvasCaptureInput::new(
        true, true, true, false
    )));
    // 任意阻断浮层仍存在：绝不恢复捕获（防止弹层内输入被透传远端）。
    assert!(!resolve_canvas_capture(CanvasCaptureInput::new(
        true, true, true, true
    )));
    // 观看模式、未推流或用户关闭系统组合键捕获：一律不捕获。
    assert!(!resolve_canvas_capture(CanvasCaptureInput::new(
        true, true, false, false
    )));
    assert!(!resolve_canvas_capture(CanvasCaptureInput::new(
        true, false, true, false
    )));
    assert!(!resolve_canvas_capture(CanvasCaptureInput::new(
        false, true, true, false
    )));
}

#[test]
fn default_input_is_conservative_and_never_captures() {
    assert!(!resolve_canvas_capture(CanvasCaptureInput::default()));
}

#[test]
fn input_bridge_capture_round_trips_after_popover_pause() {
    let mut bridge = InputBridge::default();
    let open = CanvasCaptureInput::new(true, true, true, true);
    bridge.set_capturing(resolve_canvas_capture(open));
    assert!(!bridge.is_capturing(), "弹层展开期间必须暂停捕获");

    let dismissed = CanvasCaptureInput::new(true, true, true, false);
    bridge.set_capturing(resolve_canvas_capture(dismissed));
    assert!(
        bridge.is_capturing(),
        "弹层收起后必须恢复捕获，绝不残留 false"
    );
}
