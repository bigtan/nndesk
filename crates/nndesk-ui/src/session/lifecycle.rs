//! 远程桌面会话窗口的帧推送、光标更新、系统控制回执消费、快照同步与轻状态 Toast 生命周期管理。
//!
//! 拆离自 `session/mod.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::{App, Bounds, Context, Pixels, Window};
use nndesk_application::{
    CursorShapeUpdate, MacKeyMapping, ViewerSessionSnapshot,
    ports::media::{DecodedFrame, VirtualDisplaySpec},
};
use nndesk_domain::{AccessMode, SessionPhase};

use crate::{
    bridge::{SessionCommandBridge, SystemControlAck},
    session::{
        RemoteSessionView, ResolutionPreset,
        capabilities::{
            BannerTone, ControlCapabilityDecision, CustomCursorGateInput,
            SYSTEM_CONTROL_ACK_TIMEOUT, SessionFeature, evaluate_custom_cursor_render,
            evaluate_feature_capability, resolve_local_display_spec,
            sync_input_bridge_from_snapshot,
        },
        display_resolution_model::{
            DisplayResolutionMode, commit_resolution_transition, rollback_resolution_transition,
            rollback_resolution_transition_if_expired, sync_baseline_display_resolutions,
        },
        uipi_elevation_model::is_passive_uipi_block_probe,
        video_canvas::ViewportGeometry,
    },
};

impl RemoteSessionView {
    /// 以零拷贝所有权方式推送最新解码 BGRA 帧到画布缓存，并返回共享 `Arc<RenderImage>` 供按需截屏复用。
    pub fn push_decoded_frame_owned(
        &mut self,
        frame: DecodedFrame,
        cx: &mut Context<Self>,
    ) -> Option<Arc<gpui_pre::RenderImage>> {
        match self.frame_store.push_decoded_frame_owned(frame) {
            Ok(image) => {
                cx.notify();
                Some(image)
            }
            Err(err) => {
                self.show_error_banner(err, cx);
                None
            }
        }
    }

    /// 推送最新解码 BGRA 帧到画布缓存，旧帧自动排队等待下一帧 `window.drop_image(...)` 回收。
    pub fn push_decoded_frame(&mut self, frame: &DecodedFrame, cx: &mut Context<Self>) {
        if let Err(err) = self.frame_store.push_decoded_frame(frame) {
            self.show_error_banner(err, cx);
            return;
        }
        cx.notify();
    }

    /// 消费来自 Plane 0 的 `CursorShapeUpdate`（RGBA32 + 热点），更新 0ms 本地硬件光标叠加层。
    pub fn push_cursor_shape(&mut self, update: &CursorShapeUpdate, cx: &mut Context<Self>) {
        if let Err(err) = self.cursor_overlay.apply_update(update) {
            self.show_error_banner(err, cx);
            return;
        }
        self.sync_local_cursor_visibility();
        cx.notify();
    }

