//! 高性能远程桌面渲染画布：精确几何缩放、归一化坐标映射、BGRA `RenderImage` 生命周期回收与拖拽传文件。
//!
//! Phase 1 采用显式旧帧回收机制：每次替换新 `RenderImage` 时将旧图推入退休队列，并在下一帧绘制前
//! 及视图释放时通过 `window.drop_image(...)` 彻底释放 GPU 图集纹理，绝不泄漏显存。
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use gpui_kit::{
    AnyElement, Bounds, Context, Corners, ExternalPaths, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, RenderImage, ScrollDelta, ScrollEvent, Window,
    canvas, div, point, prelude::*, px, size,
};
use nndesk_application::{
    KeyState, NormalizedCoord, ReliableInputEvent,
    ports::media::{DecodedFrame, PixelFormat},
};

use crate::{
    session::{
        RemoteSessionView,
        input_bridge::{LOCAL_CAPTURE_KEY_CONTEXT, map_mouse_button},
    },
    theme::ThemeTokens,
};

/// 画布缩放模式：自适应窗口等比缩放或 1:1 原始像素尺寸。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ScaleMode {
    #[default]
    Fit,
    NativeOneToOne,
}

/// 远程画布与远端分辨率的单一几何真值，绘制和鼠标命中必须共享同一份快照。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewportGeometry {
    container_width: f32,
    container_height: f32,
    remote_width: u32,
    remote_height: u32,
    image_bounds: (f32, f32, f32, f32),
}

impl ViewportGeometry {
    /// 按画布容器尺寸、远端帧分辨率与缩放模式计算图像绘制边界。
    pub fn new(
        container_width: f32,
        container_height: f32,
        remote_width: u32,
        remote_height: u32,
        mode: ScaleMode,
    ) -> Self {
        let fit = mode == ScaleMode::Fit;
        Self {
            container_width,
            container_height,
            remote_width,
            remote_height,
            image_bounds: Self::compute_image_bounds(
                container_width,
                container_height,
                remote_width,
                remote_height,
                fit,
            ),
        }
    }

    /// 计算画布内远端画面的 `(origin_x, origin_y, width, height)` 逻辑像素边界。
    ///
    /// Fit 模式保持宽高比并居中显示（左右或上下留黑边）；1:1 模式小图居中、大图从 `(0, 0)` 起平移。
    pub fn compute_image_bounds(
        container_width: f32,
        container_height: f32,
        remote_width: u32,
        remote_height: u32,
        fit: bool,
    ) -> (f32, f32, f32, f32) {
        if !container_width.is_finite()
            || !container_height.is_finite()
            || container_width <= 0.0
            || container_height <= 0.0
            || remote_width == 0
            || remote_height == 0
        {
            return (0.0, 0.0, 0.0, 0.0);
        }
        let cw = f64::from(container_width);
        let ch = f64::from(container_height);
        let rw = f64::from(remote_width);
        let rh = f64::from(remote_height);
        let scale = if fit { (cw / rw).min(ch / rh) } else { 1.0 };
        let width = rw * scale;
        let height = rh * scale;
        let origin_x = (cw - width) / 2.0;
        let origin_y = (ch - height) / 2.0;
        (
            (if fit { origin_x } else { origin_x.max(0.0) }) as f32,
            (if fit { origin_y } else { origin_y.max(0.0) }) as f32,
            width as f32,
            height as f32,
        )
    }

    /// 钳制 1:1 原始像素模式下的滚动偏移，非法 NaN 或无溢出时归零。
    pub fn clamp_native_scroll(
        container_width: f32,
        container_height: f32,
        remote_width: u32,
        remote_height: u32,
        scroll: (f32, f32),
    ) -> (f32, f32) {
        if !container_width.is_finite()
            || !container_height.is_finite()
            || container_width <= 0.0
            || container_height <= 0.0
        {
            return (0.0, 0.0);
        }
        let clamp = |value: f32, max_overflow: f32| {
            if value.is_finite() {
                value.clamp(0.0, max_overflow.max(0.0))
            } else {
                0.0
            }
        };
        (
            clamp(scroll.0, remote_width as f32 - container_width),
            clamp(scroll.1, remote_height as f32 - container_height),
        )
    }

