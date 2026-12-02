//! Windows 电源与安全系统控制适配：锁屏、注销、重启、关机、SendSAS（Ctrl+Alt+Del）、键鼠锁定与隐私熄屏。
//!
//! 安全约束：
//! - 任何底层系统调用失败（如缺少 `SeShutdownPrivilege`、未以提权/系统服务运行导致 `BlockInput` 或 `SendSAS` 拒绝访问）
//!   均如实返回结构化错误，绝不返回假成功；
//! - `InputLockGuard` 与 `SessionSystemControlGuard` 在 `Drop` 时强制自动执行 `BlockInput(FALSE)` 与唤醒显示器，
//!   杜绝远控会话断开或 panic 展开后把被控端宿主机键鼠永久锁死或屏幕永久黑屏；
//! - 通过 `SystemControlBackend` trait 实现依赖注入，自动化测试必须使用零副作用模拟后端，严禁触发真实宿主机关机/重启/锁屏/熄屏。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use nndesk_application::RemotePowerAction;

use crate::error::InfraError;

/// 操作系统电源与安全控制底层后端抽象，生产使用 `WindowsSystemControlBackend`，测试注入零副作用桩。
pub trait SystemControlBackend: Send + Sync {
    /// 锁定当前交互式用户桌面（Win32 `LockWorkStation`）。
    fn lock_screen(&self) -> Result<(), InfraError>;

    /// 注销当前用户会话（Win32 `ExitWindowsEx(EWX_LOGOFF)`）。
    fn sign_out(&self) -> Result<(), InfraError>;

    /// 模拟安全注意序列 Ctrl+Alt+Del（动态加载 `sas.dll` 调用 `SendSAS(FALSE)`）。
    fn send_ctrl_alt_del(&self) -> Result<(), InfraError>;

    /// 重启宿主机（申请 `SeShutdownPrivilege` 后调用 `InitiateSystemShutdownExW`）。
    fn restart(&self) -> Result<(), InfraError>;

    /// 关闭宿主机（申请 `SeShutdownPrivilege` 后调用 `InitiateSystemShutdownExW`）。
    fn shutdown(&self) -> Result<(), InfraError>;

    /// 锁定或解除锁定本机物理键鼠输入（Win32 `BlockInput`）。
    fn set_remote_input_locked(&self, locked: bool) -> Result<(), InfraError>;

    /// 开启或关闭隐私防窥黑屏（Win32 `WM_SYSCOMMAND / SC_MONITORPOWER` 熄屏/唤醒）。
    fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError>;

    /// 开启或关闭宿主机默认音频输出设备的系统级静音，并返回变更前的原始静音状态。
    /// 未覆写的自定义桩默认返回 `InfraError::Unsupported`（绝不假成功）。
    fn set_host_audio_muted(&self, _muted: bool) -> Result<bool, InfraError> {
        Err(InfraError::Unsupported {
            feature: "host_audio_mute",
            reason: "当前系统控制后端未实现宿主机扬声器静音控制".to_owned(),
        })
    }
}

/// 记录本适配器当前是否持有输入锁定、隐私黑屏或宿主机扬声器静音接管状态，便于幂等恢复安全默认值。
#[derive(Default)]
struct SystemControlState {
    input_locked: bool,
    privacy_screen_enabled: bool,
    /// 首次开启宿主机静音前读取到的原始物理静音态；用于断开或 `Drop` 时精确还原，绝不造成永久静音。
    original_host_muted: Option<bool>,
    /// 标记当前是否正处于本适配器开启的宿主机静音态，避免重复调用覆盖原始状态或多余触发系统调用。
    host_audio_muted_active: bool,
}

/// 生产级系统电源与安全控制适配器：封装可注入后端、状态追踪与 RAII 安全回滚守卫。
#[derive(Clone)]
pub struct SystemControlAdapter {
    backend: Arc<dyn SystemControlBackend>,
    state: Arc<Mutex<SystemControlState>>,
}

