//! 操作系统与局域网外围适配模块：双向防回环剪贴板、Wake-on-LAN 魔术包、
//! 超级屏虚拟显示器拓扑管理以及 Windows SCM 服务 / Session 0 / UAC 适配。
//!
//! @author kongweiguang

pub mod clipboard;
pub mod virtual_display;
pub(crate) mod virtual_display_state;
pub(crate) mod virtual_display_win;
pub mod win_power;
pub mod win_service;
pub mod win_session;
pub mod wol;

pub use clipboard::{
    ArboardClipboardBackend, ClipboardBackend, MemoryClipboardBackend, SystemClipboardPort,
    canonical_clipboard_digest, decode_png_to_rgba, encode_rgba_to_png,
};
pub use virtual_display::{
    DisplayAdapterInfo, DisplayModeCandidate, DisplayTopologyEntry, DisplayTopologySnapshot,
    OsProbeOnlyDisplayBackend, SystemVirtualDisplayPort, VIRTUAL_DISPLAY_STATE_FILENAME,
    VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION, VirtualDisplayDriverBackend, VirtualDisplayDriverKind,
    VirtualDisplayProbeReport, WindowsDisplayBackend, classify_virtual_driver,
    compute_primary_switch_shifts, probe_from_adapters, select_best_display_mode,
    virtual_display_state_path,
};
pub use win_power::{
    InputLockGuard, SessionSystemControlGuard, SystemControlAdapter, SystemControlBackend,
    WindowsSystemControlBackend,
};
pub use win_service::{
    NNDESK_SERVICE_DISPLAY_NAME, NNDESK_SERVICE_NAME, ServiceDispatchHooks, WindowsServiceConfig,
    install_windows_service, run_windows_service_dispatcher, uninstall_windows_service,
    validate_service_name,
};
pub use win_session::{
    DesktopKind, ManagedWorkerProcess, SessionSnapshot, SessionSupervisorBackend,
    SpawnedWorkerHandle, WINDOWS_DEFAULT_DESKTOP, WINDOWS_WINLOGON_DESKTOP,
    WindowsSessionSupervisorBackend, active_console_session_id, build_worker_command_line,
    detect_input_desktop, is_session_locked, query_host_session_snapshot,
    quote_windows_command_arg, should_use_system_token_for_desktop, spawn_worker_in_session,
};
pub use wol::{MAGIC_PACKET_LEN, UdpWakeOnLanPort, build_magic_packet};
