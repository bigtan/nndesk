//! 桌面端扩展偏好、最近协助记录持久化与 Windows 常规系统集成（开机自启注册表 + 防休眠状态）：
//! - 扩展偏好（`ui_preferences.json`）与最近连接（`recent_assist.json`）采用原子临时文件重命名落盘；
//! - 开机自启仅在未设置 `NNDESK_CONFIG_ROOT` 的正式环境读写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\nnDesk`，
//!   绝不污染测试或隔离验收环境的宿主机注册表；
//! - 防休眠调用 Win32 `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED)` 并在退出时复位 `ES_CONTINUOUS`。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

use nndesk_infrastructure::CONFIG_ROOT_ENV_VAR;
use nndesk_ui::{AssistAuthMode, MacKeyMapping, MacModifierTarget, UiExtraPreferences};
use serde::{Deserialize, Serialize};
use tracing::warn;

const UI_PREFS_FILE: &str = "ui_preferences.json";
const RECENT_ASSIST_FILE: &str = "recent_assist.json";
const MAX_RECENT_ASSIST: usize = 6;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedUiPrefs {
    prevent_sleep: bool,
    clipboard_assist_auto_detect: bool,
    file_receive_dir: String,
    allow_same_account_control: bool,
    assist_auth_mode: String,
    allow_assist_file_transfer: bool,
    mac_win: String,
    mac_alt: String,
    mac_ctrl: String,
    server_url: String,
}

impl From<&UiExtraPreferences> for PersistedUiPrefs {
    fn from(prefs: &UiExtraPreferences) -> Self {
        Self {
            prevent_sleep: prefs.prevent_sleep,
            clipboard_assist_auto_detect: prefs.clipboard_assist_auto_detect,
            file_receive_dir: prefs.file_receive_dir.clone(),
            allow_same_account_control: prefs.allow_same_account_control,
            assist_auth_mode: match prefs.assist_auth_mode {
                AssistAuthMode::PinOnly => "pin_only",
                AssistAuthMode::UnattendedOnly => "unattended_only",
                AssistAuthMode::Both => "both",
            }
            .to_owned(),
            allow_assist_file_transfer: prefs.allow_assist_file_transfer,
            mac_win: mac_target_to_str(prefs.mac_key_mapping.win_key).to_owned(),
            mac_alt: mac_target_to_str(prefs.mac_key_mapping.alt_key).to_owned(),
            mac_ctrl: mac_target_to_str(prefs.mac_key_mapping.ctrl_key).to_owned(),
            server_url: prefs.server_url.clone(),
        }
    }
}

impl From<PersistedUiPrefs> for UiExtraPreferences {
    fn from(raw: PersistedUiPrefs) -> Self {
        Self {
            prevent_sleep: raw.prevent_sleep,
            clipboard_assist_auto_detect: raw.clipboard_assist_auto_detect,
            file_receive_dir: raw.file_receive_dir,
            allow_same_account_control: raw.allow_same_account_control,
            assist_auth_mode: match raw.assist_auth_mode.as_str() {
                "unattended_only" => AssistAuthMode::UnattendedOnly,
                "both" => AssistAuthMode::Both,
                _ => AssistAuthMode::PinOnly,
            },
            allow_assist_file_transfer: raw.allow_assist_file_transfer,
            mac_key_mapping: MacKeyMapping {
                win_key: str_to_mac_target(&raw.mac_win, MacModifierTarget::Command),
                alt_key: str_to_mac_target(&raw.mac_alt, MacModifierTarget::Option),
                ctrl_key: str_to_mac_target(&raw.mac_ctrl, MacModifierTarget::Control),
            },
            server_url: raw.server_url,
        }
    }
}

/// 桌面端扩展偏好、最近协助记录与常规系统集成状态管理器。
pub struct DesktopPrefsManager {
    root_dir: PathBuf,
    skip_os_side_effects: bool,
    prefs: Mutex<UiExtraPreferences>,
    recent_targets: Mutex<Vec<String>>,
    sleep_prevented: Mutex<bool>,
}

impl DesktopPrefsManager {
    /// 从数据根目录加载持久化扩展偏好与最近协助记录，并按偏好应用防休眠状态。
    pub fn load(root_dir: &Path) -> Self {
        Self::load_with_isolation(root_dir, false)
    }

