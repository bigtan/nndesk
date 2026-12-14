//! macOS 宿主机电源与系统控制适配入口：防休眠（`sleep`）、默认输出静音（`mute`）、锁屏/注销/重启/关机（`native`）、
//! 两阶段零泄密防窥与真熄屏（`mac_privacy_curtain`）、虚拟显示器能力上报与 `.app` 应用枚举。
//!
//! 设计取舍：
//! - 严禁假开关：`capabilities()` 在运行时动态反射检测 `CGVirtualDisplay` 与两阶段防窥排除协调器绑定状态，诚实上报能力；
//! - 防窥开启强制执行 `prepare_hidden(alpha=0) -> exclusion_sync(&window_ids) -> reveal_curtain(alpha=1)` 两阶段闭环，
//!   若未注入采集窗口排除协调器则拒绝裸开，从根源杜绝黑幕窗被 `ScreenCaptureKit` 采入推流造成远端黑屏自锁。
//!
//! @author kongweiguang

pub mod app_names;
pub mod app_running;
pub mod apps;
mod mute;
#[cfg(target_os = "macos")]
mod native;
mod sleep;

use std::sync::{Arc, Mutex};

use nndesk_application::{
    AppCatalogEntryV2, AppError, MobileViewportFitOutcome, MobileViewportFitParams,
    ports::system::{
        HostPlatformCapabilities, HostPowerControlPort, InstalledAppDescriptor,
        PlatformPermissionPort, RemotePowerAction,
    },
};
use nndesk_domain::{PrivacyScreenMode, VirtualDisplayControlModel};

pub use apps::list_mac_installed_apps_v2;
pub use sleep::{
    MAC_ASSERTION_TYPE_DISPLAY_SLEEP, MAC_ASSERTION_TYPE_SYSTEM_SLEEP, MacSleepInhibitor,
    sanitize_mac_assertion_reason,
};

use crate::{
    error::InfraError,
    platform::{
        mac_privacy_curtain::{
            MacWindowExclusionSyncFn, bind_mac_power_mode_slot, current_mac_privacy_mode,
            hide_mac_privacy_curtain, prepare_mac_privacy_curtain_hidden,
            register_mac_privacy_layout_change_callback, reveal_mac_privacy_curtain,
            set_global_mac_privacy_mode_tag,
        },
        mac_service::MacPermissionChecker,
        viewport_ledger::HostViewportFitController,
        win_apps::validate_launch_path,
    },
};

/// 构造 macOS 宿主机静态基线平台能力声明（运行时动态能力如 `CGVirtualDisplay` 与两阶段防窥由 `MacPowerControl::capabilities` 探测覆盖）。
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
        virtual_display_control_model: VirtualDisplayControlModel::IndexedPerMonitor,
        supports_resident_virtual_display: false,
        missing_permissions,
    }
}

/// macOS 宿主机电源、两阶段零泄密防窥真熄屏与外放静音控制适配器。
#[derive(Default)]
pub struct MacPowerControl {
    permission_checker: MacPermissionChecker,
    mute: mute::MacHostMute,
    viewport_fit: Arc<HostViewportFitController>,
    privacy_exclusion_sync: Option<MacWindowExclusionSyncFn>,
    privacy_hide_cursor: bool,
    active_privacy_mode: Arc<Mutex<PrivacyScreenMode>>,
}

impl MacPowerControl {
    /// 构造默认 macOS 电源与系统控制适配器（自动绑定 `⌃⌥P` 紧急退出状态归零钩子）。
    pub fn new() -> Self {
        let active_privacy_mode = Arc::new(Mutex::new(PrivacyScreenMode::Off));
        bind_mac_power_mode_slot(&active_privacy_mode);
        Self {
            permission_checker: MacPermissionChecker::new(),
            mute: mute::MacHostMute::default(),
            viewport_fit: Arc::new(HostViewportFitController::new()),
            privacy_exclusion_sync: None,
            privacy_hide_cursor: true,
            active_privacy_mode,
        }
    }

    /// 绑定显式构造的活动窗口自适应控制器。
    pub fn with_viewport_fit_controller(
        mut self,
        controller: Arc<HostViewportFitController>,
    ) -> Self {
        self.viewport_fit = controller;
        self
    }

    /// 绑定两阶段防窥窗口排除同步器（含屏幕热插拔异步重排除及 `sync` 返回后防竞态二次校验闭环）。
    pub fn with_privacy_exclusion_synchronizer(
        mut self,
        sync_fn: MacWindowExclusionSyncFn,
        hide_local_cursor: bool,
    ) -> Self {
        bind_mac_power_mode_slot(&self.active_privacy_mode);
        let mode_slot = Arc::clone(&self.active_privacy_mode);
        let sync_clone = Arc::clone(&sync_fn);
        register_mac_privacy_layout_change_callback(Some(Arc::new(move |new_ids| {
            let before = mode_slot
                .lock()
                .map(|g| *g)
                .unwrap_or(PrivacyScreenMode::Off);
            if before == PrivacyScreenMode::Off {
                return;
            }
            if sync_clone(&new_ids).is_ok() {
                // 二次校验：等待采集排除生效期间若已被切为 Off 或被物理 ⌃⌥P 解除，严禁重新 reveal 拉起看门狗！
                let after = mode_slot
                    .lock()
                    .map(|g| *g)
                    .unwrap_or(PrivacyScreenMode::Off);
                if after == PrivacyScreenMode::Off
                    || current_mac_privacy_mode() == PrivacyScreenMode::Off
                {
                    let _ = hide_mac_privacy_curtain();
                    return;
                }
                let _ = reveal_mac_privacy_curtain(after, hide_local_cursor);
            } else {
                let _ = hide_mac_privacy_curtain();
                if let Ok(mut g) = mode_slot.lock() {
                    *g = PrivacyScreenMode::Off;
                }
            }
        })));
        self.privacy_exclusion_sync = Some(sync_fn);
        self.privacy_hide_cursor = hide_local_cursor;
        self
    }

