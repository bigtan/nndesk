//! 远程桌面会话窗口的交互命令与键鼠事件派发方法。
//!
//! 拆离自 `session/mod.rs` 以保持根视图聚焦于状态托管与渲染编排。
//!
//! @author kongweiguang

use gpui_kit::{
    Context, KeyDownEvent, KeyUpEvent, ModifiersChangedEvent, MouseButton, Pixels, Point, Window,
};
use nndesk_application::{KeyState, RemotePowerAction, ports::media::VirtualDisplaySpec};
use nndesk_domain::{CursorMode, StreamProfile};

use crate::session::{
    RemoteSessionView,
    input_bridge::{KeyDispatchOutcome, LocalShortcutAction},
    video_canvas::{ScaleMode, map_window_point},
};

impl RemoteSessionView {
    /// 切换控制中心弹出菜单开关并同步通知全屏悬浮栏保活状态。
    pub(crate) fn toggle_control_center(&mut self, cx: &mut Context<Self>) {
        if self.control_center.open {
            self.close_control_center(cx);
        } else {
            self.release_input_guard(cx);
            self.control_center.open_menu();
            self.fullscreen_hud.set_menu_open(true);
            cx.notify();
        }
    }

    /// 关闭控制中心菜单及其二级子菜单。
    pub(crate) fn close_control_center(&mut self, cx: &mut Context<Self>) {
        self.control_center.close_menu();
        self.fullscreen_hud.set_menu_open(false);
        cx.notify();
    }