    /// 按指定隔离标记加载偏好管理器：`isolated = true` 或设置 `NNDESK_CONFIG_ROOT` 时跳过真实注册表与电源 API 写入。
    pub fn load_with_isolation(root_dir: &Path, isolated: bool) -> Self {
        let prefs = read_json::<PersistedUiPrefs>(&root_dir.join(UI_PREFS_FILE))
            .map(UiExtraPreferences::from)
            .unwrap_or_default();
        let recent = read_json::<Vec<String>>(&root_dir.join(RECENT_ASSIST_FILE))
            .unwrap_or_default()
            .into_iter()
            .take(MAX_RECENT_ASSIST)
            .collect();
        let mgr = Self {
            root_dir: root_dir.to_path_buf(),
            skip_os_side_effects: isolated || is_isolated_config_root(),
            prefs: Mutex::new(prefs.clone()),
            recent_targets: Mutex::new(recent),
            sleep_prevented: Mutex::new(false),
        };
        if prefs.prevent_sleep
            && let Err(err) = mgr.apply_prevent_sleep(true)
        {
            warn!("启动时应用防休眠状态失败：{err}");
        }
        mgr
    }

    /// 读取当前扩展界面偏好快照。
    pub fn ui_preferences(&self) -> UiExtraPreferences {
        self.prefs.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// 原子保存扩展界面偏好并立即投影防休眠状态。
    pub fn save_ui_preferences(&self, next: UiExtraPreferences) -> Result<(), String> {
        let persisted = PersistedUiPrefs::from(&next);
        write_json_atomic(&self.root_dir.join(UI_PREFS_FILE), &persisted)?;
        self.apply_prevent_sleep(next.prevent_sleep)?;
        *self.prefs.lock().unwrap_or_else(|p| p.into_inner()) = next;
        Ok(())
    }

    /// 解析当前生效的接收文件落盘目录（相对路径基于数据根目录，绝对路径直接使用）。
    pub fn resolve_download_dir(&self) -> PathBuf {
        let raw = self.ui_preferences().file_receive_dir;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return self.root_dir.join("downloads");
        }
        let path = PathBuf::from(trimmed);
        if path.is_absolute() {
            path
        } else {
            self.root_dir.join(path)
        }
    }

    /// 读取持久化保存的最近协助目标列表。
    pub fn recent_assist_targets(&self) -> Vec<String> {
        self.recent_targets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 原子保存最近协助目标列表（自动去空与限长）。
    pub fn save_recent_assist_targets(&self, targets: Vec<String>) -> Result<(), String> {
        let cleaned: Vec<String> = targets
            .into_iter()
            .map(|item| item.trim().to_owned())
            .filter(|item| !item.is_empty())
            .take(MAX_RECENT_ASSIST)
            .collect();
        write_json_atomic(&self.root_dir.join(RECENT_ASSIST_FILE), &cleaned)?;
        *self
            .recent_targets
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = cleaned;
        Ok(())
    }

    /// 将「开机自动启动」开关同步至 Windows `HKCU\...\Run\nnDesk`；隔离环境或测试模式下跳过真实注册表写入。
    pub fn apply_auto_start(&self, enabled: bool) -> Result<(), String> {
        if self.skip_os_side_effects || is_isolated_config_root() {
            return Ok(());
        }
        os_power_and_run::set_windows_auto_start(enabled)
    }

    /// 调用操作系统电源执行状态接口实时开关防休眠，并在退出时恢复 `ES_CONTINUOUS`。
    pub fn apply_prevent_sleep(&self, enabled: bool) -> Result<(), String> {
        let mut active = self
            .sleep_prevented
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if *active == enabled {
            return Ok(());
        }
        if !(self.skip_os_side_effects || is_isolated_config_root()) {
            os_power_and_run::set_prevent_sleep(enabled)?;
        }
        *active = enabled;
        Ok(())
    }

    /// 退出应用时强制复位系统防休眠状态。
    pub fn reset_sleep_state(&self) {
        let _ = self.apply_prevent_sleep(false);
    }
}

impl Drop for DesktopPrefsManager {
    fn drop(&mut self) {
        self.reset_sleep_state();
    }
}

/// 检测当前进程是否处于 `NNDESK_CONFIG_ROOT` 隔离环境，隔离时绝不改写宿主机真实注册表。
fn is_isolated_config_root() -> bool {
    std::env::var_os(CONFIG_ROOT_ENV_VAR)
        .map(|val| !val.is_empty())
        .unwrap_or(false)
}

fn mac_target_to_str(target: MacModifierTarget) -> &'static str {
    match target {
        MacModifierTarget::Command => "command",
        MacModifierTarget::Option => "option",
        MacModifierTarget::Control => "control",
    }
}

