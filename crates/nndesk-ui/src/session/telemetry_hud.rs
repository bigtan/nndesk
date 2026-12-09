//! 右下角鼠标穿透性能监控浮窗（HUD）：等宽展示连接时长、`UDP P2P` / `RELAY`、
//! 实时 `fps`、码率、`ms` 网络延迟、`ms frm.` 端到端帧处理总耗时（超阈值琥珀/红色告警）、
//! `loss %` 与当前真实分辨率（如 `2560×1440` / `3840×2160 (4K)`）。
//!
//! 严禁附加任何鼠标事件监听以保证鼠标点击穿透到底层远程画布，零硬编码色值。
//!
//! @author kongweiguang

use gpui_kit::{AnyElement, div, prelude::*, px};
use nndesk_domain::{ChromaSubsampling, TelemetrySnapshot, TransportPathKind, VideoCodecKind};

use crate::{
    session::network_popover::{format_bandwidth_label, format_resolution_label},
    theme::ThemeTokens,
};

/// 单帧编码+解码处理总耗时（`ms frm.`）告警等级，用于驱动 HUD 文字语义色。
///
/// 设计依据：编码在被控端 GPU 执行、解码在主控端 GPU 执行，两端流水线并行而非串行阻塞单帧周期；
/// 只要双端之和 `<= 25ms`（1080p/2K/4K 硬编硬解正常区间）即可稳定跑满 60fps+ 丝滑体验，
/// `25~50ms` 标明亮琥珀黄提醒关注负载，`> 50ms` 才标亮红告警（真实编解码瓶颈或积压）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameDelaySeverity {
    /// `<= 25.0 ms`（正常流畅区间）：高对比白字。
    Normal,
    /// `> 25.0 ms && <= 50.0 ms`（编解码耗时偏高预警）：明亮琥珀黄（绝不偏暗偏红）。
    Warning,
    /// `> 50.0 ms`（明显编解码瓶颈或积压）：清晰亮红告警。
    Critical,
}

/// 根据端到端单帧编解码总耗时（毫秒）判定 HUD 告警等级。
pub fn classify_frame_delay_severity(frame_ms: f32) -> FrameDelaySeverity {
    if !frame_ms.is_finite() || frame_ms <= 25.0 {
        FrameDelaySeverity::Normal
    } else if frame_ms <= 50.0 {
        FrameDelaySeverity::Warning
    } else {
        FrameDelaySeverity::Critical
    }
}

/// 从 `TelemetrySnapshot` 提取真实单帧处理总耗时（毫秒）：
/// 优先汇总 `encode_ms + decode_ms`，若尚未上报细分项但存在 `e2e_est_ms > rtt_ms` 则采用差值兜底。
pub fn compute_frame_delay_ms(telemetry: &TelemetrySnapshot) -> f32 {
    let sum = telemetry.encode_ms.max(0.0) + telemetry.decode_ms.max(0.0);
    if sum > 0.0 {
        return sum;
    }
    if telemetry.e2e_est_ms > telemetry.rtt_ms {
        return (telemetry.e2e_est_ms - telemetry.rtt_ms) as f32;
    }
    0.0
}

/// 格式化 HUD 底行的真实分辨率与编解码摘要（如 `3840×2160 (4K) · HEVC HW`、`2560×1440 (2K) · HEVC HW 4:4:4`）。
pub fn format_hud_resolution_summary(
    effective_res: (u32, u32),
    telemetry: &TelemetrySnapshot,
) -> String {
    let res_label = format_resolution_label(effective_res, telemetry);

    let codec = match telemetry.codec {
        Some(VideoCodecKind::Hevc) => "HEVC",
        Some(VideoCodecKind::Av1) => "AV1",
        Some(VideoCodecKind::H264) => "H.264",
        None => "AUTO",
    };
    let accel = if telemetry.hw_accelerated { "HW" } else { "SW" };
    if telemetry.chroma == Some(ChromaSubsampling::Yuv444) {
        format!("{res_label} · {codec} {accel} 4:4:4")
    } else {
        format!("{res_label} · {codec} {accel}")
    }
}

