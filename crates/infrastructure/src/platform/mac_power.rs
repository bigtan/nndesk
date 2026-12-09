//! macOS 宿主机电源与系统控制适配入口：防休眠（`sleep`）、默认输出静音（`mute`）、锁屏/注销/重启/关机（`native`）
//! 与 `.app` 应用枚举（`apps` / `app_names` / `app_running`）。
//!
//! 设计取舍：
//! - 严禁假开关：`capabilities()` 如实上报 `supports_privacy_screen = false`、`supports_lock_input = false`、
//!   `supports_virtual_display = false`、`supports_ctrl_alt_del = false`；
//! - 本文件只保留能力声明与 `HostPowerControlPort` 组合实现，具体平台调用拆分到子模块，每个子模块低于 500 行；
//! - 防休眠与静音均在 `Drop` 时还原，绝不造成宿主机永久阻止休眠或永久静音。
//!
//! @author kongweiguang

pub mod app_names;
pub mod app_running;
pub mod apps;
mod mute;
#[cfg(target_os = "macos")]
mod native;
mod sleep;

use std::sync::Arc;

use nndesk_application::{
    AppCatalogEntryV2, AppError, MobileViewportFitOutcome, MobileViewportFitParams,
    ports::system::{
        HostPlatformCapabilities, HostPowerControlPort, InstalledAppDescriptor,
        PlatformPermissionPort, RemotePowerAction,
    },
};

pub use apps::list_mac_installed_apps_v2;
pub use sleep::{
    MAC_ASSERTION_TYPE_DISPLAY_SLEEP, MAC_ASSERTION_TYPE_SYSTEM_SLEEP, MacSleepInhibitor,
    sanitize_mac_assertion_reason,
};

use crate::{
    error::InfraError,
    platform::{
        mac_service::MacPermissionChecker, viewport_ledger::HostViewportFitController,
        win_apps::validate_launch_path,
    },
};

/// 构造 macOS 宿主机真实平台能力声明（杜绝假开关，缺失权限从 TCC 探针透传）。
pub fn mac_host_capabilities(missing_permissions: Vec<String>) -> HostPlatformCapabilities {
    HostPlatformCapabilities {
        supports_privacy_screen: false,
        supports_lock_input: false,
        supports_host_mute: true,
        supports_virtual_display: false,
        supports_ctrl_alt_del: false,
        supports_system_audio: true,
        supports_clipboard: true,
        supports_mic_passthrough: false,
        supports_voice_intercom: false,
        supports_display_mode_switch: false,
        supports_display_scale_switch: false,
        supports_quick_launch: true,
        supports_remote_terminal: true,
        missing_permissions,
    }
}

/// macOS 宿主机电源与外放静音控制适配器。
#[derive(Default)]
pub struct MacPowerControl {
    permission_checker: MacPermissionChecker,
    mute: mute::MacHostMute,
    viewport_fit: Arc<HostViewportFitController>,
}

impl MacPowerControl {
    /// 构造默认 macOS 电源与系统控制适配器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 绑定显式构造的活动窗口自适应控制器（对齐 `SystemControlAdapter::with_viewport_fit_controller`）。
    pub fn with_viewport_fit_controller(
        mut self,
        controller: Arc<HostViewportFitController>,
    ) -> Self {
        self.viewport_fit = controller;
        self
    }

    /// 返回内部活动窗口自适应控制器引用，供上层连接断网宽限、重连恢复与冷启动自愈。
    pub fn viewport_fit_controller(&self) -> &Arc<HostViewportFitController> {
        &self.viewport_fit
    }
}

impl HostPowerControlPort for MacPowerControl {
    /// 诚实上报 macOS 宿主机支持能力与实时缺失的 TCC 权限列表（macOS 13.0–14.1 诚实回报不支持 Process Tap 系统音频）。
    fn capabilities(&self) -> HostPlatformCapabilities {
        let permissions = self.permission_checker.check_permissions();
        #[cfg(target_os = "macos")]
        {
            let mut caps = mac_host_capabilities(permissions.missing_permissions);
            caps.supports_system_audio = mute::supports_process_tap_runtime();
            caps
        }
        #[cfg(not(target_os = "macos"))]
        {
            mac_host_capabilities(permissions.missing_permissions)
        }
    }