    /// 叠加 1:1 原始尺寸下的平移滚动偏移，保证绘制边界与鼠标命中边界严格一致。
    pub fn with_native_scroll(mut self, scroll: (f32, f32)) -> Self {
        let clamped = Self::clamp_native_scroll(
            self.container_width,
            self.container_height,
            self.remote_width,
            self.remote_height,
            scroll,
        );
        self.image_bounds.0 -= clamped.0;
        self.image_bounds.1 -= clamped.1;
        self
    }

    /// 返回当前几何快照的绘制边界 `(origin_x, origin_y, width, height)`。
    pub const fn image_bounds(&self) -> (f32, f32, f32, f32) {
        self.image_bounds
    }

    /// 将画布局部坐标映射为远端显示器整数像素坐标；先在 `f64` 中乘后除避免 1:1 坐标舍入偏一像素。
    pub fn map_to_remote_pixel(&self, local_x: f32, local_y: f32) -> Option<(u32, u32)> {
        let (rel_x, rel_y, w, h) = self.map_relative(local_x, local_y)?;
        let max_x = self.remote_width.saturating_sub(1);
        let max_y = self.remote_height.saturating_sub(1);
        let px_x = ((rel_x * f64::from(self.remote_width) / w).floor() as u32).min(max_x);
        let px_y = ((rel_y * f64::from(self.remote_height) / h).floor() as u32).min(max_y);
        Some((px_x, px_y))
    }

    /// 将画布局部坐标映射为协议层归一化坐标 `NormalizedCoord`（`0..=65535`）；黑边外返回 `None`。
    pub fn map_to_normalized(&self, local_x: f32, local_y: f32) -> Option<NormalizedCoord> {
        let (rel_x, rel_y, w, h) = self.map_relative(local_x, local_y)?;
        Some(NormalizedCoord::from_unit_f32(
            (rel_x / w) as f32,
            (rel_y / h) as f32,
        ))
    }

    /// 计算画布局部坐标在有效视频绘制矩形内的相对位置与宽高，落在黑边或画布外返回 `None`。
    fn map_relative(&self, local_x: f32, local_y: f32) -> Option<(f64, f64, f64, f64)> {
        let (origin_x, origin_y, width, height) = self.image_bounds;
        if !local_x.is_finite()
            || !local_y.is_finite()
            || width <= 0.0
            || height <= 0.0
            || local_x < 0.0
            || local_y < 0.0
            || local_x >= self.container_width
            || local_y >= self.container_height
        {
            return None;
        }
        let rel_x = f64::from(local_x) - f64::from(origin_x);
        let rel_y = f64::from(local_y) - f64::from(origin_y);
        let w = f64::from(width);
        let h = f64::from(height);
        if rel_x < 0.0 || rel_y < 0.0 || rel_x >= w || rel_y >= h {
            return None;
        }
        Some((rel_x, rel_y, w, h))
    }
}

/// 池化/单活帧 `RenderImage` 管理器：仅回收真正上传过 GPU 图集的旧帧，杜绝后台推帧 OOM。
#[derive(Default)]
pub struct VideoFrameStore {
    current: Option<(Arc<RenderImage>, Arc<AtomicBool>)>,
    retired: Vec<Arc<RenderImage>>,
    resolution: (u32, u32),
    last_frame_seq: u64,
}

