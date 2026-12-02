//! macOS VideoToolbox 编解码跨平台纯策略模块（无平台 `cfg` 门控，可在三端全量单测）：
//! 封装 Apple Silicon / Intel 低延迟速率控制决策、H.264 Level 5.2 宏块率帧率封顶、
//! `DataRateLimits` 启用条件、SDR BT.709 / HDR10 BT.2020-PQ VUI 色彩映射，以及
//! `kVTInvalidSessionErr (-12903)` 休眠恢复与 250ms IDR 节流状态机。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_domain::{ColorDepth, VideoCodecKind};

/// H.264 Level 5.2 规范最大宏块处理速率（ITU-T H.264 Table A-1 `MaxMBPS`）。
pub const H264_LEVEL_5_2_MAX_MBPS: u64 = 2_073_600;

/// macOS 休眠/唤醒或 GPU 重置时 VideoToolbox 返回的会话失效错误码（`kVTInvalidSessionErr`）。
pub const VT_INVALID_SESSION_ERR: i32 = -12903;

/// 解码异常时向上游请求 IDR 的最小节流间隔，避免丢包抖动期引发 IDR 风暴。
pub const VT_IDR_THROTTLE_WINDOW: Duration = Duration::from_millis(250);

/// 连续解码失败达到该阈值后强制重建 `VTDecompressionSession`。
pub const VT_RECREATE_ERROR_THRESHOLD: u32 = 3;

/// 决定是否尝试开启 VideoToolbox `EnableLowLatencyRateControl`：
/// H.264 在 Apple Silicon 与 Intel 上均稳定支持低延迟模式；
/// HEVC 在 Intel x86_64 机型上低延迟速率控制常失败或掉帧，仅在 ARM64 优先尝试，失败时仍可回退标准模式。
pub const fn should_try_low_latency(codec: VideoCodecKind, is_arm64: bool) -> bool {
    match codec {
        VideoCodecKind::H264 => true,
        VideoCodecKind::Hevc => is_arm64,
        VideoCodecKind::Av1 => false,
    }
}

/// 按 H.264 Level 5.2 最大宏块速率（`MaxMBPS = 2_073_600`）对 `ExpectedFrameRate` 封顶：
/// 避免 4K120 / 5K60 场景下向 VideoToolbox 传入超出 Level 5.2 上限的帧率导致会话拒配或掉帧；
/// HEVC 及非法尺寸（宽或高为 0）保持原始目标帧率不变。
pub const fn cap_expected_fps(codec: VideoCodecKind, width: u32, height: u32, fps: u16) -> u16 {
    if !matches!(codec, VideoCodecKind::H264) || width == 0 || height == 0 || fps == 0 {
        return fps;
    }
    let mb_w = (width as u64).div_ceil(16);
    let mb_h = (height as u64).div_ceil(16);
    let mb_per_frame = mb_w.saturating_mul(mb_h);
    if mb_per_frame == 0 {
        return fps;
    }
    let level_limit = H264_LEVEL_5_2_MAX_MBPS / mb_per_frame;
    let clamped_limit = if level_limit == 0 {
        1
    } else if level_limit > u16::MAX as u64 {
        u16::MAX
    } else {
        level_limit as u16
    };
    if fps < clamped_limit {
        fps
    } else {
        clamped_limit
    }
}

/// 判断是否应为编码会话配置硬字节窗口 `kVTCompressionPropertyKey_DataRateLimits`：
/// 低延迟模式下禁用 `DataRateLimits`，防止 4K 全屏突变帧突破硬窗口被 VideoToolbox 直接丢弃；
/// 标准速率控制模式下 `AverageBitRate` 仅作长期均值，需配合每秒字节上限约束瞬时码率尖峰。
pub const fn should_apply_data_rate_limits(low_latency: bool) -> bool {
    !low_latency
}

/// 将目标码率（kbps）换算为 `DataRateLimits` 所需的每秒字节上限（至少 1 B/s 避免非法零值）。
pub const fn data_rate_limit_bytes_per_sec(bitrate_kbps: u32) -> i64 {
    let bps = (bitrate_kbps as i64) * 1000 / 8;
    if bps <= 0 { 1 } else { bps }
}

/// VideoToolbox VUI 色域基色枚举（对应 `kCVImageBufferColorPrimaries_*`）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum VtColorPrimaries {
    ItuR709,
    SmpteC,
    ItuR2020,
}

/// VideoToolbox VUI 传递函数枚举（对应 `kCVImageBufferTransferFunction_*`）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum VtTransferFunction {
    ItuR709,
    SmpteSt2084Pq,
}

/// VideoToolbox VUI YCbCr 转换矩阵枚举（对应 `kCVImageBufferYCbCrMatrix_*`）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum VtYCbCrMatrix {
    ItuR709,
    ItuR601,
    ItuR2020,
}

