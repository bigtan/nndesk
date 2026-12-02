//! NNDesk 基础设施适配 crate：SQLite 设备簿、乐观并发 TOML 设置、加密 Vault 与节点身份、
//! 双向防回环剪贴板、Wake-on-LAN 魔术包、虚拟显示器拓扑安全管理与 Windows 服务/Session 0 适配。
//!
//! @author kongweiguang

pub mod error;
pub mod paths;
pub mod platform;
pub mod security;
pub mod storage;

pub use error::InfraError;
pub use nndesk_application::ports::{
    media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
    storage::{AppSettings, DeviceRepository, SecretVault, SettingsStore, ThemePreference},
    system::{ClipboardPayload, ClipboardPort, WakeOnLanPort},
};
pub use paths::{CONFIG_ROOT_ENV_VAR, DEV_DATA_DIR_NAME, DataDirLayout, RELEASE_DATA_DIR_NAME};
pub use platform::{
    ArboardClipboardBackend, ClipboardBackend, DesktopKind, DisplayAdapterInfo,
    DisplayModeCandidate, DisplayTopologyEntry, DisplayTopologySnapshot, InputLockGuard,
    MAGIC_PACKET_LEN, ManagedWorkerProcess, MemoryClipboardBackend, NNDESK_SERVICE_DISPLAY_NAME,
    NNDESK_SERVICE_NAME, OsProbeOnlyDisplayBackend, ServiceDispatchHooks, SessionSnapshot,
    SessionSupervisorBackend, SessionSystemControlGuard, SpawnedWorkerHandle, SystemClipboardPort,
    SystemControlAdapter, SystemControlBackend, SystemVirtualDisplayPort, UdpWakeOnLanPort,
    VIRTUAL_DISPLAY_STATE_FILENAME, VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION,
    VirtualDisplayDriverBackend, VirtualDisplayDriverKind, VirtualDisplayProbeReport,
    WINDOWS_DEFAULT_DESKTOP, WINDOWS_WINLOGON_DESKTOP, WindowsDisplayBackend, WindowsServiceConfig,
    WindowsSessionSupervisorBackend, WindowsSystemControlBackend, active_console_session_id,
    build_magic_packet, build_worker_command_line, canonical_clipboard_digest,
    classify_virtual_driver, compute_primary_switch_shifts, decode_png_to_rgba,
    detect_input_desktop, encode_rgba_to_png, install_windows_service, is_session_locked,
    probe_from_adapters, query_host_session_snapshot, quote_windows_command_arg,
    run_windows_service_dispatcher, select_best_display_mode, should_use_system_token_for_desktop,
    spawn_worker_in_session, uninstall_windows_service, validate_service_name,
    virtual_display_state_path,
};
pub use security::{
    Argon2Params, EncryptedSecretVault, HybridMasterKeyProvider, LocalSealedKeyFileProvider,
    MasterKeyProvider, MemoryMasterKeyProvider, NODE_IDENTITY_SEED_KEY, NodeIdentityStore,
    PassphraseKeyFileProvider, SystemKeyringMasterKeyProvider, UNATTENDED_PASSWORD_HASH_KEY,
    UnattendedPasswordStore, VAULT_SCHEMA_VERSION, hash_password_argon2id, seed_fingerprint,
    verify_password_argon2id,
};
pub use storage::{
    CURRENT_DEVICE_DB_SCHEMA_VERSION, SettingsRecoveryState, SqliteDeviceRepository,
    TomlSettingsStore, supported_settings_schema_version,
};

/// 返回默认应用设置模板，供基础设施层存储首次初始化使用。
pub fn default_app_settings() -> AppSettings {
    AppSettings::default()
}
