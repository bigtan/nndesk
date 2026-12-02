//! Windows 原生 DXGI Desktop Duplication (`IDXGIOutputDuplication`) 屏幕采集器：
//! 支持多显示器切换、脏区检测与静态画面 0fps `Unchanged` 节能、硬件光标增量提取、
//! `DXGI_ERROR_ACCESS_LOST` 自动安全重建及 RAII 帧释放防泄漏。
//!
//! @author kongweiguang

use std::{mem::size_of, ptr};

use nndesk_application::{
    AppError,
    ports::media::{
        CaptureOutcome, CapturedFrame, CursorInfo, DirtyRect, DisplayInfo, PixelFormat,
        ScreenCapturer,
    },
};
use nndesk_protocol::CursorShapeUpdate;
use tracing::{debug, warn};
use windows::{
    Win32::{
        Foundation::RECT,
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1},
            Direct3D11::{
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
                D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice,
                ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource,
                ID3D11Texture2D,
            },
            Dxgi::{
                Common::{
                    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
                    DXGI_FORMAT_UNKNOWN,
                },
                CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL,
                DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
                DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
                DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
                DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, IDXGIAdapter1, IDXGIFactory1,
                IDXGIOutput, IDXGIOutput1, IDXGIOutputDuplication,
            },
        },
    },
    core::Interface,
};

use crate::{
    capture::{
        cursor::{
            convert_color_pointer_to_rgba, convert_masked_color_pointer_to_rgba,
            convert_monochrome_pointer_to_rgba,
        },
        win_dxgi_enum::{collect_output_bindings, now_unix_micros, query_os_cursor_visible},
    },
    frame_pool::FrameBufferPool,
};

pub use crate::capture::win_dxgi_enum::enumerate_dxgi_displays;

/// RAII 帧释放守卫：无论抓取过程是否报错或提前返回，均保证调用 `ReleaseFrame` 绝不阻塞 DWM。
struct FrameReleaseGuard<'a> {
    duplication: &'a IDXGIOutputDuplication,
}

impl Drop for FrameReleaseGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: 该守卫仅在 `AcquireNextFrame` 成功后创建，按 DXGI 契约必须配对释放一次。
        let _ = unsafe { self.duplication.ReleaseFrame() };
    }
}

/// Windows DXGI Desktop Duplication 屏幕采集器。
pub struct DxgiScreenCapturer {
    pool: FrameBufferPool,
    selected_display_id: u16,
    device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    duplication: Option<IDXGIOutputDuplication>,
    staging: Option<ID3D11Texture2D>,
    staging_width: u32,
    staging_height: u32,
    staging_format: DXGI_FORMAT,
    dirty_rect_buf: Vec<RECT>,
    pointer_shape_buf: Vec<u8>,
    last_cursor_visible: bool,
    last_cursor_pos: (i32, i32),
    last_shape_id: Option<u64>,
    pending_cursor: Option<CursorInfo>,
    has_presented_initial_frame: bool,
}

// SAFETY: `DxgiScreenCapturer` 通过 `ScreenCapturer: Send` 在单一专用采集 OS 线程间转移所有权，
// 且底层 D3D11 设备在初始化时已启用 `ID3D11Multithread::SetMultithreadProtected(true)`。
unsafe impl Send for DxgiScreenCapturer {}

