//! 独立远程桌面会话窗口根视图：整合超薄顶栏、GPU 视频画布、键鼠桥接、控制中心、
//! 右下角遥测 HUD、独占全屏自动收起浮条与生命周期状态闭环覆盖层。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::{
    AnyWindowHandle, Bounds, Context, FocusHandle, IntoElement, Pixels, Render, Subscription,
    Window, div, prelude::*, px,
};
use nndesk_application::{RemotePowerAction, ViewerSessionSnapshot, ports::media::DecodedFrame};
use nndesk_domain::{AccessMode, SessionPhase};

use crate::{
    bridge::SessionCommandBridge,
    session::{
        control_center::ControlCenterState,
        fullscreen_hud::FullscreenHudState,
        input_bridge::InputBridge,
        overlays::{render_phase_overlay, render_power_confirm_overlay, render_uac_warning_bar},
        video_canvas::{ScaleMode, VideoFrameStore},
    },
    theme::ThemeTokens,
};

mod actions;
pub mod control_center;
mod control_center_quality;
mod control_center_submenus;
pub mod fullscreen_hud;
pub mod input_bridge;
mod overlays;
pub mod telemetry_hud;
pub mod topbar;
mod topbar_popovers;
pub mod video_canvas;

/// 控制中心分辨率档位选择状态。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ResolutionPreset {
    #[default]
    Auto,
    Native,
    P1080,
    P1440,
    P2160,
}

/// 独立远程桌面会话根视图，面向 `SessionCommandBridge` 解耦且不持有传输或编解码句柄。
pub struct RemoteSessionView {
    pub(crate) bridge: Arc<dyn SessionCommandBridge>,
    pub(crate) device_name: String,
    pub(crate) snapshot: ViewerSessionSnapshot,
    pub(crate) frame_store: VideoFrameStore,
    pub(crate) input_bridge: InputBridge,
    pub(crate) scale_mode: ScaleMode,
    pub(crate) resolution_preset: ResolutionPreset,
    pub(crate) capture_system_combos: bool,
    pub(crate) granted_access_mode: AccessMode,
    pub(crate) local_view_only_override: bool,
    pub(crate) native_scroll: (f32, f32),
    pub(crate) canvas_bounds: Option<Bounds<Pixels>>,
    pub(crate) control_center: ControlCenterState,
    pub(crate) display_picker_open: bool,
    pub(crate) security_popover_open: bool,
    pub(crate) fullscreen_hud: FullscreenHudState,
    pub(crate) hud_visible: bool,
    pub(crate) host_muted: bool,
    pub(crate) privacy_screen_enabled: bool,
    pub(crate) remote_input_locked: bool,
    pub(crate) lock_on_disconnect: bool,
    pub(crate) pending_power_confirm: Option<RemotePowerAction>,
    pub(crate) uac_secure_desktop_warning: bool,
    pub(crate) banner_note: Option<(u64, String)>,
    banner_generation: u64,
    started_at: Instant,
    frozen_elapsed_secs: Option<u64>,
    pub(crate) focus_handle: FocusHandle,
    owner_window: AnyWindowHandle,
    _blur_sub: Subscription,
    _release_sub: Subscription,
}