impl Default for SystemControlAdapter {
    fn default() -> Self {
        Self::system()
    }
}

impl SystemControlAdapter {
    /// 构造默认宿主机系统控制适配器（Windows 调用真实 Win32 API，非 Windows 明确返回不支持错误）。
    pub fn system() -> Self {
        Self::with_backend(Arc::new(WindowsSystemControlBackend))
    }

    /// 注入自定义系统控制后端（供零副作用集成测试使用）。
    pub fn with_backend(backend: Arc<dyn SystemControlBackend>) -> Self {
        Self {
            backend,
            state: Arc::new(Mutex::new(SystemControlState::default())),
        }
    }

    /// 锁定当前用户桌面。
    pub fn lock_screen(&self) -> Result<(), InfraError> {
        self.backend.lock_screen()
    }

    /// 注销当前用户会话。
    pub fn sign_out(&self) -> Result<(), InfraError> {
        self.backend.sign_out()
    }

    /// 触发系统安全注意序列（Ctrl+Alt+Del）。
    pub fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        self.backend.send_ctrl_alt_del()
    }

    /// 重启宿主机。
    pub fn restart(&self) -> Result<(), InfraError> {
        self.backend.restart()
    }

    /// 关闭宿主机。
    pub fn shutdown(&self) -> Result<(), InfraError> {
        self.backend.shutdown()
    }

    /// 按协议层 `RemotePowerAction` 派发对应的真实系统电源或安全组合键动作。
    pub fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), InfraError> {
        match action {
            RemotePowerAction::LockScreen => self.lock_screen(),
            RemotePowerAction::SignOut => self.sign_out(),
            RemotePowerAction::Restart => self.restart(),
            RemotePowerAction::Shutdown => self.shutdown(),
            RemotePowerAction::SendCtrlAltDel => self.send_ctrl_alt_del(),
        }
    }

    /// 锁定或解除锁定本机物理键鼠输入，并同步更新内部安全追踪状态。
    pub fn set_remote_input_locked(&self, locked: bool) -> Result<(), InfraError> {
        self.backend.set_remote_input_locked(locked)?;
        let mut guard = self.lock_state()?;
        guard.input_locked = locked;
        Ok(())
    }

    /// 开启或关闭本机隐私防窥黑屏，并同步更新内部安全追踪状态。
    pub fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError> {
        self.backend.set_privacy_screen(enabled)?;
        let mut guard = self.lock_state()?;
        guard.privacy_screen_enabled = enabled;
        Ok(())
    }

    /// 可逆地开启或关闭宿主机默认扬声器静音，并返回变更前的静音状态：
    /// - 首次开启静音（`muted = true`）时记住宿主机连接前的原始静音态 `original_host_muted`；
    /// - 重复调用 `set_host_audio_muted(true)` 或在未静音状态下调用 `set_host_audio_muted(false)` 严格幂等且不覆写原态；
    /// - 若会话结束前未手动关闭静音，`restore_safe_defaults()` / `SessionSystemControlGuard::drop` 自动恢复至原始静音态。
    pub fn set_host_audio_muted(&self, muted: bool) -> Result<bool, InfraError> {
        {
            let guard = self.lock_state()?;
            if muted && guard.host_audio_muted_active {
                return Ok(true);
            }
            if !muted && !guard.host_audio_muted_active {
                return Ok(false);
            }
        }

        let previous = self.backend.set_host_audio_muted(muted)?;
        let mut guard = self.lock_state()?;
        if muted {
            if guard.original_host_muted.is_none() {
                guard.original_host_muted = Some(previous);
            }
            guard.host_audio_muted_active = true;
        } else {
            guard.host_audio_muted_active = false;
            // 原态本就不静音时，手动关闭静音即已回到连接前状态，清空恢复记录；
            // 原态原本就是静音时保留 `Some(true)`，以便退出会话时仍能恢复用户原有静音态。
            if guard.original_host_muted == Some(false) {
                guard.original_host_muted = None;
            }
        }
        Ok(previous)
    }

    /// 查询当前是否由本适配器处于输入锁定状态。
    pub fn is_remote_input_locked(&self) -> bool {
        self.state
            .lock()
            .map(|guard| guard.input_locked)
            .unwrap_or(false)
    }

    /// 查询当前是否由本适配器处于隐私黑屏状态。
    pub fn is_privacy_screen_enabled(&self) -> bool {
        self.state
            .lock()
            .map(|guard| guard.privacy_screen_enabled)
            .unwrap_or(false)
    }

    /// 查询当前是否由本适配器开启了宿主机物理扬声器静音。
    pub fn is_host_audio_muted(&self) -> bool {
        self.state
            .lock()
            .map(|guard| guard.host_audio_muted_active)
            .unwrap_or(false)
    }

    /// 返回首次静音前记录的宿主机原始静音状态（若尚未接管或已完整还原，则为 `None`）。
    pub fn original_host_audio_muted(&self) -> Option<bool> {
        self.state
            .lock()
            .ok()
            .and_then(|guard| guard.original_host_muted)
    }

    /// 立即锁定远端键鼠并返回 RAII `InputLockGuard`；离开作用域或 panic 展开时自动解除锁定。
    pub fn acquire_input_lock_guard(&self) -> Result<InputLockGuard, InfraError> {
        self.set_remote_input_locked(true)?;
        Ok(InputLockGuard {
            adapter: self.clone(),
            armed: true,
        })
    }

    /// 构造绑定当前适配器的会话级 RAII 安全守卫，离开作用域时无条件解除输入锁定、关闭隐私黑屏并还原宿主机扬声器原静音态。
    pub fn session_guard(&self) -> SessionSystemControlGuard {
        SessionSystemControlGuard {
            adapter: self.clone(),
        }
    }

    /// 幂等恢复宿主机安全交互默认状态：逐项解除输入锁定、关闭隐私黑屏并恢复连接前宿主机静音态（单项失败不阻断其余恢复）。
    pub fn restore_safe_defaults(&self) -> Result<(), InfraError> {
        let (need_unlock, need_wake, original_host_muted) = {
            let guard = self.lock_state()?;
            (
                guard.input_locked,
                guard.privacy_screen_enabled,
                guard.original_host_muted,
            )
        };
        if !need_unlock && !need_wake && original_host_muted.is_none() {
            return Ok(());
        }

        let mut failures = Vec::new();
        if need_unlock && let Err(err) = self.set_remote_input_locked(false) {
            failures.push(format!("解除输入锁定失败：{err}"));
        }
        if need_wake && let Err(err) = self.set_privacy_screen(false) {
            failures.push(format!("关闭隐私黑屏失败：{err}"));
        }
        if let Some(original_muted) = original_host_muted {
            match self.backend.set_host_audio_muted(original_muted) {
                Ok(_) => {
                    if let Ok(mut guard) = self.lock_state() {
                        guard.original_host_muted = None;
                        guard.host_audio_muted_active = false;
                    }
                }
                Err(err) => {
                    failures.push(format!("恢复宿主机扬声器静音状态失败：{err}"));
                }
            }
        }

        if failures.is_empty() {
            Ok(())
        } else {
            Err(InfraError::SystemControl {
                action: "restore_safe_defaults",
                reason: failures.join("；"),
            })
        }
    }

    /// 获取内部状态互斥锁。
    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, SystemControlState>, InfraError> {
        self.state.lock().map_err(|_| InfraError::SystemControl {
            action: "state_lock",
            reason: "系统控制状态锁已中毒".to_owned(),
        })
    }
}