impl VideoFrameStore {
    /// 接收一帧解码后的 BGRA8 画面：单次构造紧致像素缓冲并仅将已绘制过的旧帧移入退休队列。
    ///
    /// 当窗口最小化或被遮挡、`render` 暂停时，未曾进入 `paint_image` 上传到 GPU 图集的中间帧会被
    /// 直接释放而不进入 `retired`，从而彻底杜绝高帧率后台推帧导致的内存无界堆积。
    pub fn push_decoded_frame(&mut self, frame: &DecodedFrame) -> Result<(), String> {
        if frame.pixel_format != PixelFormat::Bgra8 {
            return Err(format!(
                "Phase 1 画布仅接收 BGRA8 像素帧，收到 {:?}",
                frame.pixel_format
            ));
        }
        if frame.width == 0 || frame.height == 0 {
            return Err("解码帧分辨率不能为 0".to_owned());
        }
        let row_bytes = (frame.width as usize)
            .checked_mul(4)
            .ok_or_else(|| "视频帧行字节数计算溢出".to_owned())?;
        let stride = (frame.stride as usize).max(row_bytes);
        let required_src = stride
            .checked_mul(frame.height as usize)
            .ok_or_else(|| "视频帧总字节数计算溢出".to_owned())?;
        if frame.data.len() < required_src {
            return Err(format!(
                "BGRA 帧数据不足：期望至少 {required_src} 字节，实际 {} 字节",
                frame.data.len()
            ));
        }

        let compact_len = row_bytes
            .checked_mul(frame.height as usize)
            .ok_or_else(|| "紧致帧字节数计算溢出".to_owned())?;
        let packed = if stride == row_bytes {
            frame.data[..compact_len].to_vec()
        } else {
            let mut buf = Vec::with_capacity(compact_len);
            for row in 0..frame.height as usize {
                let start = row * stride;
                buf.extend_from_slice(&frame.data[start..start + row_bytes]);
            }
            buf
        };

        let buffer = image::RgbaImage::from_raw(frame.width, frame.height, packed)
            .ok_or_else(|| "无法从 BGRA 缓冲构造图像帧".to_owned())?;
        let next = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
        let painted_flag = Arc::new(AtomicBool::new(false));
        if let Some((previous, was_painted)) = self.current.replace((next, painted_flag))
            && was_painted.load(Ordering::Acquire)
        {
            self.retired.push(previous);
        }
        self.resolution = (frame.width, frame.height);
        self.last_frame_seq = frame.frame_seq;
        Ok(())
    }

    /// 显式标记当前活帧已上传至 GPU 图集，用于测试与自定义绘制管线核验回收路径。
    pub fn mark_current_painted(&self) {
        if let Some((_, flag)) = &self.current {
            flag.store(true, Ordering::Release);
        }
    }

    /// 在窗口 `render` 前显式调用 `window.drop_image(...)` 回收所有已上传过的退休旧帧。
    pub fn flush_retired(&mut self, window: &mut Window) {
        for image in self.retired.drain(..) {
            let _ = window.drop_image(image);
        }
    }

    /// 抽出所有已上传至 GPU 图集的退休帧与当前活帧，供实体释放时统一交由窗口回收。
    pub fn drain_all(&mut self) -> Vec<Arc<RenderImage>> {
        let mut all = std::mem::take(&mut self.retired);
        if let Some((active, was_painted)) = self.current.take()
            && was_painted.load(Ordering::Acquire)
        {
            all.push(active);
        }
        all
    }

    /// 返回当前待绘制的最新 `RenderImage` 引用及其上传标记，供 `canvas` 绘制阶段置位。
    pub fn current_image_with_flag(&self) -> Option<(Arc<RenderImage>, Arc<AtomicBool>)> {
        self.current
            .as_ref()
            .map(|(img, flag)| (Arc::clone(img), Arc::clone(flag)))
    }

    /// 返回当前待绘制的最新 `RenderImage` 克隆引用。
    pub fn current_image(&self) -> Option<Arc<RenderImage>> {
        self.current.as_ref().map(|(img, _)| Arc::clone(img))
    }