impl RemoteSessionView {
    /// 创建独立远程桌面会话窗口，并注册失焦自动 `ReleaseAllModifiers` 与退出图集纹理回收订阅。
    pub fn new(
        device_name: impl Into<String>,
        snapshot: ViewerSessionSnapshot,
        bridge: Arc<dyn SessionCommandBridge>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle().tab_stop(true);
        let owner_window = window.window_handle();

        let blur_sub = cx.on_blur(&focus_handle, window, |view, _window, cx| {
            view.release_input_guard(cx);
        });

        let release_sub = cx.on_release(move |view: &mut Self, app| {
            let owner = view.owner_window;
            let images = view.frame_store.drain_all();
            if !images.is_empty() {
                app.defer(move |app| {
                    let _ = owner.update(app, |_, window, _| {
                        for image in images {
                            let _ = window.drop_image(image);
                        }
                    });
                });
            }
        });

        let granted_access_mode = snapshot.access_mode;
        let mut input_bridge = InputBridge::new();
        input_bridge.set_capturing(granted_access_mode == AccessMode::FullControl);

        Self {
            bridge,
            device_name: device_name.into(),
            snapshot,
            frame_store: VideoFrameStore::default(),
            input_bridge,
            scale_mode: ScaleMode::Fit,
            resolution_preset: ResolutionPreset::Auto,
            capture_system_combos: true,
            granted_access_mode,
            local_view_only_override: false,
            native_scroll: (0.0, 0.0),
            canvas_bounds: None,
            control_center: ControlCenterState::default(),
            display_picker_open: false,
            security_popover_open: false,
            fullscreen_hud: FullscreenHudState::default(),
            hud_visible: true,
            host_muted: false,
            privacy_screen_enabled: false,
            remote_input_locked: false,
            lock_on_disconnect: false,
            pending_power_confirm: None,
            uac_secure_desktop_warning: false,
            banner_note: None,
            banner_generation: 0,
            started_at: Instant::now(),
            frozen_elapsed_secs: None,
            focus_handle,
            owner_window,
            _blur_sub: blur_sub,
            _release_sub: release_sub,
        }
    }

    /// 推送最新解码 BGRA 帧到画布缓存，旧帧自动排队等待下一帧 `window.drop_image(...)` 回收。
    pub fn push_decoded_frame(&mut self, frame: &DecodedFrame, cx: &mut Context<Self>) {
        if let Err(err) = self.frame_store.push_decoded_frame(frame) {
            self.show_banner_note(err, cx);
            return;
        }
        cx.notify();
    }

    /// 接收应用层推送的最新只读会话快照；当会话代次递增或脱离推流阶段时先执行防卡键释放再切换状态。
    pub fn apply_snapshot(&mut self, next: ViewerSessionSnapshot, cx: &mut Context<Self>) {
        let gen_changed = next.generation != self.snapshot.generation;
        let left_streaming =
            self.snapshot.phase == SessionPhase::Streaming && next.phase != SessionPhase::Streaming;
        if gen_changed || left_streaming {
            self.release_input_guard(cx);
        }
        if gen_changed {
            self.started_at = Instant::now();
            self.frozen_elapsed_secs = None;
        } else if next.phase.is_terminal() {
            if self.frozen_elapsed_secs.is_none() {
                self.frozen_elapsed_secs = Some(self.started_at.elapsed().as_secs());
            }
        } else if self.frozen_elapsed_secs.is_some() {
            self.started_at = Instant::now();
            self.frozen_elapsed_secs = None;
        }
        self.granted_access_mode = next.access_mode;
        self.snapshot = next;
        if self.local_view_only_override {
            self.snapshot.access_mode = AccessMode::ViewOnly;
        }
        if self.snapshot.phase == SessionPhase::Streaming
            && self.snapshot.access_mode == AccessMode::FullControl
            && self.capture_system_combos
        {
            self.input_bridge.set_capturing(true);
        } else {
            self.input_bridge.set_capturing(false);
        }
        cx.notify();
    }

