//! 远程画布键鼠捕获归还策略：统一封装「收起弹层 → 归还焦点 → 恢复 `input_bridge.capturing`」闭环。
//!
//! 设计原因：顶栏页签、显示器选择器、页签右键菜单与控制中心的每个点击出口都必须在动作完成后
//! 把打开弹层时暂停的画布捕获原子还原；把判定收敛为纯函数 `resolve_canvas_capture`，
//! 既让 GPUI 视图层只保留一处副作用实现，也让 `tests/` 能脱离窗口直接锁死判定真值表。
//!
//! @author kongweiguang

use gpui_kit::{Context, Window};
use nndesk_domain::AccessMode;

use crate::session::RemoteSessionView;

/// 画布捕获判定输入快照（纯值，不持有任何窗口或实体引用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct CanvasCaptureInput {
    /// 用户是否开启「发送系统快捷键到被控端」。
    pub capture_system_combos: bool,
    /// 会话是否处于推流中（`Streaming`）。
    pub is_streaming: bool,
    /// 当前是否为控制模式（观看模式绝不捕获）。
    pub full_control: bool,
    /// 是否仍存在控制中心 / 顶栏弹层 / 电源确认 / 端口映射等阻断浮层。
    pub has_blocking_overlay: bool,
}

impl CanvasCaptureInput {
    /// 构造判定输入；参数顺序与字段声明一致，避免外部 crate 依赖结构体字面量。
    pub fn new(
        capture_system_combos: bool,
        is_streaming: bool,
        full_control: bool,
        has_blocking_overlay: bool,
    ) -> Self {
        Self {
            capture_system_combos,
            is_streaming,
            full_control,
            has_blocking_overlay,
        }
    }
}

/// 计算画布是否应恢复系统组合键捕获：四个条件全部满足才捕获，任一阻断浮层存在即暂停。
pub fn resolve_canvas_capture(input: CanvasCaptureInput) -> bool {
    input.capture_system_combos
        && input.is_streaming
        && input.full_control
        && !input.has_blocking_overlay
}

impl RemoteSessionView {
    /// 统一恢复远程画布焦点、键盘系统热键捕获与底层 OS 钩子状态。
    ///
    /// 捕获判定统一委托纯函数 `resolve_canvas_capture`，便于外置测试锁死
    /// 「弹层已全部收起 + 控制模式 + 推流中」时必须恢复 `input_bridge.capturing = true`。
    pub(crate) fn restore_canvas_capture_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let should_capture = resolve_canvas_capture(CanvasCaptureInput {
            capture_system_combos: self.capture_system_combos,
            is_streaming: self.is_streaming(),
            full_control: self.snapshot.access_mode == AccessMode::FullControl,
            has_blocking_overlay: self.has_blocking_overlay(),
        });
        self.input_bridge.set_capturing(should_capture);
        window.focus(&self.focus_handle, cx);
        self.sync_local_cursor_visibility();
        self.sync_os_input_hooks(window);
        cx.notify();
    }

    /// 原子关闭当前展开的任意顶栏弹出层，返回本次是否确实收起了弹层。
    ///
    /// 注意：本方法只清弹层状态、不归还画布捕获；凡是用户点击触发的收起
    /// （切屏、拆合窗、销毁虚拟屏等）必须改用 `dismiss_menus_restoring_capture`，
    /// 否则打开弹层时暂停的 `input_bridge.capturing` 会永久残留 `false`。
    pub(crate) fn close_topbar_popovers(&mut self) -> bool {
        self.active_topbar_popover.take().is_some()
    }

    /// 收起全部顶栏弹层与控制中心，并**无条件**归还画布焦点、键盘捕获与底层 OS 钩子。
    ///
    /// 设计原因：`dismiss_open_menus_with_focus` 仅在确实收起了弹层时才恢复捕获，
    /// 而页签按钮点击时弹层可能早已被互斥状态机收起（返回 `false`），旧代码直接调用
    /// `close_topbar_popovers()` 便会跳过恢复，导致切屏 / 拆合窗 / 关虚拟屏后快捷键全部失效。
    pub(crate) fn dismiss_menus_restoring_capture(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.dismiss_open_menus_with_focus(window, cx) {
            self.restore_canvas_capture_state(window, cx);
        }
    }
}
