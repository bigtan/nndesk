//! 右下角鼠标穿透性能监控浮窗（HUD）：等宽字体展示真实传输路径、FPS、码率、RTT、端到端耗时与丢包。
//!
//! 严禁阻塞鼠标事件或伪造网络指标；无真实指标时如实标注 `CONNECTING` 或 `0`。
//!
//! @author kongweiguang

use gpui_kit::{AnyElement, div, prelude::*, px};
use nndesk_domain::{ChromaSubsampling, TelemetrySnapshot, TransportPathKind, VideoCodecKind};

use crate::theme::ThemeTokens;

/// 渲染位于画布右下角（避开远端任务栏）的半透明等宽性能监控浮窗。
///
/// 不附加任何交互或鼠标监听以保持鼠标点击穿透到下层远程桌面画布。
pub fn render(
    elapsed_text: String,
    telemetry: &TelemetrySnapshot,
    theme: ThemeTokens,
) -> AnyElement {
    let (path_text, path_color) = match telemetry.path_kind {
        TransportPathKind::DirectLan => ("P2P DIRECT (LAN)", theme.hud_accent),
        TransportPathKind::DirectWan => ("P2P DIRECT (WAN)", theme.hud_accent),
        TransportPathKind::Relay => ("RELAY (ENCRYPTED)", theme.warning),
        TransportPathKind::Connecting => ("CONNECTING…", theme.subtle),
    };

    let fps_text = format!("{:.0} fps", telemetry.fps.max(0.0));
    let bitrate_mbps = f64::from(telemetry.bitrate_kbps) / 1000.0;
    let bitrate_text = format!("{bitrate_mbps:.1} Mbps");
    let rtt_text = format!("{} ms rtt", telemetry.rtt_ms);
    let e2e_text = format!("{} ms e2e", telemetry.e2e_est_ms);
    let loss_text = format!("{:.1}% loss", telemetry.packet_loss_pct.max(0.0));
    let mode_text = format_stream_mode(telemetry);

    div()
        .absolute()
        .right(px(12.0))
        .bottom(px(46.0))
        .min_w(px(142.0))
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
        .child(div().child(e2e_text))
        .child(div().child(loss_text))
        .child(div().child(mode_text))
        .into_any_element()
}

/// 格式化分辨率、编解码器、硬解/软解及 4:4:4 状态摘要。
fn format_stream_mode(telemetry: &TelemetrySnapshot) -> String {
    let res = if telemetry.height > 0 {
        format!("{}P", telemetry.height)
    } else {
        "--".to_owned()
    };
    let codec = match telemetry.codec {
        Some(VideoCodecKind::Hevc) => "HEVC",
        Some(VideoCodecKind::Av1) => "AV1",
        Some(VideoCodecKind::H264) => "H.264",
        None => "AUTO",
    };
    let accel = if telemetry.hw_accelerated { "HW" } else { "SW" };
    if telemetry.chroma == Some(ChromaSubsampling::Yuv444) {
        format!("{res} · {codec} {accel} 4:4:4")
    } else {
        format!("{res} · {codec} {accel}")
    }
}