    /// 返回内部活动窗口自适应控制器引用。
    pub fn viewport_fit_controller(&self) -> &Arc<HostViewportFitController> {
        &self.viewport_fit
    }

    /// 查询当前激活的 macOS 防窥模式（若已被物理 `⌃⌥P` 紧急解除则同步返回 `Off`）。
    pub fn privacy_screen_mode(&self) -> PrivacyScreenMode {
        self.active_privacy_mode
            .lock()
            .map(|g| *g)
            .unwrap_or(PrivacyScreenMode::Off)
    }

    /// 供跨平台单测注入内存态激活防窥模式标签（验证 `⌃⌥P` 紧急重置与热插拔二次校验防竞态）。
    pub fn set_simulated_privacy_mode_for_test(&self, mode: PrivacyScreenMode) {
        if let Ok(mut g) = self.active_privacy_mode.lock() {
            *g = mode;
        }
        set_global_mac_privacy_mode_tag(mode);
    }

    /// 执行两阶段零泄密防窥或真熄屏切换：`prepare_hidden(alpha=0) -> sync_exclude(&window_ids) -> reveal_curtain(alpha=1)`。
    pub fn apply_two_phase_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        if mode == PrivacyScreenMode::Off {
            if let Ok(mut guard) = self.active_privacy_mode.lock() {
                *guard = PrivacyScreenMode::Off;
            }
            hide_mac_privacy_curtain()?;
            return Ok(());
        }
        let Some(ref sync_fn) = self.privacy_exclusion_sync else {
            return Err(InfraError::Unsupported {
                feature: "privacy_screen",
                reason: "macOS 防窥需绑定 ScreenCapturer 窗口排除协调器以防黑幕采入推流".to_owned(),
            });
        };
        let window_ids = prepare_mac_privacy_curtain_hidden(mode)?;
        if let Err(err) = sync_fn(&window_ids) {
            let _ = hide_mac_privacy_curtain();
            return Err(err);
        }
        if let Err(err) = reveal_mac_privacy_curtain(mode, self.privacy_hide_cursor) {
            let _ = hide_mac_privacy_curtain();
            return Err(err);
        }
        if let Ok(mut guard) = self.active_privacy_mode.lock() {
            *guard = mode;
        }
        Ok(())
    }
}

impl Drop for MacPowerControl {
    /// 实例释放时若仍处于防窥激活态则自动撤除遮罩幕布并还原 Gamma/光标。
    fn drop(&mut self) {
        if self.privacy_screen_mode() != PrivacyScreenMode::Off {
            let _ = hide_mac_privacy_curtain();
        }
    }
}

impl HostPowerControlPort for MacPowerControl {
    /// 诚实上报 macOS 宿主机支持能力与实时缺失的 TCC 权限列表。
    fn capabilities(&self) -> HostPlatformCapabilities {
        let permissions = self.permission_checker.check_permissions();
        #[cfg(target_os = "macos")]
        {
            let mut caps = mac_host_capabilities(permissions.missing_permissions);
            caps.supports_system_audio = mute::supports_process_tap_runtime();
            caps.supports_virtual_display =
                crate::platform::mac_virtual_display::is_mac_virtual_display_supported();
            caps.supports_resident_virtual_display = caps.supports_virtual_display;
            caps.supports_privacy_screen = self.privacy_exclusion_sync.is_some()
                && crate::platform::mac_privacy_curtain::is_mac_privacy_curtain_supported();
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

    /// 开关 macOS 被控端隐私防窥保护幕（默认映射到 `BlackoutCurtain` / `Off`）。
    fn set_privacy_screen(&self, enabled: bool) -> Result<(), AppError> {
        let mode = if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.apply_two_phase_privacy_mode(mode)
            .map_err(AppError::from)
    }

    /// 精细切换 macOS 被控端防窥模式（`Off` / `BlackoutCurtain` / `MonitorPowerOff` 全黑 Gamma 真熄屏）。
    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), AppError> {
        self.apply_two_phase_privacy_mode(mode)
            .map_err(AppError::from)
    }

    /// macOS 无 Win32 `BlockInput` 等价安全物理输入锁定接口，诚实拒绝而非假成功。
    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Err(AppError::from(InfraError::Unsupported {
            feature: "lock_remote_input",
            reason: "macOS 暂不支持系统级物理键鼠输入锁定".to_owned(),
        }))
    }

    /// 通过 CoreAudio 开关默认输出设备静音，并记录首次静音前的原始状态以便自动恢复。
    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        self.mute.set_muted(muted)
    }

    /// 断开会话时恢复连接前的 macOS 默认音频输出静音态。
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

    /// 枚举 macOS 增强应用目录 V2。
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

    /// 执行 macOS 活动窗口就地自适应或全量还原。
    fn apply_mobile_viewport_fit(
        &self,
        params: MobileViewportFitParams,
    ) -> Result<MobileViewportFitOutcome, AppError> {
        self.viewport_fit.apply(params)
    }
}