/// 编码器写入比特流 VUI 的完整色彩配置三元组。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct VtColorimetry {
    pub primaries: VtColorPrimaries,
    pub transfer: VtTransferFunction,
    pub matrix: VtYCbCrMatrix,
    pub is_hdr10: bool,
}

impl VtColorimetry {
    /// 标准桌面 SDR BT.709 配置（Rec.709 基色 / 传递函数 / 矩阵）。
    pub const fn sdr_bt709() -> Self {
        Self {
            primaries: VtColorPrimaries::ItuR709,
            transfer: VtTransferFunction::ItuR709,
            matrix: VtYCbCrMatrix::ItuR709,
            is_hdr10: false,
        }
    }

    /// 10-bit HDR10 BT.2020-PQ 配置（Rec.2020 基色与矩阵 + SMPTE ST.2084 PQ）。
    pub const fn hdr10_bt2020_pq() -> Self {
        Self {
            primaries: VtColorPrimaries::ItuR2020,
            transfer: VtTransferFunction::SmpteSt2084Pq,
            matrix: VtYCbCrMatrix::ItuR2020,
            is_hdr10: true,
        }
    }

    /// 兼容传统 BT.601 SDR 配置。
    pub const fn sdr_bt601() -> Self {
        Self {
            primaries: VtColorPrimaries::SmpteC,
            transfer: VtTransferFunction::ItuR709,
            matrix: VtYCbCrMatrix::ItuR601,
            is_hdr10: false,
        }
    }

    /// 广色域 BT.2020 SDR 配置（BT.2020 基色与矩阵 + BT.709 伽马传递）。
    pub const fn sdr_bt2020() -> Self {
        Self {
            primaries: VtColorPrimaries::ItuR2020,
            transfer: VtTransferFunction::ItuR709,
            matrix: VtYCbCrMatrix::ItuR2020,
            is_hdr10: false,
        }
    }
}

/// 按编码标准与色深选择 VideoToolbox VUI 色彩配置：
/// 仅 HEVC 10-bit 输出 HDR10 BT.2020-PQ（H.264 在 VideoToolbox 不支持 10-bit），其余统一使用 SDR BT.709。
pub const fn select_vt_colorimetry(
    codec: VideoCodecKind,
    color_depth: ColorDepth,
) -> VtColorimetry {
    match (codec, color_depth) {
        (VideoCodecKind::Hevc, ColorDepth::Bit10) => VtColorimetry::hdr10_bt2020_pq(),
        _ => VtColorimetry::sdr_bt709(),
    }
}

/// 解码异常恢复动作指令，供 `MacVtDecoder` 执行会话重建与关键帧请求。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VtDecodeRecoveryAction {
    /// 是否必须立即销毁并重建 `VTDecompressionSession`（命中 `-12903` 或连续错误超阈值）。
    pub should_recreate_session: bool,
    /// 本次是否通过了 250ms 节流窗口，可以向上游发送新的 IDR 请求。
    pub should_request_idr: bool,
}

/// 解码端 `kVTInvalidSessionErr (-12903)` 休眠恢复、连续错误重建与 250ms IDR 节流状态机。
#[derive(Clone, Debug)]
pub struct VtDecodeRecoveryState {
    awaiting_idr: bool,
    consecutive_errors: u32,
    last_idr_request: Option<Instant>,
    idr_throttle: Duration,
    recreate_threshold: u32,
    session_recreate_count: u64,
}

impl Default for VtDecodeRecoveryState {
    fn default() -> Self {
        Self::new()
    }
}

impl VtDecodeRecoveryState {
    /// 使用默认生产参数（250ms IDR 节流、连续 3 次解码失败触发重建）创建状态机。
    pub fn new() -> Self {
        Self::with_policy(VT_IDR_THROTTLE_WINDOW, VT_RECREATE_ERROR_THRESHOLD)
    }

    /// 按自定义节流窗口与重建阈值创建状态机（便于确定性边界单测）。
    pub fn with_policy(idr_throttle: Duration, recreate_threshold: u32) -> Self {
        Self {
            awaiting_idr: false,
            consecutive_errors: 0,
            last_idr_request: None,
            idr_throttle,
            recreate_threshold: recreate_threshold.max(1),
            session_recreate_count: 0,
        }
    }

    /// 返回当前是否正在丢弃非关键帧并等待下一个 IDR 恢复。
    pub fn is_awaiting_idr(&self) -> bool {
        self.awaiting_idr
    }

    /// 返回当前连续解码错误计数。
    pub fn consecutive_errors(&self) -> u32 {
        self.consecutive_errors
    }

    /// 返回自创建/重置以来累计触发的会话重建次数。
    pub fn session_recreate_count(&self) -> u64 {
        self.session_recreate_count
    }

