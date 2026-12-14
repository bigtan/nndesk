//! 跨平台 CPU 帧分辨率上限钳制与定点数双线性/近邻降采样工具：
//! 供 OpenH264 软编（强制守住 `3840×2160` 上限）及 Windows 硬编 CPU 回退路径共用。
//!
//! @author kongweiguang

use nndesk_application::{
    AppError,
    ports::media::{CapturedFrame, PixelFormat},
};

use crate::color::{I420Layout, Nv12Layout};

/// 按协商分辨率上限等比缩放到正偶数编码尺寸，避免超高桌面采集无视对端上限强推超限帧。
/// 当源尺寸已在上限内时原样保持（仅对齐正偶数，绝不无谓放大）。
pub fn clamp_encode_dimensions(
    src_width: u32,
    src_height: u32,
    max_width: u32,
    max_height: u32,
) -> (u32, u32) {
    let even_min2 = |v: u32| (v & !1).max(2);
    if src_width == 0 || src_height == 0 {
        return (even_min2(max_width.max(2)), even_min2(max_height.max(2)));
    }
    if max_width == 0 || max_height == 0 {
        return (even_min2(src_width), even_min2(src_height));
    }
    let cap_w = even_min2(max_width);
    let cap_h = even_min2(max_height);
    if src_width <= cap_w && src_height <= cap_h {
        return (even_min2(src_width), even_min2(src_height));
    }

    let sw = u64::from(src_width);
    let sh = u64::from(src_height);
    let cw = u64::from(cap_w);
    let ch = u64::from(cap_h);
    let (scaled_w, scaled_h) = if sw.saturating_mul(ch) >= cw.saturating_mul(sh) {
        let h = ((sh.saturating_mul(cw) + sw / 2) / sw) as u32;
        (cap_w, h)
    } else {
        let w = ((sw.saturating_mul(ch) + sh / 2) / sh) as u32;
        (w, cap_h)
    };
    (
        even_min2(scaled_w.min(cap_w)),
        even_min2(scaled_h.min(cap_h)),
    )
}

/// 将超出编码分辨率上限的 CPU `CapturedFrame`（BGRA8 / NV12 / I420）缩放至目标偶数尺寸（复用暂存缓冲）。
pub fn downscale_captured_frame_into(
    frame: &CapturedFrame,
    dst_w: u32,
    dst_h: u32,
    dst_buf: &mut Vec<u8>,
) -> Result<CapturedFrame, AppError> {
    if dst_w == 0 || dst_h == 0 || !dst_w.is_multiple_of(2) || !dst_h.is_multiple_of(2) {
        return Err(AppError::Media(format!(
            "CPU 缩放目标分辨率必须为正偶数，实际 {dst_w}x{dst_h}"
        )));
    }
    let dst_stride = match frame.pixel_format {
        PixelFormat::Bgra8 => {
            downscale_bgra8_into(
                &frame.data,
                frame.width,
                frame.height,
                frame.stride,
                dst_w,
                dst_h,
                dst_buf,
            )?;
            dst_w * 4
        }
        PixelFormat::Nv12 => {
            downscale_nv12_into(
                &frame.data,
                frame.width,
                frame.height,
                frame.stride,
                dst_w,
                dst_h,
                dst_buf,
            )?;
            dst_w
        }
        PixelFormat::I420 => {
            downscale_i420_into(
                &frame.data,
                frame.width,
                frame.height,
                dst_w,
                dst_h,
                dst_buf,
            )?;
            dst_w
        }
        other => {
            return Err(AppError::Media(format!(
                "CPU 分辨率缩放暂不支持像素格式 {other:?}"
            )));
        }
    };
    Ok(CapturedFrame {
        display_id: frame.display_id,
        width: dst_w,
        height: dst_h,
        stride: dst_stride,
        pixel_format: frame.pixel_format,
        capture_timestamp_us: frame.capture_timestamp_us,
        dirty_rects: Vec::new(),
        data: std::mem::take(dst_buf),
        cursor: None,
    })
}