    /// 返回当前待 `window.drop_image(...)` 回收的已上传退休帧数量。
    pub fn retired_count(&self) -> usize {
        self.retired.len()
    }

    /// 返回当前帧的像素分辨率 `(width, height)`。
    pub const fn resolution(&self) -> (u32, u32) {
        self.resolution
    }

    /// 返回已接收的最新帧序号。
    pub const fn last_frame_seq(&self) -> u64 {
        self.last_frame_seq
    }
}

/// 渲染远端桌面视频画布：包含 `canvas` 图像绘制、坐标映射、键鼠事件桥接与外部文件拖拽上传。
pub fn render(
    view: &mut RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let current_frame = view.frame_store.current_image_with_flag();
    let resolution = view.effective_resolution();
    let scale_mode = view.scale_mode;
    let native_scroll = view.native_scroll;
    let entity = cx.entity().clone();
    let measure_entity = entity.downgrade();

    let drawing = canvas(
        move |bounds, _window, app| {
            if let Some(entity) = measure_entity.upgrade()
                && entity.read(app).canvas_bounds != Some(bounds)
            {
                app.defer(move |app| {
                    entity.update(app, |view, cx| {
                        view.update_canvas_bounds(bounds, cx);
                    });
                });
            }
        },
        move |bounds, (), window, _app| {
            let Some((image, painted_flag)) = current_frame else {
                return;
            };
            let geometry = ViewportGeometry::new(
                f32::from(bounds.size.width),
                f32::from(bounds.size.height),
                resolution.0,
                resolution.1,
                scale_mode,
            );
            let geometry = if scale_mode == ScaleMode::NativeOneToOne {
                geometry.with_native_scroll(native_scroll)
            } else {
                geometry
            };
            let (x, y, width, height) = geometry.image_bounds();
            if width <= 0.0 || height <= 0.0 {
                return;
            }
            let image_bounds = Bounds::new(
                point(bounds.origin.x + px(x), bounds.origin.y + px(y)),
                size(px(width), px(height)),
            );
            if window
                .paint_image(bounds, image_bounds, Corners::default(), image, 0, false)
                .is_ok()
            {
                painted_flag.store(true, Ordering::Release);
            }
        },
    )
    .absolute()
    .inset_0();

    let accent = theme.accent;
    let captured = view.input_bridge.is_capturing() && view.can_control_remote();

    let mut area = div()
        .id("nndesk-session-canvas")
        .relative()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .bg(theme.hero_canvas_bg)
        .track_focus(&view.focus_handle)
        .when(captured, |el| el.key_context(LOCAL_CAPTURE_KEY_CONTEXT))
        .drag_over::<ExternalPaths>(move |style, _, _, _| style.border_2().border_color(accent))
        .on_drop::<ExternalPaths>(cx.listener(|view, paths: &ExternalPaths, _, cx| {
            let raw_paths: Vec<String> = paths
                .paths()
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            if !raw_paths.is_empty() {
                view.handle_dropped_files(raw_paths, cx);
            }
        }))
        .child(drawing)
        .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, _, cx| {
            view.handle_mouse_move(event.position, cx);
        }))
        .on_scroll(cx.listener(|view, event: &ScrollEvent, _, cx| {
            handle_scroll(view, event, cx);
        }))
        .on_key_down(
            cx.listener(|view, event: &gpui_kit::KeyDownEvent, window, cx| {
                view.handle_key_down(event, window, cx);
            }),
        )
        .on_key_up(
            cx.listener(|view, event: &gpui_kit::KeyUpEvent, window, cx| {
                view.handle_key_up(event, window, cx);
            }),
        )
        .on_modifiers_changed(cx.listener(
            |view, event: &gpui_kit::ModifiersChangedEvent, window, cx| {
                view.handle_modifiers_changed(event, window, cx);
            },
        ));

    for mouse_button in MouseButton::all() {
        area = area
            .on_mouse_down(
                mouse_button,
                cx.listener(|view, event: &MouseDownEvent, window, cx| {
                    window.focus(&view.focus_handle, cx);
                    if view.control_center.open {
                        view.close_control_center(cx);
                    }
                    if view.display_picker_open || view.security_popover_open {
                        view.display_picker_open = false;
                        view.security_popover_open = false;
                        cx.notify();
                    }
                    view.handle_mouse_button(event.button, KeyState::Pressed, event.position, cx);
                }),
            )
            .on_mouse_up(
                mouse_button,
                cx.listener(|view, event: &MouseUpEvent, _, cx| {
                    view.handle_mouse_button(event.button, KeyState::Released, event.position, cx);
                }),
            )
            .on_mouse_up_out(
                mouse_button,
                cx.listener(|view, event: &MouseUpEvent, _, cx| {
                    view.handle_mouse_button_out(event.button, event.position, cx);
                }),
            );
    }

    area.into_any_element()
}

