//! 被控端（Host）会话编排、准入鉴权与流协商模块导出。
//!
//! @author kongweiguang

pub mod auth;
pub mod host_orchestrator;

pub use auth::{
    DefaultHostAuthVerifier, HostAuthVerifier, negotiate_stream_parameters,
    resolve_h264_profile_hint,
};
pub use host_orchestrator::{
    AssistAuthMode, HostSessionConfig, HostSessionOrchestrator, HostSessionRecord,
};
