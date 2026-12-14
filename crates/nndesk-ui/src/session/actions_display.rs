//! 远程桌面会话窗口的显示器切换、多屏分窗/合并、自适应窗口与缩放控制命令。
//!
//! 虚拟显示器创建/移除/恢复动作拆离至 `actions_virtual_display.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

#[path = "actions_virtual_display.rs"]
mod virtual_display;

use std::time::Duration;

use gpui_kit::Context;

use crate::session::{
    RemoteSessionView, ResolutionPreset,
    capabilities::{BannerTone, SessionFeature, compute_adaptive_resolution_target},
    display_resolution_model::DisplayResolutionMode,
    video_canvas::ScaleMode,
};

/// 自适应当前窗口分辨率调整的防抖等待时长（350ms），避免拖拽缩放窗口时高频刷屏切分辨率。
const ADAPTIVE_RESIZE_DEBOUNCE: Duration = Duration::from_millis(350);

impl RemoteSessionView {
    /// 统一校验显示器控制功能能力并在不支持时弹出明确中文提示，消除各命令入口重复样板代码。
    pub(super) fn require_display_feature(
        &mut self,
        feature: SessionFeature,
        fallback: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let decision = self.feature_capability(feature);
        if decision.enabled {
            return true;
        }
        let reason = decision
            .disabled_reason
            .unwrap_or_else(|| fallback.to_owned());
        self.show_error_banner(reason, cx);
        false
    }