/// 处理滚轮事件：1:1 溢出模式下按住 `Alt` 平移本地视口，其余情况透传为可靠滚轮事件。
fn handle_scroll(
    view: &mut RemoteSessionView,
    event: &ScrollEvent,
    cx: &mut Context<RemoteSessionView>,
) {
    let resolution = view.effective_resolution();
    if view.scale_mode == ScaleMode::NativeOneToOne
        && event.modifiers.alt
        && let Some(bounds) = view.canvas_bounds
    {
        let (mut dx, mut dy) = match event.delta {
            ScrollDelta::Lines(delta) => (delta.x * 40.0, delta.y * 40.0),
            ScrollDelta::Pixels(delta) => (f32::from(delta.x), f32::from(delta.y)),
        };
        if event.modifiers.shift && dx == 0.0 {
            dx = dy;
            dy = 0.0;
        }
        let next = ViewportGeometry::clamp_native_scroll(
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
            resolution.0,
            resolution.1,
            (view.native_scroll.0 - dx, view.native_scroll.1 - dy),
        );
        if next != view.native_scroll {
            view.native_scroll = next;
            cx.notify();
        }
        cx.stop_propagation();
        return;
    }

    if !view.can_control_remote() {
        return;
    }
    let (delta_x, delta_y, high_res) = match event.delta {
        ScrollDelta::Lines(delta) => (
            (delta.x * 120.0).clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16,
            (delta.y * 120.0).clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16,
            false,
        ),
        ScrollDelta::Pixels(delta) => (
            f32::from(delta.x).clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16,
            f32::from(delta.y).clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16,
            true,
        ),
    };
    if delta_x != 0 || delta_y != 0 {
        let _ = view
            .bridge
            .send_reliable_input(ReliableInputEvent::MouseWheel {
                delta_x,
                delta_y,
                high_resolution: high_res,
            });
        cx.stop_propagation();
    }
}

/// 将屏幕像素点结合当前画布几何映射为协议归一化坐标，供点击和移动事件复用。
pub fn map_window_point(
    view: &RemoteSessionView,
    position: Point<Pixels>,
) -> Option<NormalizedCoord> {
    let bounds = view.canvas_bounds?;
    let resolution = view.effective_resolution();
    let geometry = ViewportGeometry::new(
        f32::from(bounds.size.width),
        f32::from(bounds.size.height),
        resolution.0,
        resolution.1,
        view.scale_mode,
    );
    let geometry = if view.scale_mode == ScaleMode::NativeOneToOne {
        geometry.with_native_scroll(view.native_scroll)
    } else {
        geometry
    };
    geometry.map_to_normalized(
        f32::from(position.x - bounds.origin.x),
        f32::from(position.y - bounds.origin.y),
    )
}

/// 包装外部鼠标按钮映射到协议按钮的辅助导出，供点击释放逻辑调用。
pub fn protocol_mouse_button(button: MouseButton) -> nndesk_application::MouseButton {
    map_mouse_button(button)
}