    /// 消费被控端返回的 `ControlMessage::SystemControlAck` 真实回执，仅以真实 Ack 更新开关状态。
    ///
    /// 设计原因与约束：
    /// - `InputElevationRequired` 经由 `uipi_elevation.consume_ack` 过滤被动 `SendInput / UIPI` 阻断探测包，
    ///   杜绝远端等待确认 UAC 期间鼠标移动 1px 误消费在途标志或误弹红色失败 Toast；
    /// - `DisplayMode` 与 `VirtualDisplay` 回执成功时提交目标模式至最新活跃屏，拒绝时立即精确回滚至切换前模式；
    /// - 收到 `displays_restored` 时重置分辨率模式至 `FollowRemote` 并标记待下一帧物理拓扑到达时刷新基线分辨率。
    pub fn apply_system_control_ack(&mut self, ack: SystemControlAck, cx: &mut Context<Self>) {
        let outcome = if matches!(
            ack.action,
            nndesk_application::SystemControlKind::InputElevationRequired
                | nndesk_application::SystemControlKind::EnableHostService
                | nndesk_application::SystemControlKind::HostServiceTakeover
        ) {
            if ack.accepted {
                self.uac_secure_desktop_warning = false;
                self.uac_warning_dismissed = false;
            } else if is_passive_uipi_block_probe(&ack) {
                self.set_uac_secure_desktop_warning(true, cx);
            }
            self.uipi_elevation.consume_ack(&ack)
        } else {
            self.control_ack.apply_ack(&ack)
        };
        if matches!(
            ack.action,
            nndesk_application::SystemControlKind::DisplayMode
                | nndesk_application::SystemControlKind::VirtualDisplay
        ) {
            if ack.accepted {
                let active_id = self.snapshot.active_display_id.unwrap_or(0);
                commit_resolution_transition(
                    &mut self.display_resolution_modes,
                    &mut self.pending_resolution_transition,
                    active_id,
                );
            } else {
                let _ = rollback_resolution_transition(
                    &mut self.display_resolution_modes,
                    &mut self.adaptive_window_resolution,
                    &mut self.last_adaptive_target,
                    &mut self.pending_resolution_transition,
                );
            }
        }
        if outcome.virtual_display_accepted {
            if let Some(preset) = self.pending_virtual_display_preset.take() {
                self.resolution_preset = preset;
            }
        } else if matches!(
            ack.action,
            nndesk_application::SystemControlKind::VirtualDisplay
                | nndesk_application::SystemControlKind::AttachVirtualDisplay
                | nndesk_application::SystemControlKind::DetachVirtualDisplay
        ) {
            self.pending_virtual_display_preset = None;
        }
        if outcome.displays_restored {
            self.resolution_preset = ResolutionPreset::Auto;
            self.pending_virtual_display_preset = None;
            self.adaptive_window_resolution = false;
            self.last_adaptive_target = None;
            self.pending_resolution_transition = None;
            self.display_resolution_modes.clear();
            self.refresh_baseline_on_next_snapshot = true;
        }
        if !outcome.message.trim().is_empty() {
            self.show_banner_with_tone(outcome.tone, outcome.message, cx);
        } else {
            cx.notify();
        }
    }

    /// 批量拉取并应用桥接队列中待处理的 `SystemControlAck` 回执，巡检 8 秒分辨率回滚与 30 秒提权超时。
    pub fn drain_and_apply_system_control_acks(&mut self, cx: &mut Context<Self>) {
        let polled_acks = self.bridge.poll_system_control_acks();
        for ack in polled_acks {
            self.apply_system_control_ack(ack, cx);
        }
        self.expire_stale_pending_acks(cx);
        let now = Instant::now();
        if rollback_resolution_transition_if_expired(
            &mut self.display_resolution_modes,
            &mut self.adaptive_window_resolution,
            &mut self.last_adaptive_target,
            &mut self.pending_resolution_transition,
            now,
            SYSTEM_CONTROL_ACK_TIMEOUT,
        ) {
            cx.notify();
        }
        if let Some(outcome) = self.uipi_elevation.expire_if_timed_out(now) {
            self.show_banner_with_tone(outcome.tone, outcome.message, cx);
        }
    }

    /// 热更新会话的跨平台 macOS 修饰键映射配置。
    pub fn set_mac_key_mapping(&mut self, mapping: MacKeyMapping) {
        self.input_bridge.set_mac_key_mapping(mapping);
    }

    /// 返回当前会话生效的跨平台 macOS 修饰键映射配置。
    pub const fn mac_key_mapping(&self) -> MacKeyMapping {
        self.input_bridge.mac_key_mapping()
    }

    /// 按当前快照的 `remote_os` 与 `remote_capabilities` 判定指定功能是否支持。
    pub fn feature_capability(&self, feature: SessionFeature) -> ControlCapabilityDecision {
        evaluate_feature_capability(
            feature,
            self.snapshot.remote_os,
            self.snapshot.remote_capabilities.as_ref(),
        )
    }