    /// 在 250ms 节流窗口控制下决定本次是否允许发送 IDR 请求。
    pub fn try_request_idr(&mut self, now: Instant) -> bool {
        let allowed = match self.last_idr_request {
            None => true,
            Some(last) => now.saturating_duration_since(last) >= self.idr_throttle,
        };
        if allowed {
            self.last_idr_request = Some(now);
        }
        allowed
    }

    /// 在将一帧送入解码器前检查是否应接收该帧：
    /// 若处于等待 IDR 恢复态，则仅放行 IDR 并退出等待态；非 IDR 帧直接跳过并按 250ms 节流请求 IDR。
    /// 返回 `(accept_frame, should_request_idr)`。
    pub fn gate_incoming_frame(&mut self, is_idr: bool, now: Instant) -> (bool, bool) {
        if !self.awaiting_idr {
            return (true, false);
        }
        if is_idr {
            self.awaiting_idr = false;
            self.consecutive_errors = 0;
            return (true, false);
        }
        (false, self.try_request_idr(now))
    }

    /// 记录一次 VideoToolbox 解码返回非零 `OSStatus`：
    /// - 立即进入 `awaiting_idr` 态避免后续 P 帧花屏；
    /// - 若错误码为 `kVTInvalidSessionErr (-12903)` 或连续错误达到阈值，指示立即重建解码会话并清零错误计数；
    /// - 同时按 250ms 节流窗口决定是否向上游请求 IDR。
    pub fn on_decode_error(&mut self, os_status: i32, now: Instant) -> VtDecodeRecoveryAction {
        self.awaiting_idr = true;
        self.consecutive_errors = self.consecutive_errors.saturating_add(1);

        let should_recreate_session = os_status == VT_INVALID_SESSION_ERR
            || self.consecutive_errors >= self.recreate_threshold;
        if should_recreate_session {
            self.consecutive_errors = 0;
            self.session_recreate_count = self.session_recreate_count.saturating_add(1);
        }

        let should_request_idr = self.try_request_idr(now);
        VtDecodeRecoveryAction {
            should_recreate_session,
            should_request_idr,
        }
    }

    /// 记录一次成功解码，清零连续错误计数。
    pub fn on_decode_success(&mut self) {
        self.consecutive_errors = 0;
    }

    /// 清空恢复状态机（用于 `flush()`、切屏或断线重连后）。
    pub fn reset(&mut self) {
        self.awaiting_idr = false;
        self.consecutive_errors = 0;
        self.last_idr_request = None;
    }
}

/// VideoToolbox 单帧在途编码序号门控与超时重建状态机：
/// 为每次提交分配单调非零 `encode_seq`，1s 回调超时后立刻清零在途期望并置位重建标记，
/// 彻底防止迟到旧帧回调污染状态或误唤醒下一帧 `encode()`。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VtEncodeSeqGate {
    next_seq: usize,
    in_flight_seq: Option<usize>,
    needs_session_rebuild: bool,
}

impl VtEncodeSeqGate {
    /// 创建初始编码序号门控器。
    pub const fn new() -> Self {
        Self {
            next_seq: 0,
            in_flight_seq: None,
            needs_session_rebuild: false,
        }
    }

    /// 为新提交的一帧分配单调非零 `encode_seq` 并登记为当前唯一在途期望序号。
    pub fn begin_frame(&mut self) -> usize {
        self.next_seq = self.next_seq.wrapping_add(1);
        if self.next_seq == 0 {
            self.next_seq = 1;
        }
        self.in_flight_seq = Some(self.next_seq);
        self.next_seq
    }

    /// 校验输出回调携带的 `callback_seq` 是否精确匹配当前在途帧：
    /// 命中时消费该在途状态并返回 `true`；迟到旧帧或无在途帧时返回 `false` 静默丢弃。
    pub fn accept_callback(&mut self, callback_seq: usize) -> bool {
        if callback_seq == 0 || self.in_flight_seq != Some(callback_seq) {
            return false;
        }
        self.in_flight_seq = None;
        true
    }

    /// 编码等待超时时调用：作废当前在途期望序号并标记必须重建编码会话。
    pub fn on_timeout(&mut self) {
        self.in_flight_seq = None;
        self.needs_session_rebuild = true;
    }

    /// 查询会话是否因超时失效而必须在下次编码前重建。
    pub const fn needs_session_rebuild(&self) -> bool {
        self.needs_session_rebuild
    }

    /// 会话重建完成后调用：清空在途期望并复位重建标记，同时保留 `next_seq` 单调递增不回退。
    pub fn mark_session_rebuilt(&mut self) {
        self.in_flight_seq = None;
        self.needs_session_rebuild = false;
    }
}
