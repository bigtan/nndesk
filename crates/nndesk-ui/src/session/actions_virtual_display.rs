//! 远程桌面会话窗口虚拟显示器创建、移除与物理拓扑还原动作子模块（拆离自 `actions_display.rs` 保持 `<500` 行）。
//!
//! @author kongweiguang

use gpui_kit::{Context, Window};
use nndesk_application::ports::media::VirtualDisplaySpec;
use nndesk_domain::{
    MAX_EXTEND_VIRTUAL_DISPLAYS, MAX_TOTAL_DISPLAYS, VirtualDisplayControlModel,
    VirtualDisplayLifetime, VirtualDisplayMode,
};

use crate::session::{
    RemoteSessionView, ResolutionPreset,
    capabilities::{
        BannerTone, SessionFeature, VIRTUAL_DISPLAY_ACK_TIMEOUT, VirtualDisplayOpKind,
        resolve_default_virtual_display_spec,
    },
    capture_policy::can_restore_physical_displays,
    display_resolution_model::DisplayResolutionMode,
    topbar::{is_exclusive_in_topology, resolve_virtual_close_button_state},
};

impl RemoteSessionView {
    /// 读取被控端下发的虚拟显示器驱动控制模型（未知/旧宿主默认回退 `CountBasedPool`）。
    pub(crate) fn virtual_display_control_model(&self) -> VirtualDisplayControlModel {
        self.snapshot
            .remote_capabilities
            .as_ref()
            .map(|caps| caps.virtual_display_control_model)
            .unwrap_or_default()
    }

    /// 互斥检查当前是否存在在途虚拟显示器操作，防止并发指令导致宿主机拓扑冲突。
    pub(super) fn virtual_display_busy(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(message) = self.control_ack.virtual_display_wait_message() else {
            return false;
        };
        self.show_banner_with_tone(BannerTone::Info, message, cx);
        true
    }

    /// 请求宿主机按能力感知的安全默认规格（纯软编默认 `1920×1080@60Hz`）新建临时扩展虚拟屏。
    pub(crate) fn create_next_virtual_display(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let spec = resolve_default_virtual_display_spec(
            self.local_display_spec,
            self.snapshot.telemetry.host_hw_encode,
        );
        self.create_virtual_display_with_spec(spec, window, cx);
    }