    /// 接收应用层推送的最新只读会话快照，同步修饰键映射，并在发生 4:4:4/HDR 硬件互斥降级时主动弹 Toast 提示。
    ///
    /// 设计约束（GPU/CPU 节能）：
    /// - 仅在快照视觉字段（阶段、分辨率、遥测有效展示位、端口规则、设备名或整秒计时）实际发生变化时调用 `cx.notify()`，
    ///   杜绝 240ms 空闲轮询持续触发 GPUI Metal/DX12 重绘。
    pub fn apply_snapshot(&mut self, next: ViewerSessionSnapshot, cx: &mut Context<Self>) {
        let mut ui_changed = false;
        let gen_changed = next.generation != self.snapshot.generation;
        let left_streaming =
            self.snapshot.phase == SessionPhase::Streaming && next.phase != SessionPhase::Streaming;
        if gen_changed || left_streaming {
            self.reset_os_input_hooks();
            self.release_input_guard(cx);
            ui_changed = true;
        }
        if gen_changed {
            self.started_at = Instant::now();
            self.frozen_elapsed_secs = None;
            self.last_notified_elapsed_secs = None;
            self.control_ack.reset_for_new_session();
            self.pending_virtual_display_preset = None;
            self.adaptive_window_resolution = false;
            self.last_adaptive_target = None;
            self.baseline_display_resolutions.clear();
            self.refresh_baseline_on_next_snapshot = false;
            self.display_resolution_modes.clear();
            self.pending_resolution_transition = None;
            self.display_modes_requested_for = None;
            self.uac_secure_desktop_warning = false;
            self.uac_warning_dismissed = false;
            self.uipi_elevation.reset();
            self.last_negotiation_reasons.clear();
            self.close_topbar_popovers();
            ui_changed = true;
        } else if next.phase.is_terminal() {
            if self.close_topbar_popovers() {
                ui_changed = true;
            }
            if self.frozen_elapsed_secs.is_none() {
                self.frozen_elapsed_secs = Some(self.started_at.elapsed().as_secs());
                ui_changed = true;
            }
        } else if self.frozen_elapsed_secs.is_some() {
            self.started_at = Instant::now();
            self.frozen_elapsed_secs = None;
            self.last_notified_elapsed_secs = None;
            ui_changed = true;
        }
        if self.granted_access_mode != next.access_mode {
            self.granted_access_mode = next.access_mode;
            ui_changed = true;
        }
        if (next.phase != self.snapshot.phase || gen_changed) && self.reconnect_in_flight {
            self.reconnect_in_flight = false;
            ui_changed = true;
        }
        if self.force_relay_enabled != next.force_relay {
            self.force_relay_enabled = next.force_relay;
            ui_changed = true;
        }
        if let Some(host_name) = next.remote_host_name.as_deref()
            && !host_name.is_empty()
            && self.device_name != host_name
            && (nndesk_application::is_placeholder_device_name(&self.device_name)
                || self.device_name == self.snapshot.target_endpoint.short_label())
        {
            self.device_name = host_name.to_owned();
            ui_changed = true;
        }
        let adjustment_toast = next
            .negotiated
            .as_ref()
            .filter(|neg| {
                !neg.adjustment_reasons.is_empty()
                    && neg.adjustment_reasons != self.last_negotiation_reasons
            })
            .map(|neg| neg.adjustment_reasons.clone());
        let prev_active_id = self.snapshot.active_display_id.unwrap_or(0);
        let mut effective_next = next;
        if self.local_view_only_override {
            effective_next.access_mode = AccessMode::ViewOnly;
        }
        if !viewer_snapshot_visibly_equal(&self.snapshot, &effective_next) {
            ui_changed = true;
        }
        self.snapshot = effective_next;
        let next_active_id = self.snapshot.active_display_id.unwrap_or(0);
        // 仅当确实存在在途分辨率切换（例如超物理上限自动回退超级屏产生新 `display_id`）时才迁移旧屏模式，
        // 避免用户普通点击顶栏切到新建扩展虚拟屏时偷走物理屏显式分辨率记录。
        if next_active_id != prev_active_id
            && self.pending_resolution_transition.is_some()
            && !self.display_resolution_modes.contains_key(&next_active_id)
            && let Some(new_disp) = self
                .snapshot
                .displays
                .iter()
                .find(|d| d.id == next_active_id)
            && new_disp.is_virtual
            && let Some(prev_mode) = self.display_resolution_modes.remove(&prev_active_id)
            && matches!(
                prev_mode,
                DisplayResolutionMode::FollowLocal | DisplayResolutionMode::Custom { .. }
            )
        {
            self.display_resolution_modes
                .insert(next_active_id, prev_mode);
            ui_changed = true;
        }
        let saw_physical = sync_baseline_display_resolutions(
            &mut self.baseline_display_resolutions,
            &self.snapshot.displays,
            self.refresh_baseline_on_next_snapshot,
        );
        if self.refresh_baseline_on_next_snapshot && saw_physical {
            self.refresh_baseline_on_next_snapshot = false;
        }
        sync_input_bridge_from_snapshot(
            &mut self.input_bridge,
            self.bridge.as_ref(),
            &self.snapshot,
            self.snapshot.access_mode,
            self.capture_system_combos,
        );
        if self.port_forward_modal_open {
            let next_rules = self.bridge.port_forward_rules();
            if next_rules != self.port_forward_rules {
                self.port_forward_rules = next_rules;
                ui_changed = true;
            }
        }
        self.sync_local_cursor_visibility();
        let current_elapsed = self
            .frozen_elapsed_secs
            .unwrap_or_else(|| self.started_at.elapsed().as_secs());
        if self.last_notified_elapsed_secs != Some(current_elapsed) {
            self.last_notified_elapsed_secs = Some(current_elapsed);
            ui_changed = true;
        }
        if let Some(reasons) = adjustment_toast {
            self.last_negotiation_reasons = reasons.clone();
            self.show_banner_with_tone(BannerTone::Info, reasons.join("；"), cx);
        } else if ui_changed {
            cx.notify();
        }
    }