/// 键鼠输入锁定 RAII 守卫：离开作用域或发生 panic 展开时强制自动调用 `set_remote_input_locked(false)`。
pub struct InputLockGuard {
    adapter: SystemControlAdapter,
    armed: bool,
}

impl InputLockGuard {
    /// 主动解除输入锁定并返回底层结果；无论成功与否均避免重复释放。
    pub fn release(mut self) -> Result<(), InfraError> {
        self.armed = false;
        self.adapter.set_remote_input_locked(false)
    }
}

impl Drop for InputLockGuard {
    /// 守卫释放时自动解除键鼠锁定，防止异常退出锁死宿主机输入设备。
    fn drop(&mut self) {
        if self.armed {
            let _ = self.adapter.set_remote_input_locked(false);
        }
    }
}

/// 会话级系统控制 RAII 守卫：在会话结束、异常断开或 panic 时强制解除输入锁定与隐私黑屏。
pub struct SessionSystemControlGuard {
    adapter: SystemControlAdapter,
}

impl Drop for SessionSystemControlGuard {
    /// 离开作用域时强制尝试恢复安全交互默认值（幂等）。
    fn drop(&mut self) {
        let _ = self.adapter.restore_safe_defaults();
    }
}

/// 基于真实 Win32 API 的系统电源与安全控制后端；非 Windows 平台显式返回不支持错误。
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsSystemControlBackend;