    /// 切换独占全屏模式并启动携带 `generation` 的 `2500ms` 顶部悬浮栏自动淡出计时器。
    pub(crate) fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next_active = !window.is_fullscreen();
        window.toggle_fullscreen();
        let generation = self.fullscreen_hud.set_active(next_active);
        if next_active {
            self.schedule_fullscreen_auto_hide(generation, cx);
        }
        cx.notify();
    }

    /// 切换窗口置顶并交由 `SessionCommandBridge` 真实执行，仅在返回 `Ok(())` 时更新状态。
    pub(crate) fn toggle_always_on_top(&mut self, cx: &mut Context<Self>) {
        let next = !self.always_on_top;
        match self.bridge.set_always_on_top(next) {
            Ok(()) => {
                self.always_on_top = next;
                self.show_banner_note(
                    if next {
                        "窗口置顶已开启"
                    } else {
                        "窗口置顶已取消"
                    },
                    cx,
                );
            }
            Err(err) => self.show_banner_note(err, cx),
        }
    }

    /// 切换画布缩放模式并归零 1:1 滚动偏移。
    pub(crate) fn set_scale_mode(&mut self, mode: ScaleMode, cx: &mut Context<Self>) {
        self.scale_mode = mode;
        self.native_scroll = (0.0, 0.0);
        self.close_control_center(cx);
    }

    /// 显隐右下角性能监控浮窗 (HUD)。
    pub(crate) fn toggle_telemetry_hud(&mut self, cx: &mut Context<Self>) {
        self.hud_visible = !self.hud_visible;
        cx.notify();
    }

    /// 切换至指定显示器并通知底层编排器。
    pub(crate) fn select_display(&mut self, display_id: u16, cx: &mut Context<Self>) {
        match self.bridge.switch_display(display_id) {
            Ok(()) => {
                self.snapshot.active_display_id = Some(display_id);
                cx.notify();
            }
            Err(err) => self.show_banner_note(err, cx),
        }
    }

    /// 轮询切换到下一个可用远端显示器（对应 `Ctrl+Alt+→`）。
    pub(crate) fn switch_next_display(&mut self, cx: &mut Context<Self>) {
        if self.snapshot.displays.len() <= 1 {
            self.show_banner_note("远端当前仅探测到单个显示器", cx);
            return;
        }
        let current = self.snapshot.active_display_id.unwrap_or(0);
        let idx = self
            .snapshot
            .displays
            .iter()
            .position(|d| d.id == current)
            .unwrap_or(0);
        let next = self.snapshot.displays[(idx + 1) % self.snapshot.displays.len()].id;
        self.select_display(next, cx);
    }

    /// 请求远端创建或激活超级屏虚拟显示器。
    pub(crate) fn request_virtual_display(
        &mut self,
        spec: VirtualDisplaySpec,
        cx: &mut Context<Self>,
    ) {
        self.close_control_center(cx);
        match self.bridge.request_virtual_display(spec) {
            Ok(()) => self.show_banner_note(
                format!(
                    "已请求虚拟显示器 {}×{} @ {}Hz",
                    spec.width, spec.height, spec.refresh_hz
                ),
                cx,
            ),
            Err(err) => self.show_banner_note(err, cx),
        }
    }

    /// 请求还原远端物理显示器拓扑。
    pub(crate) fn restore_physical_displays(&mut self, cx: &mut Context<Self>) {
        self.close_control_center(cx);
        match self.bridge.restore_physical_displays() {
            Ok(()) => self.show_banner_note("已恢复物理显示器拓扑", cx),
            Err(err) => self.show_banner_note(err, cx),
        }
    }

    /// 热更新串流画质、编码器、声音或外设策略并反馈真实结果。
    pub(crate) fn apply_profile(&mut self, profile: StreamProfile, cx: &mut Context<Self>) {
        match self.bridge.update_profile(profile.clone()) {
            Ok(()) => {
                self.snapshot.profile = profile;
                self.show_banner_note("串流配置已热切换生效", cx);
            }
            Err(err) => self.show_banner_note(err, cx),
        }
    }

    /// 开关麦克风向远端透传。
    pub(crate) fn toggle_mic_passthrough(&mut self, cx: &mut Context<Self>) {
        let next = !self.mic_passthrough_enabled;
        match self.bridge.set_mic_passthrough(next) {
            Ok(()) => {
                self.mic_passthrough_enabled = next;
                self.show_banner_note(
                    if next {
                        "麦克风透传已开启"
                    } else {
                        "麦克风透传已静音"
                    },
                    cx,
                );
            }
            Err(err) => self.show_banner_note(err, cx),
        }
    }

    /// 开关被控端静音。
    pub(crate) fn toggle_host_muted(&mut self, cx: &mut Context<Self>) {
        let next = !self.host_muted;
        match self.bridge.set_host_muted(next) {
            Ok(()) => {
                self.host_muted = next;
                self.show_banner_note(
                    if next {
                        "已静音被控端"
                    } else {
                        "已取消被控端静音"
                    },
                    cx,
                );
            }
            Err(err) => self.show_banner_note(err, cx),
        }
    }

    /// 开关被控端防窥隐私黑屏。
    pub(crate) fn toggle_privacy_screen(&mut self, cx: &mut Context<Self>) {
        let next = !self.privacy_screen_enabled;
        match self.bridge.set_privacy_screen(next) {
            Ok(()) => {
                self.privacy_screen_enabled = next;
                self.show_banner_note(
                    if next {
                        "隐私防窥黑屏已开启"
                    } else {
                        "隐私防窥黑屏已关闭"
                    },
                    cx,
                );
            }
            Err(err) => self.show_banner_note(err, cx),
        }
    }

    /// 开关锁定被控端本地物理键鼠。
    pub(crate) fn toggle_lock_remote_input(&mut self, cx: &mut Context<Self>) {
        let next = !self.remote_input_locked;
        match self.bridge.set_lock_remote_input(next) {
            Ok(()) => {
                self.remote_input_locked = next;
                self.show_banner_note(
                    if next {
                        "已锁定远端键鼠"
                    } else {
                        "已解锁远端键鼠"
                    },
                    cx,
                );
            }
            Err(err) => self.show_banner_note(err, cx),
        }
    }

    /// 向远端发送安全组合键 `Ctrl+Alt+Del`。
    pub(crate) fn send_ctrl_alt_del(&mut self, cx: &mut Context<Self>) {
        self.close_control_center(cx);
        match self
            .bridge
            .send_power_action(RemotePowerAction::SendCtrlAltDel)
        {
            Ok(()) => self.show_banner_note("已发送 Ctrl+Alt+Del 安全组合键", cx),
            Err(err) => self.show_banner_note(err, cx),
        }
    }

    /// 处理拖拽到本地画布的文件路径上传请求。
    pub(crate) fn handle_dropped_files(&mut self, paths: Vec<String>, cx: &mut Context<Self>) {
        let count = paths.len();
        match self.bridge.upload_dropped_files(paths) {
            Ok(()) => self.show_banner_note(format!("已加入 {count} 个拖拽文件至传输队列"), cx),
            Err(err) => self.show_banner_note(err, cx),
        }
    }

    /// 触发断开会话并在设置了断开自动锁屏时先行发送锁屏指令。
    pub(crate) fn disconnect_session(&mut self, reason: &str, cx: &mut Context<Self>) {
        self.release_input_guard(cx);
        if self.lock_on_disconnect && self.can_control_remote() {
            let _ = self.bridge.send_power_action(RemotePowerAction::LockScreen);
        }
        if let Err(err) = self.bridge.disconnect(reason) {
            self.show_banner_note(err, cx);
        }
    }

    /// 处理鼠标移动：映射到归一化坐标并按权限门控发送。
    pub(crate) fn handle_mouse_move(&mut self, position: Point<Pixels>, _cx: &mut Context<Self>) {
        if !self.is_streaming() {
            return;
        }
        let Some(coord) = map_window_point(self, position) else {
            return;
        };
        if let Some(allowed) = self
            .input_bridge
            .on_mouse_move(coord, self.snapshot.access_mode)
        {
            let display_id = self.snapshot.active_display_id.unwrap_or(0);
            let _ = self
                .bridge
                .send_mouse_move(display_id, allowed.x, allowed.y);
        }
    }

    /// 处理鼠标按下与抬起，经由 `InputBridge` 严格执行观看模式屏蔽与可靠通道发送。
    pub(crate) fn handle_mouse_button(
        &mut self,
        button: MouseButton,
        state: KeyState,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if !self.is_streaming() {
            return;
        }
        let coord = map_window_point(self, position);
        let display_id = self.snapshot.active_display_id.unwrap_or(0);
        if let Some(event) = self.input_bridge.on_mouse_button(
            button,
            state,
            display_id,
            coord,
            self.snapshot.access_mode,
        ) {
            let _ = self.bridge.send_reliable_input(event);
            cx.stop_propagation();
        }
    }

    /// 处理键盘按下：控制中心展开时优先服务菜单键盘导航，否则先检本地保留快捷键再透传远端。
    pub(crate) fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.control_center.open && self.handle_control_center_key(event, window, cx) {
            return;
        }
        match self.input_bridge.on_key_down(
            &event.keystroke,
            self.snapshot.access_mode,
            self.is_streaming(),
            event.prefer_character_input,
        ) {
            KeyDispatchOutcome::LocalShortcut { action, pre_events } => {
                for pre in pre_events {
                    let _ = self.bridge.send_reliable_input(pre);
                }
                if !event.is_held {
                    self.execute_local_shortcut(action, window, cx);
                }
                cx.stop_propagation();
                window.prevent_default();
            }
            KeyDispatchOutcome::RemoteEvents(events) => {
                if self.is_streaming() {
                    for item in events {
                        let _ = self.bridge.send_reliable_input(item);
                    }
                    cx.stop_propagation();
                }
            }
            KeyDispatchOutcome::Ignored => {}
        }
    }

    /// 处理键盘抬起并透传可靠释放事件。
    pub(crate) fn handle_key_up(
        &mut self,
        event: &KeyUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_streaming() {
            return;
        }
        if let Some(released) = self
            .input_bridge
            .on_key_up(&event.keystroke, self.snapshot.access_mode)
        {
            let _ = self.bridge.send_reliable_input(released);
            cx.stop_propagation();
        }
    }

    /// 处理系统修饰键状态变化，差分同步远端修饰键避免漏释。
    pub(crate) fn handle_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if !self.is_streaming() {
            return;
        }
        let events = self
            .input_bridge
            .on_modifiers_changed(event.modifiers, self.snapshot.access_mode);
        for item in events {
            let _ = self.bridge.send_reliable_input(item);
        }
    }

    /// 控制中心菜单展开时的方向键、回车与 Escape 导航处理。
    fn handle_control_center_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::session::control_center::ControlCenterEntry;
        match event.keystroke.key.to_ascii_lowercase().as_str() {
            "escape" | "esc" => self.close_control_center(cx),
            "up" | "arrowup" => {
                self.control_center.move_selection(-1);
                cx.notify();
            }
            "down" | "arrowdown" => {
                self.control_center.move_selection(1);
                cx.notify();
            }
            "left" | "arrowleft" => {
                let entry = self.control_center.active_entry();
                if entry.has_submenu() {
                    self.control_center.open_submenu = Some(entry);
                    cx.notify();
                }
            }
            "right" | "arrowright" => {
                self.control_center.open_submenu = None;
                cx.notify();
            }
            "enter" | "return" => match self.control_center.active_entry() {
                ControlCenterEntry::NextDisplay => {
                    self.switch_next_display(cx);
                    self.close_control_center(cx);
                }
                ControlCenterEntry::Fullscreen => {
                    self.close_control_center(cx);
                    self.toggle_fullscreen(window, cx);
                }
                ControlCenterEntry::Disconnect => {
                    self.close_control_center(cx);
                    self.disconnect_session("用户主动退出远控", cx);
                }
                other if other.has_submenu() => {
                    self.control_center.open_submenu = Some(other);
                    cx.notify();
                }
                _ => {}
            },
            _ => return false,
        }
        cx.stop_propagation();
        true
    }

    /// 执行已拦截的最高优先级本地保留组合键动作。
    fn execute_local_shortcut(
        &mut self,
        action: LocalShortcutAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            LocalShortcutAction::ToggleFullscreen => self.toggle_fullscreen(window, cx),
            LocalShortcutAction::NextDisplay => self.switch_next_display(cx),
            LocalShortcutAction::ToggleControlCenter => self.toggle_control_center(cx),
            LocalShortcutAction::ToggleCursorMode => {
                let mut next = self.snapshot.profile.clone();
                next.cursor_mode = match next.cursor_mode {
                    CursorMode::DesktopLocal => CursorMode::GameRelativeLocked,
                    CursorMode::GameRelativeLocked => CursorMode::DesktopLocal,
                };
                self.apply_profile(next, cx);
            }
            LocalShortcutAction::ToggleTelemetryHud => self.toggle_telemetry_hud(cx),
            LocalShortcutAction::SendCtrlAltDel => self.send_ctrl_alt_del(cx),
        }
    }
}