    /// 返回当前会话是否处于活跃推流阶段。
    pub fn is_streaming(&self) -> bool {
        self.snapshot.phase == SessionPhase::Streaming
    }

    /// 返回当前是否允许向远端注入键鼠输入（仅推流中且为完全控制模式）。
    pub fn can_control_remote(&self) -> bool {
        self.snapshot.phase == SessionPhase::Streaming
            && self.snapshot.access_mode == AccessMode::FullControl
    }

    /// 返回当前画布是否存在遮挡型本地菜单或确认弹窗。
    pub(crate) fn has_blocking_overlay(&self) -> bool {
        self.control_center.open
            || self.active_topbar_popover.is_some()
            || self.pending_power_confirm.is_some()
            || self.port_forward_modal_open
    }

    /// 判断当前是否应在画布内叠加绘制 0ms 远端硬件光标并隐藏冗余本地系统光标。
    pub fn should_render_custom_cursor(&self) -> bool {
        if !self.bridge.supports_local_cursor_hiding() {
            return false;
        }
        evaluate_custom_cursor_render(CustomCursorGateInput {
            supports_local_cursor_hiding: true,
            is_streaming: self.is_streaming(),
            cursor_mode: self.snapshot.profile.cursor_mode,
            cursor_overlay_active: self.cursor_overlay.is_active(),
            has_blocking_overlay: self.has_blocking_overlay(),
            canvas_size: self
                .canvas_bounds
                .map(|b| (f32::from(b.size.width), f32::from(b.size.height))),
            pointer_canvas: self.local_pointer_canvas,
            remote_resolution: self.effective_resolution(),
            scale_mode: self.scale_mode,
            window_scale_factor: self.window_scale_factor,
            native_scroll: self.native_scroll,
        })
    }

    /// 返回当前有效远端画面分辨率：优先取已解码帧真实尺寸，否则回退到协商/遥测尺寸。
    pub fn effective_resolution(&self) -> (u32, u32) {
        let frame_res = self.frame_store.resolution();
        if frame_res.0 > 0 && frame_res.1 > 0 {
            return frame_res;
        }
        if let Some(neg) = &self.snapshot.negotiated
            && neg.width > 0
            && neg.height > 0
        {
            return (neg.width, neg.height);
        }
        if self.snapshot.telemetry.width > 0 && self.snapshot.telemetry.height > 0 {
            return (
                self.snapshot.telemetry.width,
                self.snapshot.telemetry.height,
            );
        }
        (1920, 1080)
    }

    /// 将当前会话已运行时长格式化为 `HH:MM:SS` 等宽计时字符串。
    pub fn formatted_elapsed(&self) -> String {
        let total = self
            .frozen_elapsed_secs
            .unwrap_or_else(|| self.started_at.elapsed().as_secs());
        let hours = total / 3600;
        let minutes = (total % 3600) / 60;
        let seconds = total % 60;
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    }

    /// 更新画布最新逻辑像素边界与 DPI 倍率，钳制 1:1 滚动偏移并在开启自适应窗口时防抖同步远端分辨率。
    pub(crate) fn update_canvas_bounds(
        &mut self,
        bounds: Bounds<Pixels>,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) {
        self.canvas_bounds = Some(bounds);
        self.window_scale_factor = scale_factor;
        let logical_w = f32::from(bounds.size.width);
        let logical_h = f32::from(bounds.size.height);
        let res = self.effective_resolution();
        self.native_scroll = ViewportGeometry::clamp_native_scroll_with_scale(
            logical_w,
            logical_h,
            res.0,
            res.1,
            scale_factor,
            self.native_scroll,
        );
        self.schedule_adaptive_window_resize(logical_w, logical_h, scale_factor, cx);
        self.sync_local_cursor_visibility();
        cx.notify();
    }