#[cfg(windows)]
impl SystemControlBackend for WindowsSystemControlBackend {
    fn lock_screen(&self) -> Result<(), InfraError> {
        win_impl::lock_workstation()
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        win_impl::sign_out_session()
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        win_impl::send_sas_ctrl_alt_del()
    }

    fn restart(&self) -> Result<(), InfraError> {
        win_impl::initiate_power_transition(true)
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        win_impl::initiate_power_transition(false)
    }

    fn set_remote_input_locked(&self, locked: bool) -> Result<(), InfraError> {
        win_impl::set_block_input(locked)
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError> {
        win_impl::set_monitor_privacy(enabled)
    }

    fn set_host_audio_muted(&self, muted: bool) -> Result<bool, InfraError> {
        win_impl::set_default_render_audio_muted(muted)
    }
}

#[cfg(not(windows))]
impl SystemControlBackend for WindowsSystemControlBackend {
    fn lock_screen(&self) -> Result<(), InfraError> {
        Err(unsupported_platform_error("lock_screen"))
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        Err(unsupported_platform_error("sign_out"))
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        Err(unsupported_platform_error("send_ctrl_alt_del"))
    }

    fn restart(&self) -> Result<(), InfraError> {
        Err(unsupported_platform_error("restart"))
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        Err(unsupported_platform_error("shutdown"))
    }

    fn set_remote_input_locked(&self, _locked: bool) -> Result<(), InfraError> {
        Err(unsupported_platform_error("lock_remote_input"))
    }

    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), InfraError> {
        Err(unsupported_platform_error("privacy_screen"))
    }

    fn set_host_audio_muted(&self, _muted: bool) -> Result<bool, InfraError> {
        Err(InfraError::Unsupported {
            feature: "host_audio_mute",
            reason: "当前非 Windows 平台暂不支持宿主机物理扬声器静音控制".to_owned(),
        })
    }
}

#[cfg(not(windows))]
fn unsupported_platform_error(action: &'static str) -> InfraError {
    InfraError::SystemControl {
        action,
        reason: "当前非 Windows 平台暂不支持该远端电源/安全系统控制操作".to_owned(),
    }
}

#[cfg(windows)]
mod win_impl {
    use std::{ffi::c_void, mem::size_of, ptr};

    use windows::{
        Win32::{
            Foundation::{
                CloseHandle, ERROR_ACCESS_DENIED, ERROR_NOT_ALL_ASSIGNED, ERROR_SUCCESS,
                GetLastError, HANDLE, LUID, RPC_E_CHANGED_MODE,
            },
            Media::Audio::{
                Endpoints::IAudioEndpointVolume, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole,
                eRender,
            },
            Security::{
                AdjustTokenPrivileges, GetTokenInformation, LookupPrivilegeValueW,
                SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_PRIVILEGES,
                TOKEN_QUERY, TokenElevation,
            },
            System::{
                Com::{
                    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                    CoUninitialize,
                },
                Threading::{GetCurrentProcess, OpenProcessToken},
            },
        },
        core::PCWSTR,
    };

