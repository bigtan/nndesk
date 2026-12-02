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
            self.display_picker_open = false;
            self.security_popover_open = false;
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

    /// 切换分辨率档位：自适应/原始直接联动缩放，1080P/2K/4K 仅在虚拟屏请求成功后更新选中态。
    pub(crate) fn apply_resolution_preset(
        &mut self,
        preset: crate::session::ResolutionPreset,
        cx: &mut Context<Self>,
    ) {
        use crate::session::ResolutionPreset;
        match preset {
            ResolutionPreset::Auto => {
                self.resolution_preset = preset;
                self.scale_mode = ScaleMode::Fit;
                self.native_scroll = (0.0, 0.0);
                self.show_banner_note("分辨率：自适应窗口", cx);
            }
            ResolutionPreset::Native => {
                self.resolution_preset = preset;
                self.scale_mode = ScaleMode::NativeOneToOne;
                self.native_scroll = (0.0, 0.0);
                self.show_banner_note("分辨率：原始 1:1 像素", cx);
            }
            ResolutionPreset::P1080 => {
                if self.request_virtual_display(
                    VirtualDisplaySpec {
                        width: 1920,
                        height: 1080,
                        refresh_hz: self.snapshot.profile.target_fps,
                        make_primary: true,
                    },
                    cx,
                ) {
                    self.resolution_preset = preset;
                }
            }
            ResolutionPreset::P1440 => {
                if self.request_virtual_display(
                    VirtualDisplaySpec {
                        width: 2560,
                        height: 1440,
                        refresh_hz: self.snapshot.profile.target_fps,
                        make_primary: true,
                    },
                    cx,
                ) {
                    self.resolution_preset = preset;
                }
            }
            ResolutionPreset::P2160 => {
                if self.request_virtual_display(
                    VirtualDisplaySpec {
                        width: 3840,
                        height: 2160,
                        refresh_hz: self.snapshot.profile.target_fps.min(120),
                        make_primary: true,
                    },
                    cx,
                ) {
                    self.resolution_preset = preset;
                }
            }
        }
    }

    /// 在完全控制模式与观看模式间安全切换；被控端仅授予观看权限时拒绝客户端越权升级。
    pub(crate) fn toggle_view_only_mode(&mut self, cx: &mut Context<Self>) {
        use nndesk_domain::AccessMode;
        if self.granted_access_mode == AccessMode::ViewOnly {
            self.show_banner_note("当前会话由被控端限定为仅观看权限，无法切回控制模式", cx);
            return;
        }
        if self.snapshot.access_mode == AccessMode::FullControl {
            self.release_input_guard(cx);
            self.local_view_only_override = true;
            self.snapshot.access_mode = AccessMode::ViewOnly;
            self.show_banner_note("已切换至观看模式（屏蔽远端键鼠输入）", cx);
        } else {
            self.local_view_only_override = false;
            self.snapshot.access_mode = self.granted_access_mode;
            self.input_bridge
                .set_capturing(self.capture_system_combos && self.is_streaming());
            self.show_banner_note("已恢复完全控制模式", cx);
        }
    }

    /// 切换捕获系统组合键（`NndeskRemoteCaptured` 作用域）开关。
    pub(crate) fn toggle_capture_system_combos(&mut self, cx: &mut Context<Self>) {
        self.capture_system_combos = !self.capture_system_combos;
        if !self.capture_system_combos {
            self.release_input_guard(cx);
        } else if self.can_control_remote() {
            self.input_bridge.set_capturing(true);
        }
        self.show_banner_note(
            if self.capture_system_combos {
                "已开启捕获系统组合键"
            } else {
                "已关闭捕获系统组合键"
            },
            cx,
        );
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

    /// 请求远端创建或激活超级屏虚拟显示器；仅桥接返回成功时返回 `true`，便于调用方安全同步选中态。
    pub(crate) fn request_virtual_display(
        &mut self,
        spec: VirtualDisplaySpec,
        cx: &mut Context<Self>,
    ) -> bool {
        self.close_control_center(cx);
        match self.bridge.request_virtual_display(spec) {
            Ok(()) => {
                self.show_banner_note(
                    format!(
                        "已请求虚拟显示器 {}×{} @ {}Hz",
                        spec.width, spec.height, spec.refresh_hz
                    ),
                    cx,
                );
                true
            }
            Err(err) => {
                self.show_banner_note(err, cx);
                false
            }
        }
    }

    /// 请求还原远端物理显示器拓扑，成功时将分辨率档位复位为自适应。
    pub(crate) fn restore_physical_displays(&mut self, cx: &mut Context<Self>) {
        self.close_control_center(cx);
        match self.bridge.restore_physical_displays() {
            Ok(()) => {
                self.resolution_preset = crate::session::ResolutionPreset::Auto;
                self.show_banner_note("已恢复物理显示器拓扑", cx);
            }
            Err(err) => self.show_banner_note(err, cx),
        }
    }

    /// 热更新串流画质、编码器、声音或外设策略并反馈真实结果；切换光标模式时重置相对锁鼠锚点。
    pub(crate) fn apply_profile(&mut self, profile: StreamProfile, cx: &mut Context<Self>) {
        let cursor_changed = self.snapshot.profile.cursor_mode != profile.cursor_mode;
        match self.bridge.update_profile(profile.clone()) {
            Ok(()) => {
                self.snapshot.profile = profile;
                if cursor_changed {
                    self.input_bridge.reset_relative_anchor();
                }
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

    /// 原子触发断开会话并可选执行断开前自动锁屏，消除前端串行发送的并发竞态。
    pub(crate) fn disconnect_session(&mut self, _reason: &str, cx: &mut Context<Self>) {
        self.release_input_guard(cx);
        let lock_before_disconnect = self.lock_on_disconnect && self.can_control_remote();
        if let Err(err) = self
            .bridge
            .disconnect_with_auto_lock(lock_before_disconnect)
        {
            self.show_banner_note(err, cx);
        }
    }

    /// 处理鼠标移动：桌面模式映射绝对归一化坐标，游戏锁鼠模式计算相对位移 `(dx, dy)` 并透传。
    pub(crate) fn handle_mouse_move(&mut self, position: Point<Pixels>, _cx: &mut Context<Self>) {
        if !self.is_streaming() || self.pending_power_confirm.is_some() {
            return;
        }
        if self.snapshot.profile.cursor_mode == CursorMode::GameRelativeLocked {
            if let Some((dx, dy)) = self.input_bridge.on_relative_mouse_move(
                f32::from(position.x),
                f32::from(position.y),
                self.snapshot.access_mode,
            ) {
                let _ = self.bridge.send_mouse_relative(dx, dy);
            }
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

    /// 处理在画布外抬起的鼠标按钮：仅释放曾经在画布内按下的拖拽按钮，绝不截断顶栏等外部 UI 点击事件冒泡。
    pub(crate) fn handle_mouse_button_out(
        &mut self,
        button: MouseButton,
        position: Point<Pixels>,
        _cx: &mut Context<Self>,
    ) {
        if !self.is_streaming() {
            return;
        }
        let coord = map_window_point(self, position);
        let display_id = self.snapshot.active_display_id.unwrap_or(0);
        if let Some(event) = self.input_bridge.on_mouse_button(
            button,
            KeyState::Released,
            display_id,
            coord,
            self.snapshot.access_mode,
        ) {
            let _ = self.bridge.send_reliable_input(event);
        }
    }

    /// 处理键盘按下：危险电源确认弹层或控制中心展开时优先服务本地交互，否则先检保留快捷键再透传远端。
    pub(crate) fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending_power_confirm.is_some() {
            let key = event.keystroke.key.to_ascii_lowercase();
            if matches!(key.as_str(), "escape" | "esc") {
                self.pending_power_confirm = None;
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }
        if (self.display_picker_open || self.security_popover_open)
            && matches!(
                event.keystroke.key.to_ascii_lowercase().as_str(),
                "escape" | "esc"
            )
        {
            self.display_picker_open = false;
            self.security_popover_open = false;
            cx.notify();
            cx.stop_propagation();
            return;
        }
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