fn str_to_mac_target(raw: &str, fallback: MacModifierTarget) -> MacModifierTarget {
    match raw {
        "command" => MacModifierTarget::Command,
        "option" => MacModifierTarget::Option,
        "control" => MacModifierTarget::Control,
        _ => fallback,
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("创建偏好存储目录失败：{err}"))?;
    }
    let bytes = serde_json::to_vec_pretty(value).map_err(|err| format!("序列化偏好失败：{err}"))?;
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, bytes).map_err(|err| format!("写入偏好临时文件失败：{err}"))?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("替换偏好文件失败：{err}"));
    }
    Ok(())
}

#[cfg(windows)]
mod os_power_and_run {
    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ES_CONTINUOUS: u32 = 0x8000_0000;
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(es_flags: u32) -> u32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            h_key: isize,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut isize,
        ) -> i32;
        fn RegSetValueExW(
            h_key: isize,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegDeleteValueW(h_key: isize, lp_value_name: *const u16) -> i32;
        fn RegCloseKey(h_key: isize) -> i32;
    }

    /// 通过 `SetThreadExecutionState` 开启或解除系统防休眠状态。
    pub(super) fn set_prevent_sleep(enabled: bool) -> Result<(), String> {
        let flags = if enabled {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        // SAFETY: `SetThreadExecutionState` 仅接收标准位掩码常量且无指针入参。
        let prev = unsafe { SetThreadExecutionState(flags) };
        if prev == 0 {
            return Err("Win32 SetThreadExecutionState 设置防休眠状态失败".to_owned());
        }
        Ok(())
    }

    /// RAII 注册表句柄守卫，确保无论正常返回还是提前出错均精确调用一次 `RegCloseKey`。
    struct RegKeyGuard(isize);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` 由 `RegOpenKeyExW` 成功返回且仅在此处关闭一次。
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }

    /// 写入或删除 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\nnDesk` 开机自启键值。
    pub(super) fn set_windows_auto_start(enabled: bool) -> Result<(), String> {
        let wide_cmd = if enabled {
            let exe =
                std::env::current_exe().map_err(|err| format!("获取当前程序路径失败：{err}"))?;
            let cmd = format!("\"{}\"", exe.display());
            Some(to_wide(&cmd))
        } else {
            None
        };

        let sub_key = to_wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
        let value_name = to_wide("nnDesk");
        let mut raw_hkey: isize = 0;
        // SAFETY: `sub_key` 为有效 NUL 结尾 UTF-16，`raw_hkey` 成功后立即交由 `RegKeyGuard` 托管释放。
        let open_rc = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                sub_key.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut raw_hkey,
            )
        };
        if open_rc != ERROR_SUCCESS {
            return Err(format!("打开开机自启注册表项失败（错误码 {open_rc}）"));
        }
        let hkey = RegKeyGuard(raw_hkey);

        if let Some(wide_cmd) = wide_cmd {
            let byte_len = (wide_cmd.len() * std::mem::size_of::<u16>()) as u32;
            // SAFETY: `wide_cmd` 为有效 NUL 结尾 UTF-16 缓冲，长度字节数严格匹配。
            let rc = unsafe {
                RegSetValueExW(
                    hkey.0,
                    value_name.as_ptr(),
                    0,
                    REG_SZ,
                    wide_cmd.as_ptr().cast::<u8>(),
                    byte_len,
                )
            };
            if rc == ERROR_SUCCESS {
                Ok(())
            } else {
                Err(format!("写入开机自启注册表值失败（错误码 {rc}）"))
            }
        } else {
            // SAFETY: `hkey.0` 已成功打开，`value_name` 以 NUL 结尾。
            let rc = unsafe { RegDeleteValueW(hkey.0, value_name.as_ptr()) };
            if rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                Err(format!("移除开机自启注册表值失败（错误码 {rc}）"))
            }
        }
    }

    fn to_wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }
}

#[cfg(not(windows))]
mod os_power_and_run {
    pub(super) fn set_prevent_sleep(_enabled: bool) -> Result<(), String> {
        Ok(())
    }

    pub(super) fn set_windows_auto_start(_enabled: bool) -> Result<(), String> {
        Err("当前非 Windows 平台暂不支持自动写入开机启动项".to_owned())
    }
}