/// 对 BGRA8 帧执行快速定点 2x2 盒滤降采样（用于将超高桌面帧压至编码上限）。
fn downscale_bgra8_into(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: u32,
    dst_w: u32,
    dst_h: u32,
    dst: &mut Vec<u8>,
) -> Result<(), AppError> {
    let min_row = (src_w as usize)
        .checked_mul(4)
        .ok_or_else(|| AppError::Media("BGRA8 行宽溢出".to_owned()))?;
    let stride = src_stride as usize;
    if src_w == 0 || src_h == 0 || stride < min_row {
        return Err(AppError::Media("BGRA8 源帧尺寸或步长非法".to_owned()));
    }
    let need = (src_h as usize - 1)
        .checked_mul(stride)
        .and_then(|v| v.checked_add(min_row))
        .ok_or_else(|| AppError::Media("BGRA8 源帧总字节溢出".to_owned()))?;
    if src.len() < need {
        return Err(AppError::Media("BGRA8 源帧缓冲长度不足".to_owned()));
    }
    let dst_row = (dst_w as usize) * 4;
    dst.resize(dst_row * (dst_h as usize), 0);
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    for y in 0..dh {
        let sy = (y * sh) / dh;
        let sy1 = (sy + 1).min(sh - 1);
        let row0 = &src[sy * stride..sy * stride + min_row];
        let row1 = &src[sy1 * stride..sy1 * stride + min_row];
        let out_row = &mut dst[y * dst_row..(y + 1) * dst_row];
        for x in 0..dw {
            let sx = (x * sw) / dw;
            let sx1 = (sx + 1).min(sw - 1);
            let i0 = sx * 4;
            let i1 = sx1 * 4;
            let o = x * 4;
            for c in 0..4 {
                let sum = u16::from(row0[i0 + c])
                    + u16::from(row0[i1 + c])
                    + u16::from(row1[i0 + c])
                    + u16::from(row1[i1 + c]);
                out_row[o + c] = ((sum + 2) >> 2) as u8;
            }
        }
    }
    Ok(())
}

/// 对 NV12 帧按 Y 与交错 UV 平面分别执行缩放。
fn downscale_nv12_into(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: u32,
    dst_w: u32,
    dst_h: u32,
    dst: &mut Vec<u8>,
) -> Result<(), AppError> {
    let src_layout = Nv12Layout::with_strides(src_w, src_h, src_stride, src_stride)?;
    if src.len() < src_layout.total_len {
        return Err(AppError::Media("NV12 源帧缓冲长度不足".to_owned()));
    }
    let dst_layout = Nv12Layout::packed(dst_w, dst_h)?;
    dst.resize(dst_layout.total_len, 0);
    let (src_y, src_uv) = src.split_at(src_layout.y_len);
    let (dst_y, dst_uv) = dst.split_at_mut(dst_layout.y_len);
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    for y in 0..dh {
        let sy = (y * sh) / dh;
        let srow = &src_y[sy * src_layout.y_stride as usize..];
        let drow = &mut dst_y[y * dw..(y + 1) * dw];
        for x in 0..dw {
            drow[x] = srow[(x * sw) / dw];
        }
    }
    let suv_h = sh / 2;
    let duv_h = dh / 2;
    let suv_w = sw / 2;
    let duv_w = dw / 2;
    for y in 0..duv_h {
        let sy = (y * suv_h) / duv_h;
        let srow = &src_uv[sy * src_layout.uv_stride as usize..];
        let drow = &mut dst_uv[y * dw..(y + 1) * dw];
        for x in 0..duv_w {
            let sx = ((x * suv_w) / duv_w) * 2;
            drow[x * 2] = srow[sx];
            drow[x * 2 + 1] = srow[sx + 1];
        }
    }
    Ok(())
}

/// 对紧凑 I420 帧按 Y/U/V 三平面分别执行缩放。
fn downscale_i420_into(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    dst: &mut Vec<u8>,
) -> Result<(), AppError> {
    let src_layout = I420Layout::packed(src_w, src_h)?;
    if src.len() < src_layout.total_len {
        return Err(AppError::Media("I420 源帧缓冲长度不足".to_owned()));
    }
    let dst_layout = I420Layout::packed(dst_w, dst_h)?;
    dst.resize(dst_layout.total_len, 0);
    let (sy_p, srest) = src.split_at(src_layout.y_len);
    let (su_p, sv_p) = srest.split_at(src_layout.u_len);
    let (dy_p, drest) = dst.split_at_mut(dst_layout.y_len);
    let (du_p, dv_p) = drest.split_at_mut(dst_layout.u_len);
    scale_plane(
        sy_p,
        src_w as usize,
        src_h as usize,
        dy_p,
        dst_w as usize,
        dst_h as usize,
    );
    scale_plane(
        su_p,
        (src_w / 2) as usize,
        (src_h / 2) as usize,
        du_p,
        (dst_w / 2) as usize,
        (dst_h / 2) as usize,
    );
    scale_plane(
        sv_p,
        (src_w / 2) as usize,
        (src_h / 2) as usize,
        dv_p,
        (dst_w / 2) as usize,
        (dst_h / 2) as usize,
    );
    Ok(())
}

/// 单通道 8-bit 平面快速缩放到目标尺寸。
fn scale_plane(src: &[u8], sw: usize, sh: usize, dst: &mut [u8], dw: usize, dh: usize) {
    for y in 0..dh {
        let sy = (y * sh) / dh;
        let srow = &src[sy * sw..(sy + 1) * sw];
        let drow = &mut dst[y * dw..(y + 1) * dw];
        for x in 0..dw {
            drow[x] = srow[(x * sw) / dw];
        }
    }
}