/// 判定当前视口与弹层状态下是否应渲染右下角性能监控浮窗（HUD）：
/// - 用户关闭 HUD 时不渲染；
/// - 无弹出菜单/确认框时始终渲染（含 `520×340` 小窗模式）；
/// - 当控制中心、顶栏浮层或确认模态框展开且窗口处于紧凑小窗尺寸（`< 680×460`）时，自动避让隐藏 HUD，
///   防止窄小视口内菜单边缘将 HUD 文本裁成半截残字，菜单收起后立即恢复显示。
pub fn should_render_telemetry_hud(
    hud_visible: bool,
    has_open_overlay: bool,
    viewport_width: f32,
    viewport_height: f32,
) -> bool {
    if !hud_visible {
        return false;
    }
    if has_open_overlay && (viewport_width < 680.0 || viewport_height < 460.0) {
        return false;
    }
    true
}

/// 渲染位于画布右下角（避开远端任务栏）的半透明等宽性能监控浮窗。
pub fn render(
    elapsed_text: String,
    effective_res: (u32, u32),
    telemetry: &TelemetrySnapshot,
    theme: ThemeTokens,
) -> AnyElement {
    let (path_text, path_color) = match telemetry.path_kind {
        TransportPathKind::DirectLan => ("UDP P2P (LAN)", theme.hud_accent),
        TransportPathKind::DirectWan => ("UDP P2P", theme.hud_accent),
        TransportPathKind::Relay => ("RELAY", theme.hud_warning),
        TransportPathKind::Connecting => ("CONNECTING…", theme.subtle),
    };

    let is_connecting = telemetry.path_kind == TransportPathKind::Connecting;
    let fps_text = if is_connecting {
        "-- fps".to_owned()
    } else {
        format!("{:.0} fps", telemetry.fps.max(0.0))
    };
    let bitrate_text = if is_connecting {
        "--".to_owned()
    } else {
        format_bandwidth_label(telemetry.bitrate_kbps)
    };
    let rtt_text = if is_connecting {
        "-- ms".to_owned()
    } else {
        format!("{} ms", telemetry.rtt_ms)
    };

    let frame_ms = compute_frame_delay_ms(telemetry);
    let frm_text = if is_connecting {
        "-- ms frm.".to_owned()
    } else {
        format!("{frame_ms:.1} ms frm.")
    };
    let frm_color = if is_connecting {
        theme.hud_foreground
    } else {
        match classify_frame_delay_severity(frame_ms) {
            FrameDelaySeverity::Normal => theme.hud_foreground,
            FrameDelaySeverity::Warning => theme.hud_warning,
            FrameDelaySeverity::Critical => theme.hud_danger,
        }
    };

    let loss_pct = telemetry.packet_loss_pct.max(0.0);
    let loss_text = if is_connecting {
        "-- loss".to_owned()
    } else {
        format!("{loss_pct:.1}% loss")
    };
    let loss_color = if is_connecting {
        theme.hud_foreground
    } else if loss_pct >= 5.0 {
        theme.hud_danger
    } else if loss_pct >= 2.0 {
        theme.hud_warning
    } else {
        theme.hud_foreground
    };

    let mode_text = format_hud_resolution_summary(effective_res, telemetry);

    div()
        .id("session-telemetry-hud")
        .absolute()
        .right(px(12.0))
        .bottom(px(46.0))
        .min_w(px(152.0))
        .px(px(11.0))
        .py(px(8.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(theme.hud_border)
        .bg(theme.hud_surface)
        .font_family(ThemeTokens::mono_font_family())
        .text_size(px(11.0))
        .line_height(px(17.0))
        .text_color(theme.hud_foreground)
        .flex()
        .flex_col()
        .child(div().child(elapsed_text))
        .child(div().text_color(path_color).child(path_text))
        .child(div().child(fps_text))
        .child(div().child(bitrate_text))
        .child(div().child(rtt_text))
        .child(div().text_color(frm_color).child(frm_text))
        .child(div().text_color(loss_color).child(loss_text))
        .child(div().child(mode_text))
        .into_any_element()
}
