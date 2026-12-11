//! 独占全屏顶部悬浮栏状态机与视图：进入后展示 `2500ms` 自动淡出，悬停/固定/菜单展开常驻。
//!
//! 设计约束：
//! - 每次进入或退出全屏均递增 `generation`，确保迟到的旧定时器回调绝不收起新一轮全屏悬浮栏；
//! - 窗口报告实际状态后才切换布局；`pending_transition` 只用于合并尚未确认的重复请求；
//! - 折叠态保留全宽 4px 非阻断感应区，离开时短暂保活以便从顶边两侧移向中央按钮。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, Bounds, Context, DispatchPhase, FontWeight,
    MouseExitEvent, MouseMoveEvent, Pixels, Point,
    assets::IconName,
    canvas,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};

use crate::{
    session::RemoteSessionView,
    theme::{ThemeTokens, UI_TRANSITION_DURATION, is_motion_allowed, ui_surface::status_dot},
};

/// 进入独占全屏后顶部悬浮栏自动保持展开的初始时长（`2500ms`）。
pub const FULLSCREEN_INITIAL_REVEAL_DURATION: Duration = Duration::from_millis(2500);

/// 主动调用 `window.toggle_fullscreen()` 后的异步状态防抖守卫时长，避免 OS 动画未落地前被旧值打回闪烁。
pub const FULLSCREEN_TRANSITION_GUARD_DURATION: Duration = Duration::from_millis(600);

pub const FULLSCREEN_HOVER_LEAVE_GRACE: Duration = Duration::from_millis(450);
const EDGE_HEIGHT: f32 = 4.0;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum HoverState {
    #[default]
    Outside,
    Inside,
    Leaving,
}

/// 一次指针采样至多触发一次重绘或一份延迟任务，连续的画布移动无需重设期限。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HoverUpdate {
    Unchanged,
    Reveal,
    StartGrace {
        generation: u64,
        leave_generation: u64,
    },
}

/// 独占全屏顶部悬浮栏纯状态机，独立于 GPUI 渲染循环以便在 `tests/fullscreen_hud.rs` 全面验证。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FullscreenHudState {
    active: bool,
    initial_reveal: bool,
    generation: u64,
    hover: HoverState,
    leave_generation: u64,
    awaiting_bar_layout: bool,
    pinned: bool,
    menu_open: bool,
    hide_trigger_strip: bool,
    pending_transition: Option<(bool, Instant)>,
}

impl FullscreenHudState {
    /// 原生切换是异步 toggle；在旧请求落地前合并重复点击，否则第二次 toggle 会撤销第一次请求。
    pub fn request_toggle(&mut self, native: bool, now: Instant) -> bool {
        if self.pending_transition.is_some_and(|(target, started)| {
            target != native
                && now.saturating_duration_since(started) < FULLSCREEN_TRANSITION_GUARD_DURATION
        }) {
            return false;
        }
        self.pending_transition = Some((!native, now));
        true
    }

    /// 失活或会话换代时清掉这次交互的保活理由，保留原生全屏状态和用户的提示条偏好。
    pub fn reset_interaction(&mut self) {
        self.initial_reveal = false;
        self.hover = HoverState::Outside;
        self.awaiting_bar_layout = false;
        self.pinned = false;
        self.menu_open = false;
    }

    /// 以本帧逻辑坐标判定悬停，第一次移出才启动宽限；重入可取消旧任务，远端拖拽经过顶边不唤出。
    pub fn pointer_moved(
        &mut self,
        position: Point<Pixels>,
        width: Pixels,
        bar: Option<Bounds<Pixels>>,
        dragging: bool,
    ) -> HoverUpdate {
        if bar.is_some() {
            self.awaiting_bar_layout = false;
        } else if self.awaiting_bar_layout && self.hover == HoverState::Inside {
            return HoverUpdate::Unchanged;
        }
        let edge = position.x >= px(0.)
            && position.x < width
            && position.y >= px(0.)
            && position.y < px(EDGE_HEIGHT);
        let over_bar = bar.is_some_and(|bounds| bounds.contains(&position));
        if self.active && (edge || over_bar) && (!dragging || self.hover == HoverState::Inside) {
            if self.set_hovered(true) {
                self.awaiting_bar_layout = bar.is_none();
                return HoverUpdate::Reveal;
            }
        } else if self.hover == HoverState::Inside {
            self.hover = HoverState::Leaving;
            self.leave_generation = self.leave_generation.wrapping_add(1);
            return HoverUpdate::StartGrace {
                generation: self.generation,
                leave_generation: self.leave_generation,
            };
        }
        HoverUpdate::Unchanged
    }

    /// 仅匹配当前全屏与本次离栏的回调可释放保活，让后续悬停、固定和菜单各自决定可见性。
    pub fn on_hover_leave_timeout(&mut self, generation: u64, leave_generation: u64) -> bool {
        self.hover == HoverState::Leaving
            && self.generation == generation
            && self.leave_generation == leave_generation
            && self.set_hovered(false)
    }