impl DxgiScreenCapturer {
    /// 创建并初始化 DXGI 桌面复制采集器；`display_id` 为 `None` 时自动绑定主显示器。
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        let bindings = collect_output_bindings()?;
        if bindings.is_empty() {
            return Err(AppError::Media(
                "未检测到任何活跃的桌面 DXGI 显示器".to_owned(),
            ));
        }
        let target_id = match display_id {
            Some(id) if bindings.iter().any(|b| b.info.id == id) => id,
            Some(id) => {
                return Err(AppError::NotFound(format!("未找到 DXGI 显示器 #{id}")));
            }
            None => bindings
                .iter()
                .find(|b| b.info.is_primary)
                .map_or(bindings[0].info.id, |b| b.info.id),
        };
        let mut capturer = Self {
            pool,
            selected_display_id: target_id,
            device: None,
            context: None,
            duplication: None,
            staging: None,
            staging_width: 0,
            staging_height: 0,
            staging_format: DXGI_FORMAT_UNKNOWN,
            dirty_rect_buf: Vec::with_capacity(64),
            pointer_shape_buf: Vec::with_capacity(32 * 32 * 4),
            last_cursor_visible: true,
            last_cursor_pos: (0, 0),
            last_shape_id: None,
            pending_cursor: None,
            has_presented_initial_frame: false,
        };
        capturer.init_duplication_for(target_id)?;
        Ok(capturer)
    }

    /// 主动释放全部 D3D11 / DXGI 句柄，为切换显示器或 `ACCESS_LOST` 重建做好准备。
    fn reset_duplication(&mut self) {
        self.staging = None;
        self.staging_width = 0;
        self.staging_height = 0;
        self.staging_format = DXGI_FORMAT_UNKNOWN;
        self.duplication = None;
        self.context = None;
        self.device = None;
        self.has_presented_initial_frame = false;
    }

    /// 按目标 `display_id` 重新创建 D3D11 设备与 `IDXGIOutputDuplication`。
    fn init_duplication_for(&mut self, display_id: u16) -> Result<(), AppError> {
        self.reset_duplication();
        let bindings = collect_output_bindings()?;
        let binding = bindings
            .iter()
            .find(|b| b.info.id == display_id)
            .or_else(|| bindings.iter().find(|b| b.info.is_primary))
            .or_else(|| bindings.first())
            .ok_or_else(|| AppError::Media("无可用活跃 DXGI 显示输出".to_owned()))?;

        // SAFETY: 标准 Win32 DXGI 工厂枚举与 D3D11 设备创建，全部返回值显式校验。
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()
                .map_err(|err| AppError::Media(format!("CreateDXGIFactory1 失败：{err}")))?;
            let adapter: IDXGIAdapter1 = factory
                .EnumAdapters1(binding.adapter_index)
                .map_err(|err| AppError::Media(format!("EnumAdapters1 失败：{err}")))?;
            let output: IDXGIOutput = adapter
                .EnumOutputs(binding.output_index)
                .map_err(|err| AppError::Media(format!("EnumOutputs 失败：{err}")))?;

            let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|err| AppError::Media(format!("D3D11CreateDevice 失败：{err}")))?;

            let device = device
                .ok_or_else(|| AppError::Media("D3D11CreateDevice 未返回设备句柄".to_owned()))?;
            let context = context
                .ok_or_else(|| AppError::Media("D3D11CreateDevice 未返回上下文句柄".to_owned()))?;
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }

            let output1: IDXGIOutput1 = output
                .cast()
                .map_err(|err| AppError::Media(format!("查询 IDXGIOutput1 失败：{err}")))?;
            let duplication = output1
                .DuplicateOutput(&device)
                .map_err(|err| AppError::Media(format!("DuplicateOutput 失败：{err}")))?;

            self.selected_display_id = binding.info.id;
            self.device = Some(device);
            self.context = Some(context);
            self.duplication = Some(duplication);
            debug!(
                display_id = binding.info.id,
                width = binding.info.width,
                height = binding.info.height,
                "DXGI Desktop Duplication 初始化完成"
            );
        }
        Ok(())
    }

    /// 确保 CPU 可读 staging 纹理与当前桌面纹理尺寸及像素格式完全一致，稳态下零重复创建。
    fn ensure_staging_texture(
        &mut self,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11Texture2D, AppError> {
        if let Some(existing) = &self.staging
            && self.staging_width == desc.Width
            && self.staging_height == desc.Height
            && self.staging_format == desc.Format
        {
            return Ok(existing.clone());
        }
        let device = self
            .device
            .as_ref()
            .ok_or_else(|| AppError::Media("DXGI 采集器尚未初始化 D3D11 设备".to_owned()))?;
        let mut staging_desc = *desc;
        staging_desc.Usage = D3D11_USAGE_STAGING;
        staging_desc.BindFlags = 0;
        staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        staging_desc.MiscFlags = 0;
        staging_desc.MipLevels = 1;
        staging_desc.ArraySize = 1;

        let mut texture = None;
        // SAFETY: `device` 有效，`staging_desc` 字段均经合法填充。
        unsafe {
            device
                .CreateTexture2D(&staging_desc, None, Some(&mut texture))
                .map_err(|err| AppError::Media(format!("创建 DXGI staging 纹理失败：{err}")))?;
        }
        let texture = texture
            .ok_or_else(|| AppError::Media("CreateTexture2D 返回空 staging 纹理".to_owned()))?;
        self.staging = Some(texture.clone());
        self.staging_width = desc.Width;
        self.staging_height = desc.Height;
        self.staging_format = desc.Format;
        Ok(texture)
    }

    /// 提取当前帧的精确脏区矩形列表，供静态跳过与后续局部优化使用。
    fn extract_dirty_rects(
        &mut self,
        duplication: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        width: u32,
        height: u32,
    ) -> Vec<DirtyRect> {
        let total_meta = info.TotalMetadataBufferSize as usize;
        if total_meta == 0 {
            return Vec::new();
        }
        let rect_size = size_of::<RECT>();
        let needed_rects = total_meta.div_ceil(rect_size).max(1);
        if self.dirty_rect_buf.len() < needed_rects {
            self.dirty_rect_buf.resize(needed_rects, RECT::default());
        }
        let mut required_bytes = 0u32;
        let buf_bytes = (self.dirty_rect_buf.len() * rect_size) as u32;
        // SAFETY: 仅在 `AcquireNextFrame` 持有帧期间查询脏区，缓冲区尺寸准确传入。
        let res = unsafe {
            duplication.GetFrameDirtyRects(
                buf_bytes,
                self.dirty_rect_buf.as_mut_ptr(),
                &mut required_bytes,
            )
        };
        if res.is_err() || required_bytes == 0 {
            return Vec::new();
        }
        let count = (required_bytes as usize) / rect_size;
        let mut dirty = Vec::with_capacity(count);
        for rect in &self.dirty_rect_buf[..count.min(self.dirty_rect_buf.len())] {
            let x0 = rect.left.max(0) as u32;
            let y0 = rect.top.max(0) as u32;
            let x1 = (rect.right.max(0) as u32).min(width);
            let y1 = (rect.bottom.max(0) as u32).min(height);
            if x1 > x0 && y1 > y0 {
                dirty.push(DirtyRect {
                    x: x0,
                    y: y0,
                    width: x1 - x0,
                    height: y1 - y0,
                });
            }
        }
        dirty
    }

    /// 增量提取硬件光标位置、可见性（叠加 `GetCursorInfo` 交叉核验防 DWM 软绘误隐）及形状位图。
    fn extract_cursor_info(
        &mut self,
        duplication: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
    ) -> Option<CursorInfo> {
        let mouse_updated = info.LastMouseUpdateTime != 0;
        let shape_updated = info.PointerShapeBufferSize != 0;
        if !mouse_updated && !shape_updated {
            return None;
        }
        if mouse_updated {
            let mut visible = info.PointerPosition.Visible.as_bool();
            if !visible && self.last_cursor_visible && query_os_cursor_visible() {
                visible = true;
            }
            self.last_cursor_visible = visible;
            self.last_cursor_pos = (
                info.PointerPosition.Position.x,
                info.PointerPosition.Position.y,
            );
        }

        let mut shape_update: Option<CursorShapeUpdate> = None;
        if shape_updated {
            let size = info.PointerShapeBufferSize as usize;
            if self.pointer_shape_buf.len() < size {
                self.pointer_shape_buf.resize(size, 0);
            }
            let mut req_size = 0u32;
            let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            // SAFETY: 仅在持有当前帧期间调用 `GetFramePointerShape`，缓冲区长度 >= 所需字节数。
            let got_shape = unsafe {
                duplication.GetFramePointerShape(
                    info.PointerShapeBufferSize,
                    self.pointer_shape_buf.as_mut_ptr().cast(),
                    &mut req_size,
                    &mut shape_info,
                )
            };
            if got_shape.is_ok() {
                let raw = &self.pointer_shape_buf[..size.min(req_size as usize)];
                let hx = u16::try_from(shape_info.HotSpot.x.max(0)).unwrap_or(0);
                let hy = u16::try_from(shape_info.HotSpot.y.max(0)).unwrap_or(0);
                let converted = match shape_info.Type {
                    t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 => {
                        convert_color_pointer_to_rgba(
                            raw,
                            shape_info.Width,
                            shape_info.Height,
                            shape_info.Pitch,
                            hx,
                            hy,
                            self.last_cursor_visible,
                        )
                    }
                    t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 => {
                        convert_monochrome_pointer_to_rgba(
                            raw,
                            shape_info.Width,
                            shape_info.Height,
                            shape_info.Pitch,
                            hx,
                            hy,
                            self.last_cursor_visible,
                        )
                    }
                    t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 => {
                        convert_masked_color_pointer_to_rgba(
                            raw,
                            shape_info.Width,
                            shape_info.Height,
                            shape_info.Pitch,
                            hx,
                            hy,
                            self.last_cursor_visible,
                        )
                    }
                    _ => None,
                };
                if let Some(update) = converted
                    && self.last_shape_id != Some(update.shape_id)
                {
                    self.last_shape_id = Some(update.shape_id);
                    shape_update = Some(update);
                }
            }
        }

        Some(CursorInfo {
            x: self.last_cursor_pos.0,
            y: self.last_cursor_pos.1,
            visible: self.last_cursor_visible,
            shape_update,
        })
    }
}

