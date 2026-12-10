//! Windows DXGI HDR / WCG（scRGB FP16）→ SDR（sRGB BGRA8）归一化数学与状态机策略模块。
//!
//! 设计原因与跨平台分层取舍：
//! - 将与 Win32 / D3D11 句柄无关的数学公式、SDR 白电平缩放系数、`IDXGIOutput6` 色彩空间判定、
//!   动态 HDR ↔ WCG 状态迁移规则及永久/设备级降级策略收敛在本模块，作为 `win_dxgi_hdr.rs`
//!   的唯一真值源，同时支持在 macOS / Linux / Windows 全平台运行单元测试锁死回归。
//! - 严格遵循上游 RustDesk `#16033` 的归一化语义：按 `DISPLAYCONFIG_SDR_WHITE_LEVEL`
//!   （单位：1000 = 80 nits = scRGB 1.0）归一化并钳位至 `[0, 1]` 后执行精确 IEC 61966-2-1
//!   sRGB OETF 传递函数，确保 SDR 桌面内容 1:1 还原而不引入压缩白点的 Tone-Map Roll-Off 偏暗。
//!
//! @author kongweiguang

use std::time::Duration;

/// Win32 `DISPLAYCONFIG_SDR_WHITE_LEVEL` 基准值：`1000` 对应 80 nits（scRGB 线性值 `1.0`）。
pub const DISPLAYCONFIG_SDR_WHITE_LEVEL_DEFAULT: u32 = 1000;

/// Win32 `DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020` 的底层枚举数值（用于区分 HDR 与 WCG）。
pub const DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020_RAW: i32 = 12;

/// 动态刷新显示输出 HDR 状态与 SDR 内容亮度滑块的最小周期（1 秒）。
pub const HDR_OUTPUT_STATE_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

/// IEC 61966-2-1 标准 sRGB 分段传递函数的线性区阈值。
pub const SRGB_LINEAR_THRESHOLD: f32 = 0.003_130_8;

/// 单个 DXGI 显示输出当前的 HDR 归一化状态快照。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HdrOutputState {
    /// 当前输出是否处于 HDR10（`DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`）模式；
    /// `false` 表示处于 Win11 22H2+ 高级色彩 SDR（WCG）模式，此时 scRGB `1.0` 已是参考白点。
    pub is_hdr: bool,
    /// Win32 `DISPLAYCONFIG_SDR_WHITE_LEVEL` 原始读数（`1000 == 80 nits`）；
    /// 非 HDR（WCG）或查询暂不可用时为 `None`（归一化按 80 nits 即 `1.0` 处理）。
    pub sdr_white_level: Option<u32>,
}

/// HDR 归一化管线初始化或渲染失败的故障分类，用于区分进程级永久停用与单设备回退。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HdrTonemapFailureKind {
    /// 进程内不可恢复故障（如缺失 `d3dcompiler_47.dll` 或 HLSL 着色器编译失败），
    /// 后续所有采集器应直接跳过 FP16 请求，避免反复失败与重建抖动。
    Permanent,
    /// 当前 D3D11 设备/上下文相关故障（如纹理创建、视图绑定或设备重置），
    /// 仅当前采集器回退至 BGRA8 桌面复制，不污染全局进程级开关。
    DeviceScoped,
}

/// 判定给定 HDR 失败分类是否应置位进程级永久禁用标志。
pub const fn should_mark_hdr_tonemap_unavailable(kind: HdrTonemapFailureKind) -> bool {
    matches!(kind, HdrTonemapFailureKind::Permanent)
}

/// 判定 `DXGI_OUTPUT_DESC1::ColorSpace` 原始枚举值是否为 HDR10（PQ / BT.2020）。
///
/// 当 Win11 22H2+ 启用自动色彩管理（ACM / WCG）时，DWM 同样输出 `R16G16B16A16_FLOAT`，
/// 但 `ColorSpace` 为 `DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709`，此函数据此精确区分两者。
pub const fn is_hdr10_dxgi_color_space(color_space_raw: i32) -> bool {
    color_space_raw == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020_RAW
}