    use crate::error::InfraError;

    const EWX_LOGOFF: u32 = 0x0000_0000;
    const SHTDN_REASON_MAJOR_OTHER: u32 = 0x0000_0000;
    const SHTDN_REASON_FLAG_PLANNED: u32 = 0x8000_0000;
    const HWND_BROADCAST: isize = 0xFFFF;
    const WM_SYSCOMMAND: u32 = 0x0112;
    const SC_MONITORPOWER: usize = 0xF170;
    const SMTO_ABORTIFHUNG: u32 = 0x0002;
    const MONITOR_POWER_OFF: isize = 2;
    const MONITOR_POWER_ON: isize = -1;
    const MONITOR_MESSAGE_TIMEOUT_MS: u32 = 1_000;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn LockWorkStation() -> i32;
        fn ExitWindowsEx(u_flags: u32, dw_reason: u32) -> i32;
        fn BlockInput(f_block_it: i32) -> i32;
        fn SendMessageTimeoutW(
            hwnd: isize,
            msg: u32,
            wparam: usize,
            lparam: isize,
            fu_flags: u32,
            u_timeout: u32,
            lpdw_result: *mut usize,
        ) -> isize;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn InitiateSystemShutdownExW(
            machine_name: *const u16,
            message: *const u16,
            timeout: u32,
            force_apps_closed: i32,
            reboot_after_shutdown: i32,
            reason: u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
        fn SetLastError(dw_err_code: u32);
    }