impl ScreenCapturer for DxgiScreenCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        enumerate_dxgi_displays()
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.init_duplication_for(display_id)
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        if self.duplication.is_none()
            && let Err(err) = self.init_duplication_for(self.selected_display_id)
        {
            warn!("DXGI 重建尚未就绪：{err}");
            return Ok(CaptureOutcome::AccessLost);
        }
        let duplication = match &self.duplication {
            Some(dup) => dup.clone(),
            None => return Ok(CaptureOutcome::AccessLost),
        };

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop_resource = None;
        // SAFETY: `AcquireNextFrame` 成功返回后立即由 `FrameReleaseGuard` 托管释放。
        let acquire_res = unsafe {
            duplication.AcquireNextFrame(timeout_ms, &mut frame_info, &mut desktop_resource)
        };

        if let Err(err) = acquire_res {
            let code = err.code();
            if code == DXGI_ERROR_WAIT_TIMEOUT {
                return Ok(CaptureOutcome::Unchanged);
            }
            if code == DXGI_ERROR_ACCESS_LOST || code == DXGI_ERROR_INVALID_CALL {
                warn!("DXGI 桌面复制句柄失效 ({code:?})，准备安全重建");
                self.reset_duplication();
                let _ = self.init_duplication_for(self.selected_display_id);
                return Ok(CaptureOutcome::AccessLost);
            }
            return Err(AppError::Media(format!(
                "DXGI AcquireNextFrame 失败：{err}"
            )));
        }

        let _release_guard = FrameReleaseGuard {
            duplication: &duplication,
        };
        let cursor = self.extract_cursor_info(&duplication, &frame_info);
        if let Some(latest) = cursor {
            self.pending_cursor = Some(merge_cursor_updates(self.pending_cursor.take(), latest));
        }

        if self.has_presented_initial_frame
            && frame_info.LastPresentTime == 0
            && frame_info.AccumulatedFrames == 0
        {
            // 纯光标帧返回 Unchanged 节能，但未发出的光标形状与位置已保留在 `pending_cursor`，绝不丢失。
            return Ok(CaptureOutcome::Unchanged);
        }

        let resource = match desktop_resource {
            Some(res) => res,
            None => return Ok(CaptureOutcome::Unchanged),
        };
        let desktop_tex: ID3D11Texture2D = resource.cast().map_err(|err| {
            AppError::Media(format!("DXGI 桌面资源转换 ID3D11Texture2D 失败：{err}"))
        })?;

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `desktop_tex` 有效。
        unsafe { desktop_tex.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        {
            return Err(AppError::Media(format!(
                "DXGI 桌面纹理格式 {:?} 非 BGRA8，拒绝按 4 字节步长误拷贝",
                desc.Format
            )));
        }

        let dirty_rects =
            self.extract_dirty_rects(&duplication, &frame_info, desc.Width, desc.Height);
        let staging = self.ensure_staging_texture(&desc)?;
        let context = self
            .context
            .as_ref()
            .ok_or_else(|| AppError::Media("DXGI 采集上下文缺失".to_owned()))?;

        // SAFETY: GPU -> staging 拷贝并在读取后立即 Unmap，确保随后快速归还 DWM 帧。
        let (stride, data) = unsafe {
            let dst_res: ID3D11Resource = staging.cast().map_err(|err| {
                AppError::Media(format!("staging 转换 ID3D11Resource 失败：{err}"))
            })?;
            let src_res: ID3D11Resource = desktop_tex.cast().map_err(|err| {
                AppError::Media(format!("desktop_tex 转换 ID3D11Resource 失败：{err}"))
            })?;
            context.CopyResource(&dst_res, &src_res);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|err| AppError::Media(format!("映射 staging 纹理失败：{err}")))?;

            let row_bytes = (desc.Width as usize) * 4;
            let total_bytes = row_bytes * (desc.Height as usize);
            let src_pitch = mapped.RowPitch as usize;
            let src_base = mapped.pData.cast::<u8>();
            if src_base.is_null() || src_pitch < row_bytes {
                context.Unmap(&dst_res, 0);
                return Err(AppError::Media(format!(
                    "DXGI staging 纹理映射无效：null={}, row_pitch={src_pitch}, min={row_bytes}",
                    src_base.is_null()
                )));
            }
            let mut pooled = self.pool.acquire_sized(total_bytes);
            let dst_slice = pooled.as_vec_mut();
            if src_pitch == row_bytes {
                ptr::copy_nonoverlapping(src_base, dst_slice.as_mut_ptr(), total_bytes);
            } else {
                for row in 0..desc.Height as usize {
                    ptr::copy_nonoverlapping(
                        src_base.add(row * src_pitch),
                        dst_slice.as_mut_ptr().add(row * row_bytes),
                        row_bytes,
                    );
                }
            }
            context.Unmap(&dst_res, 0);
            (row_bytes as u32, pooled.into_vec())
        };

        self.has_presented_initial_frame = true;
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: self.selected_display_id,
            width: desc.Width,
            height: desc.Height,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: now_unix_micros(),
            dirty_rects,
            data,
            cursor: self.pending_cursor.take(),
        }))
    }
}

/// 合并两次光标增量：保留尚未发送的旧 `shape_update`（除非新更新提供了更新的形状），避免纯光标帧被跳过时永久丢失图标变更。
fn merge_cursor_updates(previous: Option<CursorInfo>, mut latest: CursorInfo) -> CursorInfo {
    if latest.shape_update.is_none()
        && let Some(prev) = previous
    {
        latest.shape_update = prev.shape_update;
    }
    latest
}