    /// 更新被控端安全桌面（UAC）权限不足提示开关，确保绝不静默黑屏。
    pub fn set_uac_secure_desktop_warning(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.uac_secure_desktop_warning != active {
            self.uac_secure_desktop_warning = active;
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

    /// 将当前会话已运行时长格式化为 `HH:MM:SS` 等宽计时字符串（进入终态后冻结计时避免误导）。
    pub fn formatted_elapsed(&self) -> String {
        let total = self
            .frozen_elapsed_secs
            .unwrap_or_else(|| self.started_at.elapsed().as_secs());
        let hours = total / 3600;
        let minutes = (total % 3600) / 60;
        let seconds = total % 60;
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    }

    /// 更新画布最新逻辑像素边界并钳制 1:1 滚动偏移。
    pub(crate) fn update_canvas_bounds(&mut self, bounds: Bounds<Pixels>, cx: &mut Context<Self>) {
        self.canvas_bounds = Some(bounds);
        let res = self.effective_resolution();
        self.native_scroll = video_canvas::ViewportGeometry::clamp_native_scroll(
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
            res.0,
            res.1,
            self.native_scroll,
        );
        cx.notify();
    }

    /// 展示短时自动消失的底部轻状态反馈，不挤动远端画布布局。
    pub(crate) fn show_banner_note(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.banner_generation = self.banner_generation.saturating_add(1);
        let generation = self.banner_generation;
        self.banner_note = Some((generation, message.into()));
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2400))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view
                    .banner_note
                    .as_ref()
                    .is_some_and(|(g, _)| *g == generation)
                {
                    view.banner_note = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// 执行失焦/切换/断线防卡键守卫：清空本地追踪键并在可控制态仅发送一次 `ReleaseAllModifiers`。
    pub(crate) fn release_input_guard(&mut self, cx: &mut Context<Self>) {
        let can_send = self.can_control_remote();
        let events = self.input_bridge.on_focus_lost(self.snapshot.access_mode);
        if can_send {
            for event in events {
                let _ = self.bridge.send_reliable_input(event);
            }
        }
        cx.notify();
    }

    /// 启动携带代次守卫的 `2500ms` 全屏顶部悬浮栏自动淡出定时器。
    pub(crate) fn schedule_fullscreen_auto_hide(&self, generation: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(fullscreen_hud::FULLSCREEN_INITIAL_REVEAL_DURATION)
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.fullscreen_hud.on_initial_reveal_timeout(generation) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 与操作系统原生窗口全屏态保持单一真值同步，防止外部进入/退出全屏导致顶栏与 HUD 错位。
    fn sync_window_fullscreen(&mut self, window_fullscreen: bool, cx: &mut Context<Self>) {
        if let Some(generation) = self
            .fullscreen_hud
            .sync_with_window_fullscreen(window_fullscreen)
            && window_fullscreen
        {
            self.schedule_fullscreen_auto_hide(generation, cx);
        }
    }
}

impl Render for RemoteSessionView {
    /// 绘制前回收退休视频帧纹理并同步窗口真实全屏状态，再组合顶栏、画布、HUD 与控制中心。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frame_store.flush_retired(window);
        self.sync_window_fullscreen(window.is_fullscreen(), cx);
        let theme = ThemeTokens::current(window, cx);
        let fullscreen = self.fullscreen_hud.is_active();
        let elapsed_text = self.formatted_elapsed();
        let phase_overlay = render_phase_overlay(self, theme, cx);

        div()
            .id("nndesk-session-window")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.hero_canvas_bg)
            .text_color(theme.foreground)
            .when(!fullscreen, |win| {
                win.child(topbar::render(self, theme, window, cx))
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(video_canvas::render(self, theme, cx))
                    .when(self.hud_visible, |vp| {
                        vp.child(telemetry_hud::render(
                            elapsed_text,
                            &self.snapshot.telemetry,
                            theme,
                        ))
                    })
                    .when(self.uac_secure_desktop_warning, |vp| {
                        vp.child(render_uac_warning_bar(theme))
                    })
                    .when_some(phase_overlay, |vp, overlay| vp.child(overlay)),
            )
            .when(fullscreen, |win| {
                win.child(fullscreen_hud::render(self, theme, cx))
            })
            .when(self.control_center.open, |win| {
                win.child(control_center::render(self, theme, cx))
            })
            .when_some(self.pending_power_confirm, |win, action| {
                win.child(render_power_confirm_overlay(self, action, theme, cx))
            })
            .when_some(self.banner_note.clone(), |win, (_, text)| {
                win.child(
                    div()
                        .absolute()
                        .bottom(px(16.0))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .px(px(14.0))
                                .py(px(6.0))
                                .rounded_full()
                                .bg(theme.success_pill_bg)
                                .text_color(theme.primary_foreground)
                                .text_size(theme.text_xs)
                                .shadow_lg()
                                .child(text),
                        ),
                )
            })
    }
}
