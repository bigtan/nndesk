//! NNDesk 基础设施适配 crate：SQLite 设备簿、乐观并发 TOML 设置、加密 Vault 与节点身份、
//! 双向防回环剪贴板、Wake-on-LAN 魔术包以及虚拟显示器安全探测骨架。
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
    ArboardClipboardBackend, ClipboardBackend, DisplayAdapterInfo, MAGIC_PACKET_LEN,
    MemoryClipboardBackend, SystemClipboardPort, SystemVirtualDisplayPort, UdpWakeOnLanPort,
    VirtualDisplayDriverBackend, VirtualDisplayDriverKind, VirtualDisplayProbeReport,
    build_magic_packet, canonical_clipboard_digest, classify_virtual_driver, decode_png_to_rgba,
    encode_rgba_to_png, probe_from_adapters,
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