    /// 切换至指定显示器并通知底层编排器。
    pub(crate) fn select_display(&mut self, display_id: u16, cx: &mut Context<Self>) {
        match self.bridge.switch_display(display_id) {
            Ok(()) => {
                self.snapshot.active_display_id = Some(display_id);
                self.display_modes_requested_for = None;
                cx.notify();
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 按方向偏移量轮询切换远端显示器（`forward = false` 切上一屏，`true` 切下一屏）。
    fn switch_display_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let len = self.snapshot.displays.len();
        if len <= 1 {
            self.show_banner_with_tone(BannerTone::Info, "远端当前仅探测到单个显示器", cx);
            return;
        }
        let current = self.snapshot.active_display_id.unwrap_or(0);
        let idx = self
            .snapshot
            .displays
            .iter()
            .position(|d| d.id == current)
            .unwrap_or(0);
        let target_idx = if forward {
            (idx + 1) % len
        } else {
            (idx + len - 1) % len
        };
        let target_id = self.snapshot.displays[target_idx].id;
        self.select_display(target_id, cx);
    }

    /// 轮询切换到上一个可用远端显示器（对应 `Ctrl+Alt+←` / `Ctrl+Alt+[` / `⌃⌥←`）。
    pub(crate) fn switch_prev_display(&mut self, cx: &mut Context<Self>) {
        self.switch_display_step(false, cx);
    }

    /// 轮询切换到下一个可用远端显示器（对应 `Ctrl+Alt+→` / `Ctrl+Alt+]` / `⌃⌥→`）。
    pub(crate) fn switch_next_display(&mut self, cx: &mut Context<Self>) {
        self.switch_display_step(true, cx);
    }

    /// 将指定显示器页签拆分为共享同一底层连接的独立副屏窗口。
    pub(crate) fn detach_display_to_window(&mut self, display_id: u16, cx: &mut Context<Self>) {
        match self.bridge.detach_display_window(display_id) {
            Ok(()) => self.show_banner_note("已将该屏幕拆分为独立副屏窗口", cx),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 将指定独立副屏窗口关闭并合并回主远控窗口页签。
    pub(crate) fn merge_display_to_main_window(&mut self, display_id: u16, cx: &mut Context<Self>) {
        match self.bridge.merge_display_window(display_id) {
            Ok(()) => self.show_banner_note("已将副屏合并回主远控窗口", cx),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 打开「显示屏」子菜单时按需请求当前活跃显示器的真实可选分辨率列表。
    pub(crate) fn request_display_modes_if_needed(&mut self) {
        let active_id = self.snapshot.active_display_id.unwrap_or(0);
        if self.display_modes_requested_for == Some(active_id) {
            return;
        }
        if !self
            .feature_capability(SessionFeature::DisplayModeSwitch)
            .enabled
        {
            return;
        }
        if self.bridge.request_display_modes(active_id).is_ok() {
            self.display_modes_requested_for = Some(active_id);
        }
    }

    /// 启用「自适应当前窗口」分辨率模式并立即按当前画布物理尺寸向远端下发一次分辨率调整。
    pub(crate) fn enable_adaptive_window_resolution(&mut self, cx: &mut Context<Self>) {
        if !self.require_display_feature(
            SessionFeature::DisplayModeSwitch,
            "远端暂不支持动态切换分辨率",
            cx,
        ) {
            return;
        }
        let active_id = self.snapshot.active_display_id.unwrap_or(0);
        self.resolution_preset = ResolutionPreset::Auto;
        self.scale_mode = ScaleMode::Fit;
        self.native_scroll = (0.0, 0.0);

        if let Some(bounds) = self.canvas_bounds
            && let Some((target_w, target_h)) = compute_adaptive_resolution_target(
                f32::from(bounds.size.width),
                f32::from(bounds.size.height),
                self.window_scale_factor,
                None,
            )
        {
            let fps = self.snapshot.profile.target_fps;
            if self.send_display_mode_request(active_id, target_w, target_h, fps, cx) {
                self.record_pending_resolution_mode(
                    active_id,
                    DisplayResolutionMode::AdaptiveWindow,
                    cx,
                );
                self.last_adaptive_target = Some((target_w, target_h));
            }
        } else {
            self.adaptive_window_resolution = true;
            self.last_adaptive_target = None;
            self.display_resolution_modes
                .insert(active_id, DisplayResolutionMode::AdaptiveWindow);
            self.show_banner_note("已开启自适应当前窗口分辨率", cx);
        }
    }

    /// 画布物理尺寸变化超过阈值时，以 350ms 防抖将新尺寸同步至远端显示器。
    pub(crate) fn schedule_adaptive_window_resize(
        &mut self,
        logical_w: f32,
        logical_h: f32,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) {
        if !self.adaptive_window_resolution || !self.is_streaming() {
            return;
        }
        let Some((target_w, target_h)) = compute_adaptive_resolution_target(
            logical_w,
            logical_h,
            scale_factor,
            self.last_adaptive_target,
        ) else {
            return;
        };
        self.adaptive_resize_generation = self.adaptive_resize_generation.wrapping_add(1);
        let generation = self.adaptive_resize_generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(ADAPTIVE_RESIZE_DEBOUNCE)
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.adaptive_window_resolution
                    || view.adaptive_resize_generation != generation
                    || !view.is_streaming()
                {
                    return;
                }
                view.last_adaptive_target = Some((target_w, target_h));
                let active_id = view.snapshot.active_display_id.unwrap_or(0);
                let fps = view.snapshot.profile.target_fps;
                let _ = view.send_display_mode_request(active_id, target_w, target_h, fps, cx);
            });
        })
        .detach();
    }

    /// 切换为「跟随当前显示屏」：关闭自适应窗口模式并按本机物理屏规格调整远端分辨率。
    pub(crate) fn follow_local_display_resolution(&mut self, cx: &mut Context<Self>) {
        if !self.require_display_feature(
            SessionFeature::DisplayModeSwitch,
            "远端暂不支持动态切换分辨率",
            cx,
        ) {
            return;
        }
        let active_id = self.snapshot.active_display_id.unwrap_or(0);
        let spec = self.local_display_spec;
        if self.send_display_mode_request(active_id, spec.width, spec.height, spec.refresh_hz, cx) {
            self.record_pending_resolution_mode(active_id, DisplayResolutionMode::FollowLocal, cx);
        }
    }

    /// 跟随被控端原始分辨率：还原临时虚拟屏与隐私遮蔽屏，同时保留宿主机常驻虚拟屏。
    pub(crate) fn follow_remote_native_resolution(&mut self, cx: &mut Context<Self>) {
        self.send_display_restore(false, "正在恢复被控端原始分辨率配置…", cx);
    }

    /// 切换至「其他分辨率」列表中的指定模式，并登记带回滚快照的自定义分辨率在途态。
    pub(crate) fn apply_remote_display_mode(
        &mut self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
        cx: &mut Context<Self>,
    ) {
        if self.send_display_mode_request(display_id, width, height, refresh_hz, cx) {
            self.record_pending_resolution_mode(
                display_id,
                DisplayResolutionMode::Custom { width, height },
                cx,
            );
        }
    }

    /// 下发远端显示器分辨率与刷新率切换请求，启动 8 秒 Ack 超时守护并返回是否成功发出。
    ///
    /// 设计原因：仅在桥接发送成功时才返回 `true` 供上层推进菜单选中模式，避免发送失败时 UI 乐观伪造勾选态。
    fn send_display_mode_request(
        &mut self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
        cx: &mut Context<Self>,
    ) -> bool {
        match self
            .bridge
            .set_display_mode(display_id, width, height, refresh_hz)
        {
            Ok(()) => {
                self.control_ack.begin_display_mode();
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    format!("正在切换分辨率至 {width} × {height}…"),
                    cx,
                );
                true
            }
            Err(err) => {
                self.show_error_banner(err, cx);
                false
            }
        }
    }

    /// 调整远端指定显示器的系统 DPI 缩放比例（`100% – 300%`）。
    pub(crate) fn apply_remote_display_scale(
        &mut self,
        display_id: u16,
        scale_percent: u16,
        cx: &mut Context<Self>,
    ) {
        if !self.require_display_feature(
            SessionFeature::DisplayScaleSwitch,
            "远端暂不支持调整缩放比例",
            cx,
        ) {
            return;
        }
        match self.bridge.set_display_scale(display_id, scale_percent) {
            Ok(()) => {
                self.control_ack.begin_display_scale();
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    format!("正在调整远端缩放为 {scale_percent}%…"),
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }
}