    /// 切换独占全屏激活态，强制递增 `generation` 并返回最新代次供调用方绑定延时回调。
    pub fn set_active(&mut self, active: bool) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.active = active;
        self.initial_reveal = active;
        self.awaiting_bar_layout = active;
        self.hover = HoverState::Outside;
        self.pinned = false;
        self.menu_open = false;
        self.generation
    }

    /// 系统确认本地请求或自行改变全屏状态时共用一次状态转换，旧状态与渲染帧均无需超时回滚。
    pub fn sync_with_window_fullscreen(&mut self, window_fullscreen: bool) -> Option<u64> {
        if self
            .pending_transition
            .is_some_and(|(target, _)| target == window_fullscreen)
        {
            self.pending_transition = None;
        }
        if self.active == window_fullscreen {
            return None;
        }
        Some(self.set_active(window_fullscreen))
    }

    /// 响应 `2500ms` 初始展开到期回调；仅当 `generation` 完全匹配且仍处于全屏时才允许收起。
    pub fn on_initial_reveal_timeout(&mut self, generation: u64) -> bool {
        if self.active && self.generation == generation && self.initial_reveal {
            self.initial_reveal = false;
            return true;
        }
        false
    }

    /// 直接进入或结束悬停，离窗或模态接管时同时撤销未到期宽限和布局采样。
    pub fn set_hovered(&mut self, hovered: bool) -> bool {
        let before = self.is_revealed();
        self.hover = if hovered {
            HoverState::Inside
        } else {
            self.awaiting_bar_layout = false;
            HoverState::Outside
        };
        self.is_revealed() != before
    }

    /// 切换固定常驻标志，固定期间悬浮栏不因离开顶部边缘而自动淡出。
    pub fn toggle_pinned(&mut self) -> bool {
        self.pinned = !self.pinned;
        self.pinned
    }

    /// 同步控制中心菜单展开态，菜单打开期间悬浮栏保持可见防止触发器被卸载。
    pub fn set_menu_open(&mut self, open: bool) {
        self.menu_open = open;
    }

    /// 设置全屏收起时是否隐藏顶部提示细条（仍支持顶部悬停与 `Ctrl+Alt+M` / `Ctrl+Alt+F` 唤醒）。
    pub fn set_hide_trigger_strip(&mut self, hide: bool) {
        self.hide_trigger_strip = hide;
    }

    /// 切换「隐藏全屏顶部提示条」偏好并返回最新状态。
    pub fn toggle_hide_trigger_strip(&mut self) -> bool {
        self.hide_trigger_strip = !self.hide_trigger_strip;
        self.hide_trigger_strip
    }

    /// 返回是否启用了「隐藏全屏顶部提示条」偏好。
    pub const fn is_trigger_strip_hidden(&self) -> bool {
        self.hide_trigger_strip
    }

    /// 返回当前是否应绘制可见的顶部细提示条。
    pub const fn should_render_trigger_strip(&self) -> bool {
        self.active && !self.is_revealed() && !self.hide_trigger_strip
    }

    /// 返回当前是否处于独占全屏模式。
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// 返回当前单调递增的状态代次。
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// 返回是否处于固定常驻态。
    pub const fn is_pinned(&self) -> bool {
        self.pinned
    }

    /// 悬停含短暂的离栏宽限，与首次展示、固定和菜单共同决定可见性。
    pub const fn is_revealed(&self) -> bool {
        self.active
            && (self.initial_reveal
                || !matches!(self.hover, HoverState::Outside)
                || self.pinned
                || self.menu_open)
    }
}

