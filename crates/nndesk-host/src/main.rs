//! NNDesk 无头被控端与系统服务组合根入口（Wave 4 接入 Windows Service Session 0 代理）。
//!
//! @author kongweiguang

/// 启动无头被控端组合根最小骨架，验证各层契约与依赖边界装配正常。
fn main() {
    let alpn = nndesk_transport::protocol_alpn();
    let profile = nndesk_media::default_stream_profile();
    let settings = nndesk_infrastructure::default_app_settings();
    let _ = (alpn, profile.target_fps, settings.revision);
}