    /// 进程句柄 RAII 包装，确保 `OpenProcessToken` 获取的令牌必然关闭。
    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` 由 `OpenProcessToken` 成功返回且仅在此处释放一次。
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    /// 动态库句柄 RAII 包装，确保 `LoadLibraryW` 加载的 `sas.dll` 必然卸载。
    struct OwnedLibrary(*mut c_void);

    impl Drop for OwnedLibrary {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` 由 `LoadLibraryW` 成功返回且仅在此处释放一次。
                let _ = unsafe { FreeLibrary(self.0) };
            }
        }
    }

    /// 调用 Win32 `LockWorkStation()` 锁定当前交互式桌面。
    pub(super) fn lock_workstation() -> Result<(), InfraError> {
        // SAFETY: `LockWorkStation` 无入参，调用后立即检查布尔返回值与 OS 错误码。
        unsafe { SetLastError(0) };
        let ok = unsafe { LockWorkStation() };
        if ok != 0 {
            return Ok(());
        }
        let code = unsafe { GetLastError().0 };
        Err(InfraError::SystemControl {
            action: "lock_screen",
            reason: format!(
                "Win32 LockWorkStation 执行失败（OS 错误码 {code}；Session 0 非交互会话无法直接锁屏）"
            ),
        })
    }

    /// 调用 Win32 `ExitWindowsEx(EWX_LOGOFF)` 注销当前交互式用户会话。
    pub(super) fn sign_out_session() -> Result<(), InfraError> {
        unsafe { SetLastError(0) };
        // SAFETY: 注销当前会话参数为标准常量组合。
        let ok = unsafe {
            ExitWindowsEx(
                EWX_LOGOFF,
                SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_FLAG_PLANNED,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let code = unsafe { GetLastError().0 };
        Err(InfraError::SystemControl {
            action: "sign_out",
            reason: format!("Win32 ExitWindowsEx(EWX_LOGOFF) 执行失败（OS 错误码 {code}）"),
        })
    }

    /// 校验提权上下文后动态加载 `sas.dll` 并调用 `SendSAS(FALSE)` 触发安全注意序列。
    pub(super) fn send_sas_ctrl_alt_del() -> Result<(), InfraError> {
        if !is_current_process_elevated()? {
            return Err(InfraError::PermissionDenied {
                action: "send_ctrl_alt_del",
                reason: "发送 Ctrl+Alt+Del（SendSAS）需要以 Windows 系统服务（LocalSystem）或管理员提权上下文运行；请安装并启动 NNDesk 系统服务后重试".to_owned(),
            });
        }

        let dll_wide = to_wide_null("sas.dll");
        unsafe { SetLastError(0) };
        // SAFETY: `dll_wide` 为以 NUL 结尾的 UTF-16 字符串。
        let module = unsafe { LoadLibraryW(dll_wide.as_ptr()) };
        if module.is_null() {
            let code = unsafe { GetLastError().0 };
            return Err(InfraError::SystemControl {
                action: "send_ctrl_alt_del",
                reason: format!("动态加载 sas.dll 失败（OS 错误码 {code}）"),
            });
        }
        let _lib_guard = OwnedLibrary(module);

        let proc_name = b"SendSAS\0";
        unsafe { SetLastError(0) };
        // SAFETY: `module` 有效且 `proc_name` 以 NUL 结尾。
        let symbol = unsafe { GetProcAddress(module, proc_name.as_ptr()) };
        if symbol.is_null() {
            let code = unsafe { GetLastError().0 };
            return Err(InfraError::SystemControl {
                action: "send_ctrl_alt_del",
                reason: format!("未在 sas.dll 中找到 SendSAS 导出函数（OS 错误码 {code}）"),
            });
        }

        // SAFETY: `sas.dll` 导出的 `SendSAS` 签名为 `VOID WINAPI SendSAS(BOOL AsUser)`，且已确认指针非空。
        let send_sas: unsafe extern "system" fn(i32) = unsafe { std::mem::transmute(symbol) };
        unsafe { send_sas(0) };
        Ok(())
    }

    /// 先申请 `SeShutdownPrivilege` 再调用 `InitiateSystemShutdownExW` 执行重启或关机（兼容 Session 0 与交互会话）。
    pub(super) fn initiate_power_transition(reboot: bool) -> Result<(), InfraError> {
        let action = if reboot { "restart" } else { "shutdown" };
        enable_shutdown_privilege(action)?;

        unsafe { SetLastError(0) };
        // SAFETY: 传入空指针表示本机、无倒计时弹窗，使用标准规划关机原因码。
        let ok = unsafe {
            InitiateSystemShutdownExW(
                ptr::null(),
                ptr::null(),
                0,
                1,
                i32::from(reboot),
                SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_FLAG_PLANNED,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let code = unsafe { GetLastError().0 };
        if code == ERROR_ACCESS_DENIED.0 {
            return Err(InfraError::PermissionDenied {
                action,
                reason: "当前账户缺少关机/重启系统权限（ERROR_ACCESS_DENIED），请使用系统服务或管理员权限运行".to_owned(),
            });
        }
        Err(InfraError::SystemControl {
            action,
            reason: format!("Win32 InitiateSystemShutdownExW 执行失败（OS 错误码 {code}）"),
        })
    }

    /// 调用 Win32 `BlockInput` 锁定或解锁宿主机物理键鼠，权限不足时返回清晰中文错误。
    pub(super) fn set_block_input(locked: bool) -> Result<(), InfraError> {
        unsafe { SetLastError(0) };
        // SAFETY: `BlockInput` 仅接收布尔整型参数。
        let ok = unsafe { BlockInput(i32::from(locked)) };
        if ok != 0 {
            return Ok(());
        }
        let code = unsafe { GetLastError().0 };
        // 解锁时若此前本就未锁定，Windows 返回 FALSE 且错误码为 ERROR_SUCCESS，此时按幂等成功处理。
        if !locked && code == ERROR_SUCCESS.0 {
            return Ok(());
        }
        if code == ERROR_ACCESS_DENIED.0 {
            return Err(InfraError::PermissionDenied {
                action: "lock_remote_input",
                reason: "锁定/解锁远端物理键鼠（BlockInput）需要管理员提权或系统服务权限（ERROR_ACCESS_DENIED）".to_owned(),
            });
        }
        Err(InfraError::SystemControl {
            action: "lock_remote_input",
            reason: format!("Win32 BlockInput({locked}) 执行失败（OS 错误码 {code}）"),
        })
    }

    /// 通过 `SendMessageTimeoutW(HWND_BROADCAST, WM_SYSCOMMAND, SC_MONITORPOWER, ...)` 熄灭或唤醒宿主机显示器。
    pub(super) fn set_monitor_privacy(enabled: bool) -> Result<(), InfraError> {
        let lparam = if enabled {
            MONITOR_POWER_OFF
        } else {
            MONITOR_POWER_ON
        };
        let mut msg_result: usize = 0;
        unsafe { SetLastError(0) };
        // SAFETY: `msg_result` 为有效可写栈变量，使用 `SMTO_ABORTIFHUNG` 与 1 秒上限避免被卡死窗口阻塞。
        let ok = unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SYSCOMMAND,
                SC_MONITORPOWER,
                lparam,
                SMTO_ABORTIFHUNG,
                MONITOR_MESSAGE_TIMEOUT_MS,
                &mut msg_result,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let code = unsafe { GetLastError().0 };
        Err(InfraError::SystemControl {
            action: "privacy_screen",
            reason: format!(
                "Win32 隐私黑屏控制（SC_MONITORPOWER={}）失败（OS 错误码 {code}）",
                lparam
            ),
        })
    }

    /// 查询当前进程令牌是否已提权（管理员或 LocalSystem 均为 elevated）。
    fn is_current_process_elevated() -> Result<bool, InfraError> {
        let mut token = HANDLE::default();
        // SAFETY: `GetCurrentProcess()` 返回伪句柄，`token` 由 `OwnedHandle` 托管关闭。
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(
            |err| InfraError::SystemControl {
                action: "send_ctrl_alt_del",
                reason: format!("打开当前进程令牌以检查提权状态失败：{err}"),
            },
        )?;
        let _token_guard = OwnedHandle(token);

        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned = 0u32;
        // SAFETY: 缓冲区大小与 `TOKEN_ELEVATION` 完全匹配。
        unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                Some((&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>()),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned,
            )
        }
        .map_err(|err| InfraError::SystemControl {
            action: "send_ctrl_alt_del",
            reason: format!("查询进程提权状态失败：{err}"),
        })?;

        Ok(elevation.TokenIsElevated != 0)
    }

    /// 为当前进程令牌启用 `SeShutdownPrivilege`，并严格检查 `ERROR_NOT_ALL_ASSIGNED` 防止假成功。
    fn enable_shutdown_privilege(action: &'static str) -> Result<(), InfraError> {
        let mut token = HANDLE::default();
        // SAFETY: 打开当前进程令牌申请调整特权。
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
        }
        .map_err(|err| InfraError::PermissionDenied {
            action,
            reason: format!("打开进程令牌启用关机特权失败：{err}"),
        })?;
        let _token_guard = OwnedHandle(token);

        let priv_name = to_wide_null("SeShutdownPrivilege");
        let mut luid = LUID::default();
        // SAFETY: `priv_name` 以 NUL 结尾，`luid` 可写。
        unsafe { LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(priv_name.as_ptr()), &mut luid) }
            .map_err(|err| InfraError::SystemControl {
                action,
                reason: format!("查询 SeShutdownPrivilege LUID 失败：{err}"),
            })?;

        let mut tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            ..Default::default()
        };
        tp.Privileges[0].Luid = luid;
        tp.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;

        unsafe { SetLastError(0) };
        // SAFETY: `tp` 包含单个有效特权项，调整结果需结合 `GetLastError()` 核验 `ERROR_NOT_ALL_ASSIGNED`。
        unsafe { AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None) }.map_err(
            |err| InfraError::PermissionDenied {
                action,
                reason: format!("启用 SeShutdownPrivilege 特权失败：{err}"),
            },
        )?;

        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_NOT_ALL_ASSIGNED {
            return Err(InfraError::PermissionDenied {
                action,
                reason: "当前进程令牌未分配 SeShutdownPrivilege，无法执行重启或关机；请以管理员或系统服务运行".to_owned(),
            });
        }
        Ok(())
    }

    /// 线程局部 MTA COM 初始化守卫：仅当本次调用成功初始化 COM 时在离开作用域后配对释放，
    /// 若调用线程已处于 STA（`RPC_E_CHANGED_MODE`）则复用既有套间且绝不误调用 `CoUninitialize`。
    struct ComInitGuard {
        should_uninit: bool,
    }

    impl ComInitGuard {
        fn init_mta() -> Result<Self, InfraError> {
            // SAFETY: 按线程初始化 MTA COM 套间，仅在 `hr.is_ok()` 时登记配对释放。
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr.is_ok() {
                Ok(Self {
                    should_uninit: true,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(Self {
                    should_uninit: false,
                })
            } else {
                Err(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: format!("初始化线程 COM（COINIT_MULTITHREADED）失败：HRESULT={hr:?}"),
                })
            }
        }
    }

    impl Drop for ComInitGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                // SAFETY: 仅在与成功的 `CoInitializeEx` 配对释放时调用，所有 COM 接口已先于本守卫释放。
                unsafe { CoUninitialize() };
            }
        }
    }

    /// 通过 WASAPI `IMMDeviceEnumerator` -> `GetDefaultAudioEndpoint(eRender, eConsole)` ->
    /// `Activate::<IAudioEndpointVolume>` 读取当前静音状态并应用 `muted`，返回变更前的原始静音状态。
    pub(super) fn set_default_render_audio_muted(muted: bool) -> Result<bool, InfraError> {
        let _com_guard = ComInitGuard::init_mta()?;
        // 将所有 COM 对象限定在内层作用域，确保其 Release 严格早于 `_com_guard` 的 `CoUninitialize()`。
        {
            // SAFETY: COM 已在本线程就绪，`MMDeviceEnumerator` 为 Windows 标准系统 CLSID。
            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(
                    |err| InfraError::SystemControl {
                        action: "host_audio_mute",
                        reason: format!("创建 WASAPI IMMDeviceEnumerator 失败：{err}"),
                    },
                )?;
            // SAFETY: 查询默认控制台渲染（扬声器）端点。
            let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(
                |err| InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: format!(
                        "获取默认音频播放设备失败（宿主机可能未连接音频输出设备）：{err}"
                    ),
                },
            )?;
            // SAFETY: 激活默认输出设备的 `IAudioEndpointVolume` 接口。
            let volume: IAudioEndpointVolume = unsafe { device.Activate(CLSCTX_ALL, None) }
                .map_err(|err| InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: format!("激活 IAudioEndpointVolume 端点音量控制失败：{err}"),
                })?;
            // SAFETY: 读取变更前的原始物理静音态，供上层适配器记住以便断开自动还原。
            let previous = unsafe { volume.GetMute() }
                .map_err(|err| InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: format!("读取宿主机当前扬声器静音状态失败：{err}"),
                })?
                .as_bool();
            // SAFETY: 仅修改静音开关，不改动宿主机音量滑块大小。
            unsafe { volume.SetMute(muted, ptr::null()) }.map_err(|err| {
                InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: format!("设置宿主机扬声器静音（muted={muted}）失败：{err}"),
                }
            })?;
            Ok(previous)
        }
    }

    /// 将 Rust 字符串编码为以 NUL 结尾的 UTF-16 宽字符切片。
    fn to_wide_null(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }
}
