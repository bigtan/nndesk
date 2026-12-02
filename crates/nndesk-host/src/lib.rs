//! NNDesk 无头被控端与系统服务库入口，导出 CLI、Session 0 监管器、无头宿主组合根与服务运行器。
//!
//! @author kongweiguang

pub mod bulk_handler;
pub mod cli;
pub mod headless_host;
pub mod service_runner;
pub(crate) mod session_control;
pub mod session_pumps;
pub mod shared_peer;
pub mod supervisor;

pub use cli::{HostCliOptions, HostRunMode, format_usage, parse_cli_args};
pub use headless_host::{HeadlessHostConfig, HeadlessHostRuntime};
pub use service_runner::{VirtualDisplayRestoreGuard, execute_cli, resolve_layout};
pub use supervisor::{Session0Supervisor, SupervisorConfig, SupervisorMetricsSnapshot};
