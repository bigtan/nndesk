//! 远程桌面会话视图快照可视相等判定与本机显示器物理规格解析（拆离自 `session/lifecycle.rs`）。
//!
//! @author kongweiguang

use gpui_kit::{App, Window};
use nndesk_application::{ViewerSessionSnapshot, ports::media::VirtualDisplaySpec};

use crate::{bridge::SessionCommandBridge, session::capabilities::resolve_local_display_spec};

/// 综合桥接注入与当前窗口显示器属性解析真实本机屏幕规格。
pub(crate) fn resolve_window_local_display_spec(
    bridge: &dyn SessionCommandBridge,
    window: &Window,
    cx: &App,
) -> VirtualDisplaySpec {
    let display = window.display(cx);
    let logical_size = display.as_ref().map(|d| {
        let bounds = d.bounds();
        (f32::from(bounds.size.width), f32::from(bounds.size.height))
    });
    let refresh_hz = display
        .as_ref()
        .and_then(|d| d.refresh_interval())
        .and_then(|interval| {
            let secs = interval.as_secs_f64();
            (secs > 0.0).then(|| (1.0 / secs).round() as u16)
        });
    resolve_local_display_spec(
        bridge.local_display_spec(),
        logical_size,
        window.scale_factor(),
        refresh_hz,
    )
}

/// 比较两份 `ViewerSessionSnapshot` 的所有 UI 展示相关字段（含 `PeerCapabilitiesExt` 扩展的硬编/采集后端与抖动指标），
/// 避免未发生任何可见变化的轮询滴答触发无意义的 GPUI 重绘，同时确保 `PeerCapabilitiesExt` 异步抵达时立即刷新顶栏弹层。
pub(super) fn viewer_snapshot_visibly_equal(
    a: &ViewerSessionSnapshot,
    b: &ViewerSessionSnapshot,
) -> bool {
    a.session_id == b.session_id
        && a.generation == b.generation
        && a.phase == b.phase
        && a.target_endpoint == b.target_endpoint
        && a.access_mode == b.access_mode
        && a.profile == b.profile
        && a.negotiated == b.negotiated
        && a.displays == b.displays
        && a.active_display_id == b.active_display_id
        && a.subscribed_displays == b.subscribed_displays
        && a.force_relay == b.force_relay
        && a.remote_os == b.remote_os
        && a.remote_host_name == b.remote_host_name
        && a.remote_capabilities == b.remote_capabilities
        && a.last_error == b.last_error
        && a.telemetry.path_kind == b.telemetry.path_kind
        && a.telemetry.rtt_ms == b.telemetry.rtt_ms
        && a.telemetry.jitter_ms == b.telemetry.jitter_ms
        && a.telemetry.e2e_est_ms == b.telemetry.e2e_est_ms
        && a.telemetry.bitrate_kbps == b.telemetry.bitrate_kbps
        && a.telemetry.tx_bitrate_kbps == b.telemetry.tx_bitrate_kbps
        && a.telemetry.width == b.telemetry.width
        && a.telemetry.height == b.telemetry.height
        && a.telemetry.codec == b.telemetry.codec
        && a.telemetry.hw_accelerated == b.telemetry.hw_accelerated
        && a.telemetry.host_hw_encode == b.telemetry.host_hw_encode
        && a.telemetry.capture_backend == b.telemetry.capture_backend
        && a.telemetry.chroma == b.telemetry.chroma
        && a.telemetry.remote_addr == b.telemetry.remote_addr
        && a.telemetry.local_addr == b.telemetry.local_addr
        && (a.telemetry.encode_ms * 10.0).round() as i64
            == (b.telemetry.encode_ms * 10.0).round() as i64
        && (a.telemetry.decode_ms * 10.0).round() as i64
            == (b.telemetry.decode_ms * 10.0).round() as i64
        && a.telemetry.fps.round() as i64 == b.telemetry.fps.round() as i64
        && (a.telemetry.packet_loss_pct * 10.0).round() as i64
            == (b.telemetry.packet_loss_pct * 10.0).round() as i64
}