    /// 展示短时自动消失的底部轻状态反馈（默认成功态）。
    pub(crate) fn show_banner_note(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.show_banner_with_tone(BannerTone::Success, message, cx);
    }

    /// 展示短时自动消失的错误/拒绝告警 Toast。
    pub(crate) fn show_error_banner(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.show_banner_with_tone(BannerTone::Error, message, cx);
    }

    /// 展示携带明确语义色级别的底部轻提示条。
    pub(crate) fn show_banner_with_tone(
        &mut self,
        tone: BannerTone,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.banner_generation = self.banner_generation.saturating_add(1);
        let generation = self.banner_generation;
        self.banner_note = Some((generation, tone, message.into()));
        let duration = if tone == BannerTone::Error {
            Duration::from_millis(3400)
        } else {
            Duration::from_millis(2400)
        };
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            let _ = this.update(cx, |view, cx| {
                if view
                    .banner_note
                    .as_ref()
                    .is_some_and(|(g, _, _)| *g == generation)
                {
                    view.banner_note = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
}

/// 综合桥接注入与当前窗口显示器属性解析真实本机屏幕规格。
pub(crate) fn resolve_window_local_display_spec(
    bridge: &dyn SessionCommandBridge,
    window: &Window,
    cx: &App,
) -> VirtualDisplaySpec {
    let display = window.display(cx);
    let logical_size = display.as_ref().map(|d| {
        let bounds = d.bounds();
        (f32::from(bounds.size.width), f32::from(bounds.size.height))
    });
    let refresh_hz = display
        .as_ref()
        .and_then(|d| d.refresh_interval())
        .and_then(|interval| {
            let secs = interval.as_secs_f64();
            (secs > 0.0).then(|| (1.0 / secs).round() as u16)
        });
    resolve_local_display_spec(
        bridge.local_display_spec(),
        logical_size,
        window.scale_factor(),
        refresh_hz,
    )
}

/// 比较两份 `ViewerSessionSnapshot` 的所有 UI 展示相关字段（遥测浮点按界面展示精度量化），
/// 避免未发生任何可见变化的轮询滴答触发无意义的 GPUI 重绘。
fn viewer_snapshot_visibly_equal(a: &ViewerSessionSnapshot, b: &ViewerSessionSnapshot) -> bool {
    a.session_id == b.session_id
        && a.generation == b.generation
        && a.phase == b.phase
        && a.target_endpoint == b.target_endpoint
        && a.access_mode == b.access_mode
        && a.profile == b.profile
        && a.negotiated == b.negotiated
        && a.displays == b.displays
        && a.active_display_id == b.active_display_id
        && a.subscribed_displays == b.subscribed_displays
        && a.force_relay == b.force_relay
        && a.remote_os == b.remote_os
        && a.remote_host_name == b.remote_host_name
        && a.remote_capabilities == b.remote_capabilities
        && a.last_error == b.last_error
        && a.telemetry.path_kind == b.telemetry.path_kind
        && a.telemetry.rtt_ms == b.telemetry.rtt_ms
        && a.telemetry.e2e_est_ms == b.telemetry.e2e_est_ms
        && a.telemetry.bitrate_kbps == b.telemetry.bitrate_kbps
        && a.telemetry.width == b.telemetry.width
        && a.telemetry.height == b.telemetry.height
        && a.telemetry.codec == b.telemetry.codec
        && a.telemetry.hw_accelerated == b.telemetry.hw_accelerated
        && a.telemetry.chroma == b.telemetry.chroma
        && a.telemetry.remote_addr == b.telemetry.remote_addr
        && a.telemetry.local_addr == b.telemetry.local_addr
        && (a.telemetry.encode_ms * 10.0).round() as i64
            == (b.telemetry.encode_ms * 10.0).round() as i64
        && (a.telemetry.decode_ms * 10.0).round() as i64
            == (b.telemetry.decode_ms * 10.0).round() as i64
        && a.telemetry.fps.round() as i64 == b.telemetry.fps.round() as i64
        && (a.telemetry.packet_loss_pct * 10.0).round() as i64
            == (b.telemetry.packet_loss_pct * 10.0).round() as i64
}
