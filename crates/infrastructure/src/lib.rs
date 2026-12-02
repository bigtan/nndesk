//! NNDesk 基础设施适配 crate（SQLite 设备簿、加密 Vault、TOML 配置、剪贴板、WoL 与系统服务）。
//!
//! @author kongweiguang

pub use nndesk_application::ports::storage::{
    AppSettings, DeviceRepository, SecretVault, SettingsStore, ThemePreference,
};
pub use nndesk_application::ports::system::{ClipboardPayload, ClipboardPort, WakeOnLanPort};

/// 返回默认应用设置模板，供基础设施层存储首次初始化使用。
pub fn default_app_settings() -> AppSettings {
    AppSettings::default()
}