/// 将 Win32 `DISPLAYCONFIG_SDR_WHITE_LEVEL` 原始读数换算为着色器常量 `inv_sdr_white`。
///
/// - `Some(level)` 且 `level > 0`：返回 `1000.0 / level as f32`（例如 200 nits 对应 `level = 2500`，返回 `0.4`）；
/// - `None` 或 `Some(0)`：WCG 输出或暂无法读取白电平时保守返回 `1.0`（仅执行 scRGB → sRGB 传递函数）。
pub fn sdr_white_level_to_inv_scale(sdr_white_level: Option<u32>) -> f32 {
    let effective = sdr_white_level
        .filter(|&level| level > 0)
        .unwrap_or(DISPLAYCONFIG_SDR_WHITE_LEVEL_DEFAULT);
    DISPLAYCONFIG_SDR_WHITE_LEVEL_DEFAULT as f32 / effective as f32
}

/// 构造 16 字节对齐的 D3D11 Constant Buffer 参数 `[inv_sdr_white, 0.0, 0.0, 0.0]`。
pub fn hdr_tonemap_cbuffer_params(sdr_white_level: Option<u32>) -> [f32; 4] {
    [sdr_white_level_to_inv_scale(sdr_white_level), 0.0, 0.0, 0.0]
}

/// 计算单通道线性 scRGB 到 sRGB（`0.0..=1.0`）的归一化与 OETF 传递函数，与 HLSL 像素着色器公式 1:1 对齐。
pub fn linear_scrgb_to_srgb_channel(linear_value: f32, inv_sdr_white: f32) -> f32 {
    let lin = (linear_value * inv_sdr_white).clamp(0.0, 1.0);
    if lin <= SRGB_LINEAR_THRESHOLD {
        lin * 12.92
    } else {
        1.055 * lin.powf(1.0 / 2.4) - 0.055
    }
}

/// 将单个线性 scRGB 像素 `[r, g, b]` 按指定 `sdr_white_level` 归一化并编码为不透明 `BGRA8` 字节。
pub fn tonemap_scrgb_pixel_to_bgra8(rgb: [f32; 3], sdr_white_level: Option<u32>) -> [u8; 4] {
    let inv = sdr_white_level_to_inv_scale(sdr_white_level);
    let to_u8 = |ch: f32| -> u8 { (linear_scrgb_to_srgb_channel(ch, inv) * 255.0).round() as u8 };
    [to_u8(rgb[2]), to_u8(rgb[1]), to_u8(rgb[0]), 0xFF]
}

/// 评估周期性查询到的最新输出 HDR 状态与 SDR 白电平是否需要更新着色器常量缓冲：
/// - 若 `queried_is_hdr` 为 `None`（瞬态读取失败），保留 `current.is_hdr`；
/// - 若当前仍处于 HDR 且 `queried_sdr_white_level` 瞬态读取失败（`None`），保留上次有效白电平，不触发回退闪变；
/// - 若从 WCG 切入 HDR、从 HDR 切回 WCG，或 HDR 模式下白电平滑块数值发生变化，返回 `Some(next_state)`。
pub fn evaluate_hdr_output_state_transition(
    current: HdrOutputState,
    queried_is_hdr: Option<bool>,
    queried_sdr_white_level: Option<u32>,
) -> Option<HdrOutputState> {
    let next_is_hdr = queried_is_hdr.unwrap_or(current.is_hdr);
    let next_level = if next_is_hdr {
        queried_sdr_white_level.filter(|&level| level > 0)
    } else {
        None
    };

    if next_is_hdr == current.is_hdr
        && (next_level.is_none() || next_level == current.sdr_white_level)
    {
        return None;
    }

    Some(HdrOutputState {
        is_hdr: next_is_hdr,
        sdr_white_level: next_level,
    })
}

/// 比较两个以 NUL 结尾的 UTF-16 固定设备名缓冲是否均非空且内容严格一致。
///
/// 设计原因：当 `IDXGIOutput::GetDesc()` 瞬态失败回退为全零 `[0u16; 32]` 时，
/// 必须拒绝与空设备名发生误匹配，避免读取到错误的显示器 HDR / SDR 白电平状态。
pub fn wide_device_name_eq(a: &[u16], b: &[u16]) -> bool {
    fn trim(buf: &[u16]) -> &[u16] {
        let end = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
        &buf[..end]
    }
    let a = trim(a);
    !a.is_empty() && a == trim(b)
}
