//! 被控端（Host）会话编排、准入鉴权与流协商模块导出。
//!
//! @author kongweiguang

pub mod auth;
pub mod host_orchestrator;

pub use auth::{DefaultHostAuthVerifier, HostAuthVerifier, negotiate_stream_parameters};
pub use host_orchestrator::{HostSessionConfig, HostSessionOrchestrator, HostSessionRecord};