    /// 执行锁屏、注销、重启或关机；对 macOS 不存在的 `SendCtrlAltDel` 明确返回不支持错误。
    fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), AppError> {
        if matches!(action, RemotePowerAction::SendCtrlAltDel) {
            return Err(AppError::from(InfraError::Unsupported {
                feature: "send_ctrl_alt_del",
                reason: "macOS 不支持 Windows Ctrl+Alt+Del 安全注意序列".to_owned(),
            }));
        }
        #[cfg(target_os = "macos")]
        {
            match action {
                RemotePowerAction::LockScreen => native::lock_screen(),
                RemotePowerAction::SignOut => native::sign_out(),
                RemotePowerAction::Restart => native::restart(),
                RemotePowerAction::Shutdown => native::shutdown(),
                RemotePowerAction::SendCtrlAltDel => unreachable!(),
            }
            .map_err(AppError::from)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(AppError::from(InfraError::Unsupported {
                feature: "mac_power_action",
                reason: format!("当前非 macOS 平台，无法执行 macOS 电源动作 {action:?}"),
            }))
        }
    }

    /// macOS 无公开可靠的被控隐私黑屏 API，诚实拒绝而非假成功。
    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
        Err(AppError::from(InfraError::Unsupported {
            feature: "privacy_screen",
            reason: "macOS 暂不支持被控端隐私黑屏保护".to_owned(),
        }))
    }

    /// macOS 无 Win32 `BlockInput` 等价安全物理输入锁定接口，诚实拒绝而非假成功。
    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Err(AppError::from(InfraError::Unsupported {
            feature: "lock_remote_input",
            reason: "macOS 暂不支持系统级物理键鼠输入锁定".to_owned(),
        }))
    }

    /// 通过 CoreAudio 开关默认输出设备静音，并记录首次静音前的原始状态以便 `Drop` 自动恢复。
    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        self.mute.set_muted(muted)
    }

    /// 断开会话时恢复连接前的 macOS 默认音频输出静音态（未接管时幂等成功）。
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        self.mute.restore()
    }

    /// 枚举 `/Applications` 与 `~/Applications` 下已安装的 `.app` 应用列表。
    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        Ok(apps::list_mac_installed_apps())
    }

    /// 通过 macOS `open` 非阻塞启动目标 `.app` 或可执行程序。
    fn launch_remote_app(
        &self,
        name: &str,
        executable_path: &str,
        args: &[String],
    ) -> Result<(), AppError> {
        let trimmed = validate_launch_path(executable_path).map_err(AppError::from)?;
        #[cfg(target_os = "macos")]
        {
            let mut cmd = std::process::Command::new("open");
            cmd.arg(trimmed);
            if !args.is_empty() {
                cmd.arg("--args").args(args);
            }
            cmd.spawn().map(|_| ()).map_err(|err| {
                AppError::from(InfraError::SystemControl {
                    action: "launch_remote_app",
                    reason: format!("macOS 启动应用 {name}（{trimmed}）失败：{err}"),
                })
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (name, trimmed, args);
            Err(AppError::from(InfraError::Unsupported {
                feature: "quick_launch",
                reason: "当前非 macOS 平台，无法调用 macOS open 启动应用".to_owned(),
            }))
        }
    }

    /// 枚举 macOS 增强应用目录 V2（含 `en.lproj`/`InfoPlist.loctable` 英文原名、运行态与可见窗口标题）。
    fn list_apps_catalog_v2(&self) -> Result<Vec<AppCatalogEntryV2>, AppError> {
        let entries = apps::list_mac_installed_apps_v2().map_err(AppError::from)?;
        Ok(entries
            .into_iter()
            .map(|entry| AppCatalogEntryV2 {
                name: entry.name,
                english_name: entry.english_name,
                executable_path: entry.executable_path,
                icon_key: entry.icon_key,
                is_running: entry.is_running,
                window_titles: entry.window_titles,
            })
            .collect())
    }

    /// 执行 macOS 活动窗口就地自适应或全量还原（基于 Write-Ahead 账本与 AXUIElement 0.15s 超时后端）。
    fn apply_mobile_viewport_fit(
        &self,
        params: MobileViewportFitParams,
    ) -> Result<MobileViewportFitOutcome, AppError> {
        self.viewport_fit.apply(params)
    }
}
