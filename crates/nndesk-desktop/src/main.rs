//! NNDesk 桌面端唯一组合根入口（Wave 2 接入完整 GPUI 窗口、设备簿与 Iroh 会话接线）。
//!
//! @author kongweiguang

/// 启动桌面端组合根最小骨架，确保 Wave 0 工作区六层依赖和精确 GPUI 锁版本完整可编译。
fn main() {
    let title = nndesk_ui::application_title();
    let alpn = nndesk_transport::protocol_alpn();
    let profile = nndesk_media::default_stream_profile();
    let settings = nndesk_infrastructure::default_app_settings();
    let _ = (title, alpn, profile.target_fps, settings.revision);
}