    /// 按显式指定规格请求宿主机新建一块临时扩展虚拟显示器（由宿主机权威分配设备与编号）。
    pub(crate) fn create_virtual_display_with_spec(
        &mut self,
        spec: VirtualDisplaySpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.dismiss_open_menus_with_focus(window, cx) {
            self.restore_canvas_capture_state(window, cx);
        }
        if !self.require_display_feature(
            SessionFeature::VirtualDisplay,
            "远端不支持扩展虚拟显示器",
            cx,
        ) {
            return;
        }
        if self.virtual_display_busy(cx) {
            return;
        }
        let displays = &self.snapshot.displays;
        if displays.len() >= MAX_TOTAL_DISPLAYS {
            self.show_error_banner(
                format!("远端屏幕总数已达上限（最多 {MAX_TOTAL_DISPLAYS} 块屏幕）"),
                cx,
            );
            return;
        }
        let active_virtual_count = displays.iter().filter(|d| d.is_virtual).count();
        if active_virtual_count >= MAX_EXTEND_VIRTUAL_DISPLAYS {
            self.show_error_banner(
                format!(
                    "虚拟屏数量已达上限（最多 {MAX_EXTEND_VIRTUAL_DISPLAYS} 块），可先移除不需要的虚拟屏"
                ),
                cx,
            );
            return;
        }
        let control_model = self.virtual_display_control_model();
        match self.bridge.create_virtual_display(
            spec.width,
            spec.height,
            spec.refresh_hz,
            VirtualDisplayMode::Extend,
            false,
        ) {
            Ok(()) => {
                self.control_ack
                    .begin_virtual_display_op(VirtualDisplayOpKind::CreateExtend);
                self.schedule_virtual_display_ack_timeout_check(cx);
                let msg = if control_model == VirtualDisplayControlModel::CountBasedPool {
                    format!(
                        "正在新建虚拟屏（{}×{} @ {}Hz · 计数池模式将同步刷新拓扑），等待被控端确认…",
                        spec.width, spec.height, spec.refresh_hz
                    )
                } else {
                    format!(
                        "正在新建虚拟屏（{}×{} @ {}Hz），等待被控端确认…",
                        spec.width, spec.height, spec.refresh_hz
                    )
                };
                self.show_banner_with_tone(BannerTone::Info, msg, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 移除指定 `display_id` 的虚拟显示器（按宿主机标注校验 `removable` 与 `Resident` 显式授权）。
    pub(crate) fn remove_virtual_display(
        &mut self,
        display_id: u16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore_canvas_capture_state(window, cx);
        let control_model = self.virtual_display_control_model();
        let descriptor = self
            .snapshot
            .displays
            .iter()
            .find(|d| d.id == display_id)
            .cloned();
        let (device_name, allow_resident) = match descriptor.as_ref() {
            Some(disp) => {
                let is_exclusive = is_exclusive_in_topology(disp, &self.snapshot.displays);
                let close_state =
                    resolve_virtual_close_button_state(disp, is_exclusive, control_model);
                if !close_state.enabled {
                    self.show_banner_with_tone(BannerTone::Info, close_state.tooltip, cx);
                    return;
                }
                let name = (!disp.name.trim().is_empty()).then(|| disp.name.clone());
                let resident = disp.virtual_lifetime == Some(VirtualDisplayLifetime::Resident);
                (name, resident)
            }
            None => (None, false),
        };
        if self.virtual_display_busy(cx) {
            return;
        }
        match self
            .bridge
            .remove_virtual_display(display_id, device_name, allow_resident)
        {
            Ok(()) => {
                self.control_ack
                    .begin_virtual_display_op(VirtualDisplayOpKind::Remove);
                self.schedule_virtual_display_ack_timeout_check(cx);
                let msg = match (allow_resident, control_model) {
                    (true, VirtualDisplayControlModel::CountBasedPool) => {
                        "正在移除常驻虚拟屏（计数池模式将刷新虚拟屏拓扑），等待被控端确认…"
                    }
                    (true, VirtualDisplayControlModel::IndexedPerMonitor) => {
                        "正在移除选中的常驻虚拟屏，等待被控端确认…"
                    }
                    (false, VirtualDisplayControlModel::CountBasedPool) => {
                        "正在销毁虚拟屏（计数池模式将刷新虚拟屏拓扑），等待被控端确认…"
                    }
                    (false, VirtualDisplayControlModel::IndexedPerMonitor) => {
                        "正在销毁选中的虚拟显示器，等待被控端确认…"
                    }
                };
                self.show_banner_with_tone(BannerTone::Info, msg, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 下发物理拓扑恢复指令（串行互斥保护，禁止在其它虚拟屏操作在途时并发下发）。
    pub(super) fn send_display_restore(
        &mut self,
        include_resident: bool,
        message: &'static str,
        cx: &mut Context<Self>,
    ) {
        if self.virtual_display_busy(cx) {
            return;
        }
        match self.bridge.restore_physical_displays(include_resident) {
            Ok(()) => {
                self.pending_virtual_display_preset = None;
                self.control_ack
                    .begin_virtual_display_op(VirtualDisplayOpKind::Restore { include_resident });
                self.schedule_virtual_display_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, message, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 请求宿主机创建独占或扩展虚拟屏，受同一互斥锁保护并在 8 秒 Ack 超时内自动回滚分辨率模式。
    pub(crate) fn request_virtual_display(
        &mut self,
        spec: VirtualDisplaySpec,
        pending_preset: Option<ResolutionPreset>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(window) = window {
            self.close_control_center_with_focus(window, cx);
        } else {
            self.close_control_center(cx);
        }
        if !self.require_display_feature(SessionFeature::VirtualDisplay, "远端不支持独占虚拟屏", cx)
            || self.virtual_display_busy(cx)
        {
            return false;
        }
        match self.bridge.create_virtual_display(
            spec.width,
            spec.height,
            spec.refresh_hz,
            spec.mode,
            false,
        ) {
            Ok(()) => {
                let op_kind = match spec.mode {
                    VirtualDisplayMode::SuperScreenExclusive => {
                        VirtualDisplayOpKind::CreateExclusive
                    }
                    VirtualDisplayMode::Extend => VirtualDisplayOpKind::CreateExtend,
                };
                if op_kind == VirtualDisplayOpKind::CreateExclusive {
                    let active_id = self.snapshot.active_display_id.unwrap_or(0);
                    let target_mode = if spec.width == self.local_display_spec.width
                        && spec.height == self.local_display_spec.height
                    {
                        DisplayResolutionMode::FollowLocal
                    } else {
                        DisplayResolutionMode::Custom {
                            width: spec.width,
                            height: spec.height,
                        }
                    };
                    self.record_pending_resolution_mode_with_timeout(
                        active_id,
                        target_mode,
                        VIRTUAL_DISPLAY_ACK_TIMEOUT,
                        cx,
                    );
                }
                self.control_ack.begin_virtual_display_op(op_kind);
                self.pending_virtual_display_preset = pending_preset;
                self.schedule_virtual_display_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    format!(
                        "正在请求独占虚拟屏 {}×{} @ {}Hz，等待被控端确认…",
                        spec.width, spec.height, spec.refresh_hz
                    ),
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

    /// 恢复物理显示器拓扑（`include_resident == false` 保留常驻虚拟屏，`true` 清除全部虚拟屏）。
    pub(crate) fn restore_physical_displays(
        &mut self,
        include_resident: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_control_center_with_focus(window, cx);
        let has_virtual = self.snapshot.displays.iter().any(|d| d.is_virtual);
        let decision = self.feature_capability(SessionFeature::VirtualDisplay);
        if !can_restore_physical_displays(decision.enabled, has_virtual) {
            self.show_error_banner(
                decision
                    .disabled_reason
                    .unwrap_or_else(|| "远端不支持虚拟显示器管理".to_owned()),
                cx,
            );
            return;
        }
        let message = if include_resident {
            "正在清除全部虚拟屏（含常驻），等待被控端确认…"
        } else {
            "正在恢复物理显示器（保留常驻），等待被控端确认…"
        };
        self.send_display_restore(include_resident, message, cx);
    }
}