/// 在视图层执行状态机的一次性副作用，实测布局和鼠标事件共用同一套计时与重绘规则。
fn apply_hover_update(update: HoverUpdate, cx: &mut Context<RemoteSessionView>) {
    match update {
        HoverUpdate::Unchanged => {}
        HoverUpdate::Reveal => cx.notify(),
        HoverUpdate::StartGrace {
            generation,
            leave_generation,
        } => {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(FULLSCREEN_HOVER_LEAVE_GRACE)
                    .await;
                let _ = this.update(cx, |view, cx| {
                    if view
                        .fullscreen_hud
                        .on_hover_leave_timeout(generation, leave_generation)
                    {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }
}

/// 渲染绝对定位的全屏顶部悬浮栏：
/// - 由布局测量层在捕获阶段旁听移动，覆盖顶边和按钮子树，不依赖被胶囊遮住的父命中框；
/// - 折叠时让测量层占满整条顶边，隐藏提示条也保有可绘制尺寸；仅实际胶囊遮挡远端输入。
pub fn render(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let revealed = view.fullscreen_hud.is_revealed();
    let pinned = view.fullscreen_hud.is_pinned();
    let online = view.is_streaming();
    let timer_text = view.formatted_elapsed();
    let allow_motion = is_motion_allowed(cx);

    let track_pointer = cx.listener(|view, (position, bar, dragging), window, cx| {
        if window.is_window_active() && window.is_window_hovered() && !view.has_modal_dialog() {
            let update = view.fullscreen_hud.pointer_moved(
                *position,
                window.viewport_size().width,
                *bar,
                *dragging,
            );
            apply_hover_update(update, cx);
        }
    });
    let leave_window = cx.listener(|view, _: &MouseExitEvent, _, cx| {
        if view.fullscreen_hud.set_hovered(false) {
            cx.notify();
        }
    });
    let awaiting_layout = revealed && view.fullscreen_hud.awaiting_bar_layout;
    let measure_bar = cx.listener(|view, bounds, window, cx| {
        if !view.fullscreen_hud.awaiting_bar_layout {
            return;
        }
        view.fullscreen_hud.awaiting_bar_layout = false;
        if window.is_window_active() && window.is_window_hovered() && !view.has_modal_dialog() {
            let update = view.fullscreen_hud.pointer_moved(
                window.mouse_position(),
                window.viewport_size().width,
                Some(*bounds),
                cx.has_active_drag() || !view.input_bridge.pressed_mouse_buttons.is_empty(),
            );
            apply_hover_update(update, cx);
        }
    });
    let sensor = canvas(
        |_, _, _| (),
        move |bounds, (), window, cx| {
            if awaiting_layout {
                window.defer(cx, move |window, cx| measure_bar(&bounds, window, cx));
            }
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture {
                    track_pointer(
                        &(
                            event.position,
                            revealed.then_some(bounds),
                            event.pressed_button.is_some() || cx.has_active_drag(),
                        ),
                        window,
                        cx,
                    );
                }
            });
            window.on_mouse_event(move |event: &MouseExitEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture {
                    leave_window(event, window, cx);
                }
            });
        },
    )
    .absolute()
    .inset_0()
    .size_full();
    let mut hud = div()
        .id("nndesk-fullscreen-hud")
        .relative()
        .flex()
        .items_center()
        .justify_center();

    if revealed {
        let bar = div()
            .id("nndesk-fullscreen-bar")
            .occlude()
            .h(px(36.0))
            .px(px(12.0))
            .gap(px(10.0))
            .rounded_b(theme.radius_panel)
            .border_1()
            .border_t_0()
            .border_color(theme.popup_border)
            .bg(theme.popup_surface)
            .text_color(theme.foreground)
            .shadow_lg()
            .flex()
            .items_center()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(status_dot(theme, online))
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(view.device_name.clone()),
                    )
                    .child(
                        div()
                            .font_family(ThemeTokens::mono_font_family())
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(timer_text),
                    ),
            )
            .child(
                div()
                    .w(px(1.0))
                    .h(px(14.0))
                    .flex_shrink_0()
                    .bg(theme.popup_border),
            )
            .child(
                Button::new("fs-hud-control-center")
                    .ghost()
                    .xsmall()
                    .icon(IconName::SlidersHorizontal)
                    .label("控制中心")
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.toggle_control_center(Some(window), cx);
                    })),
            )
            .child(
                Button::new("fs-hud-pin")
                    .ghost()
                    .xsmall()
                    .icon(if pinned {
                        IconName::PinOff
                    } else {
                        IconName::Pin
                    })
                    .tooltip(if pinned {
                        "取消固定"
                    } else {
                        "固定悬浮栏"
                    })
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.fullscreen_hud.toggle_pinned();
                        cx.notify();
                    })),
            )
            .child(
                Button::new("fs-hud-exit-fullscreen")
                    .secondary()
                    .xsmall()
                    .icon(IconName::Minimize2)
                    .label("退出全屏")
                    .tooltip(format!(
                        "退出全屏 ({})",
                        crate::session::input_bridge::format_local_shortcut(
                            crate::session::input_bridge::LocalShortcutAction::ToggleFullscreen,
                        )
                    ))
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.toggle_fullscreen(window, cx);
                    })),
            );

        if allow_motion {
            hud = hud.child(bar.with_animation(
                "nndesk-fullscreen-reveal",
                Animation::new(UI_TRANSITION_DURATION),
                |bar, progress| bar.opacity(progress),
            ));
        } else {
            hud = hud.child(bar);
        }
    } else {
        let show_strip = view.fullscreen_hud.should_render_trigger_strip();
        hud = hud
            .w_full()
            .h(px(EDGE_HEIGHT))
            .when(show_strip, |strip_host| {
                strip_host.child(
                    div()
                        .w(px(68.0))
                        .h(px(4.0))
                        .rounded_full()
                        .bg(theme.popup_surface.opacity(0.82))
                        .border_1()
                        .border_color(theme.border_strong)
                        .shadow_sm(),
                )
            });
    }

    div()
        .absolute()
        .top_0()
        .left_0()
        .w_full()
        .flex()
        .justify_center()
        .child(hud.child(sensor))
        .into_any_element()
}
