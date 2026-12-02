//! 跨平台光标形状像素转换（COLOR / MONOCHROME / MASKED_COLOR → RGBA32）与内容指纹去重器。
//!
//! @author kongweiguang

use nndesk_protocol::CursorShapeUpdate;

/// FNV-1a 64 位偏移基值，用于无外部依赖计算光标形状内容哈希。
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a 64 位素数。
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// 计算光标形状（尺寸、热点、RGBA32 像素）的稳定 64 位指纹，供主控端按 `shape_id` 缓存。
pub fn compute_cursor_shape_id(
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    rgba_pixels: &[u8],
) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for byte in width
        .to_le_bytes()
        .into_iter()
        .chain(height.to_le_bytes())
        .chain(hotspot_x.to_le_bytes())
        .chain(hotspot_y.to_le_bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    for &byte in rgba_pixels {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// 将 DXGI `COLOR`（BGRA32）光标原始缓冲区转换为协议要求的紧凑 RGBA32 `CursorShapeUpdate`。
pub fn convert_color_pointer_to_rgba(
    raw: &[u8],
    width: u32,
    height: u32,
    pitch: u32,
    hotspot_x: u16,
    hotspot_y: u16,
    visible: bool,
) -> Option<CursorShapeUpdate> {
    let w = u16::try_from(width).ok()?;
    let h = u16::try_from(height).ok()?;
    let row_bytes = (width as usize).checked_mul(4)?;
    let pitch_usize = pitch as usize;
    if pitch_usize < row_bytes || raw.len() < pitch_usize.checked_mul(height as usize)? {
        return None;
    }
    let mut rgba = vec![0u8; row_bytes.checked_mul(height as usize)?];
    for y in 0..height as usize {
        let src_row = &raw[y * pitch_usize..y * pitch_usize + row_bytes];
        let dst_row = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
        for x in 0..width as usize {
            let s = x * 4;
            dst_row[s] = src_row[s + 2];
            dst_row[s + 1] = src_row[s + 1];
            dst_row[s + 2] = src_row[s];
            dst_row[s + 3] = src_row[s + 3];
        }
    }
    let shape_id = compute_cursor_shape_id(w, h, hotspot_x, hotspot_y, &rgba);
    Some(CursorShapeUpdate {
        shape_id,
        visible,
        width: w,
        height: h,
        hotspot_x,
        hotspot_y,
        rgba_pixels: rgba,
    })
}

/// 将 DXGI `MONOCHROME`（上半 AND 掩码 + 下半 XOR 掩码）转换为带深浅底可视白边的 RGBA32 光标。
pub fn convert_monochrome_pointer_to_rgba(
    raw: &[u8],
    width: u32,
    total_height: u32,
    pitch: u32,
    hotspot_x: u16,
    hotspot_y: u16,
    visible: bool,
) -> Option<CursorShapeUpdate> {
    if total_height < 2 || !total_height.is_multiple_of(2) {
        return None;
    }
    let height = total_height / 2;
    let w = u16::try_from(width).ok()?;
    let h = u16::try_from(height).ok()?;
    let pitch_usize = pitch as usize;
    if raw.len() < pitch_usize.checked_mul(total_height as usize)? {
        return None;
    }
    let pixel_count = (width as usize).checked_mul(height as usize)?;
    let mut rgba = vec![0u8; pixel_count.checked_mul(4)?];
    let mut xor_mask = vec![0u8; pixel_count];
    let mut has_xor = false;

    for y in 0..height as usize {
        for x in 0..width as usize {
            let byte_idx = x >> 3;
            if byte_idx >= pitch_usize {
                continue;
            }
            let mask_bit = 0x80u8 >> (x & 7);
            let and_set = (raw[y * pitch_usize + byte_idx] & mask_bit) != 0;
            let xor_set = (raw[(y + height as usize) * pitch_usize + byte_idx] & mask_bit) != 0;
            let idx = y * width as usize + x;
            let px = &mut rgba[idx * 4..idx * 4 + 4];
            match (and_set, xor_set) {
                (false, false) => {
                    px.copy_from_slice(&[0, 0, 0, 255]);
                }
                (false, true) => {
                    px.copy_from_slice(&[255, 255, 255, 255]);
                }
                (true, true) => {
                    px.copy_from_slice(&[20, 20, 20, 255]);
                    xor_mask[idx] = 1;
                    has_xor = true;
                }
                (true, false) => {
                    px.copy_from_slice(&[0, 0, 0, 0]);
                }
            }
        }
    }
    if has_xor {
        apply_white_outline_to_xor_rgba(&mut rgba, &xor_mask, width as usize, height as usize);
    }
    let shape_id = compute_cursor_shape_id(w, h, hotspot_x, hotspot_y, &rgba);
    Some(CursorShapeUpdate {
        shape_id,
        visible,
        width: w,
        height: h,
        hotspot_x,
        hotspot_y,
        rgba_pixels: rgba,
    })
}

/// 将 DXGI `MASKED_COLOR` 光标（Windows 11 I-beam 文本光标等）转换为 RGBA32，为 XOR 像素添加 1px 白边。
pub fn convert_masked_color_pointer_to_rgba(
    raw: &[u8],
    width: u32,
    height: u32,
    pitch: u32,
    hotspot_x: u16,
    hotspot_y: u16,
    visible: bool,
) -> Option<CursorShapeUpdate> {
    let w = u16::try_from(width).ok()?;
    let h = u16::try_from(height).ok()?;
    let row_bytes = (width as usize).checked_mul(4)?;
    let pitch_usize = pitch as usize;
    if pitch_usize < row_bytes || raw.len() < pitch_usize.checked_mul(height as usize)? {
        return None;
    }
    let pixel_count = (width as usize).checked_mul(height as usize)?;
    let mut rgba = vec![0u8; pixel_count.checked_mul(4)?];
    let mut xor_mask = vec![0u8; pixel_count];
    let mut has_xor = false;

    for y in 0..height as usize {
        let src_row = &raw[y * pitch_usize..y * pitch_usize + row_bytes];
        for x in 0..width as usize {
            let b = src_row[x * 4];
            let g = src_row[x * 4 + 1];
            let r = src_row[x * 4 + 2];
            let mask = src_row[x * 4 + 3];
            let idx = y * width as usize + x;
            let dst = &mut rgba[idx * 4..idx * 4 + 4];
            if mask == 0 {
                dst.copy_from_slice(&[r, g, b, 255]);
            } else if (r | g | b) != 0 {
                dst.copy_from_slice(&[20, 20, 20, 255]);
                xor_mask[idx] = 1;
                has_xor = true;
            } else {
                dst.copy_from_slice(&[0, 0, 0, 0]);
            }
        }
    }
    if has_xor {
        apply_white_outline_to_xor_rgba(&mut rgba, &xor_mask, width as usize, height as usize);
    }
    let shape_id = compute_cursor_shape_id(w, h, hotspot_x, hotspot_y, &rgba);
    Some(CursorShapeUpdate {
        shape_id,
        visible,
        width: w,
        height: h,
        hotspot_x,
        hotspot_y,
        rgba_pixels: rgba,
    })
}

/// 为反色 XOR 像素的 8 邻域透明像素补充 1px 白色描边，保证深色 IDE 与浅色文档下光标均清晰可见。
fn apply_white_outline_to_xor_rgba(rgba: &mut [u8], xor_mask: &[u8], w: usize, h: usize) {
    if w == 0 || h == 0 || xor_mask.len() != w * h {
        return;
    }
    for y in 0..h {
        let y0 = y.saturating_sub(1);
        let y1 = (y + 1).min(h - 1);
        for x in 0..w {
            let idx = y * w + x;
            if rgba[idx * 4 + 3] != 0 {
                continue;
            }
            let x0 = x.saturating_sub(1);
            let x1 = (x + 1).min(w - 1);
            let mut touches_xor = false;
            'neighbor: for ny in y0..=y1 {
                for nx in x0..=x1 {
                    if xor_mask[ny * w + nx] != 0 {
                        touches_xor = true;
                        break 'neighbor;
                    }
                }
            }
            if touches_xor {
                rgba[idx * 4..idx * 4 + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
    }
}
