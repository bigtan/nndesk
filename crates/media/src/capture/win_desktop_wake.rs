//! Windows 息屏主动唤醒、活动输入桌面线程附着与 DXGI 采集可恢复错误判定模块。
//!
//! 设计原因与约束：
//! - **线程局部桌面跟随**：Win32 `SetThreadDesktop` 严格作用于当前调用线程，且要求线程未创建窗口或钩子；
//!   因此必须由专用采集 OS 线程（`nndesk-host-vram` / `nndesk-host-media`）亲自在初始化与重建时调用
//!   `sync_current_thread_to_input_desktop()`，彻底替代在随机 Tokio 线程池中无效切桌面的做法；
//! - **主动唤醒不干扰用户**：息屏状态下先通过 `SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)`
//!   通知电源管理器，再向当前输入桌面注入零位移相对鼠标脉冲 `SendInput(MOUSEEVENTF_MOVE, 0, 0)` 点亮 DPMS / Modern Standby
//!   显示器与 DWM 合成器，既不移动光标也不触发按键；
//! - **零 `Cargo.lock` 漂移**：沿用 `win_sendinput.rs` 同款轻量 `extern "system"` 声明，不额外新增 crate 依赖。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

/// Win32 `E_ACCESSDENIED` (`0x80070005`)：常见于锁屏安全桌面、UAC 或显示器刚熄屏 DWM 暂停合成。
pub const HRESULT_E_ACCESSDENIED: i32 = 0x8007_0005_u32 as i32;
/// Win32 `DXGI_ERROR_ACCESS_LOST` (`0x887A0026`)：桌面切换、模式变化或锁屏/解锁导致的复制句柄失效。
pub const HRESULT_DXGI_ERROR_ACCESS_LOST: i32 = 0x887A_0026_u32 as i32;
/// Win32 `DXGI_ERROR_INVALID_CALL` (`0x887A0001`)：切屏或桌面切换瞬间的短暂句柄状态错位。
pub const HRESULT_DXGI_ERROR_INVALID_CALL: i32 = 0x887A_0001_u32 as i32;
/// Win32 `DXGI_ERROR_NOT_CURRENTLY_AVAILABLE` (`0x887A0022`)：输出处于低功耗或复制会话暂不可用。
pub const HRESULT_DXGI_ERROR_NOT_CURRENTLY_AVAILABLE: i32 = 0x887A_0022_u32 as i32;
/// Win32 `DXGI_ERROR_UNSUPPORTED` (`0x887A0004`)：显示器刚唤醒或过渡桌面（如全屏切换/息屏恢复）瞬时不支持复制。
pub const HRESULT_DXGI_ERROR_UNSUPPORTED: i32 = 0x887A_0004_u32 as i32;
/// Win32 `DXGI_ERROR_SESSION_DISCONNECTED` (`0x887A0028`)：控制台会话短暂重连或快速用户切换过渡态。
pub const HRESULT_DXGI_ERROR_SESSION_DISCONNECTED: i32 = 0x887A_0028_u32 as i32;

/// DXGI 启动期唤醒与重试预算（按当前进程是否具备 `SYSTEM` 特权分档，兼顾系统服务唤醒耐心与普通用户锁屏快速报错）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureRetryBudget {
    /// 启动阶段最大尝试次数（含首次尝试）。
    pub max_attempts: u32,
    /// 两次重试之间的固定退避间隔。
    pub retry_interval: Duration,
    /// 连续重试期间触发显示器唤醒脉冲的最小冷却间隔，避免高频重复注入。
    pub wake_cooldown: Duration,
}

/// 纯函数：判断给定 Win32 `HRESULT` 是否属于可通过「唤醒显示器 + 切输入桌面 + 重建复制」自愈的瞬态或桌面切换错误。
pub const fn is_recoverable_dxgi_capture_hresult(hresult: i32) -> bool {
    matches!(
        hresult,
        HRESULT_E_ACCESSDENIED
            | HRESULT_DXGI_ERROR_ACCESS_LOST
            | HRESULT_DXGI_ERROR_INVALID_CALL
            | HRESULT_DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
            | HRESULT_DXGI_ERROR_UNSUPPORTED
            | HRESULT_DXGI_ERROR_SESSION_DISCONNECTED
    )
}

/// 纯函数：按当前进程权限级别计算 DXGI 启动唤醒重试预算。
///
/// 设计取舍：
/// - `SYSTEM` 服务模式拥有 `Winlogon` 访问权，遇熄屏唤醒或 DP 热插拔恢复给予约 2.4 秒（20 × 120ms）宽容窗口；
/// - 普通用户模式给予约 600ms（6 × 100ms）覆盖“仅息屏未锁屏”的点亮耗时，若确实处于锁屏安全桌面则快速暴露清晰引导而非长时间卡死。
pub const fn startup_capture_retry_budget(is_system_privilege: bool) -> CaptureRetryBudget {
    if is_system_privilege {
        CaptureRetryBudget {
            max_attempts: 20,
            retry_interval: Duration::from_millis(120),
            wake_cooldown: Duration::from_millis(800),
        }
    } else {
        CaptureRetryBudget {
            max_attempts: 6,
            retry_interval: Duration::from_millis(100),
            wake_cooldown: Duration::from_millis(500),
        }
    }
}

/// 纯函数：判定在冷却窗口约束下是否应当发起新一轮显示器唤醒脉冲。
pub fn should_trigger_wake_pulse(
    last_wake: Option<Instant>,
    now: Instant,
    cooldown: Duration,
) -> bool {
    match last_wake {
        None => true,
        Some(prev) => now.saturating_duration_since(prev) >= cooldown,
    }
}

/// 尝试将当前 OS 线程附着至活动输入桌面（`OpenInputDesktop` + `SetThreadDesktop`），返回桌面名（仅用于诊断日志）。
#[cfg(windows)]
pub fn sync_current_thread_to_input_desktop() -> Option<String> {
    const GENERIC_ALL_ACCESS: u32 = 0x1000_0000;
    const UOI_NAME: i32 = 2;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> isize;
        fn SetThreadDesktop(h_desktop: isize) -> i32;
        fn GetUserObjectInformationW(
            h_obj: isize,
            n_index: i32,
            pv_info: *mut core::ffi::c_void,
            n_length: u32,
            lpn_length_needed: *mut u32,
        ) -> i32;
        fn CloseDesktop(h_desktop: isize) -> i32;
    }

    // SAFETY: 打开当前活动输入桌面，附着至调用线程后立即配对关闭句柄，绝不泄漏内核对象。
    unsafe {
        let hdesk = OpenInputDesktop(0, 0, GENERIC_ALL_ACCESS);
        if hdesk == 0 {
            return None;
        }
        let mut name_buf = [0u16; 128];
        let mut needed = 0u32;
        let got_name = GetUserObjectInformationW(
            hdesk,
            UOI_NAME,
            name_buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&name_buf) as u32,
            &mut needed,
        );
        let attached = SetThreadDesktop(hdesk) != 0;
        let _ = CloseDesktop(hdesk);

        if !attached {
            tracing::debug!("当前线程 SetThreadDesktop 未切换（可能已附着目标桌面或存在窗口句柄）");
        }
        if got_name == 0 {
            return None;
        }
        let end = name_buf
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(name_buf.len());
        let name = String::from_utf16_lossy(&name_buf[..end]);
        (!name.trim().is_empty()).then_some(name)
    }
}

/// 非 Windows 平台无需 Win32 线程桌面切换。
#[cfg(not(windows))]
pub fn sync_current_thread_to_input_desktop() -> Option<String> {
    None
}

/// 主动唤醒处于熄屏/低功耗态的 Windows 显示器与 DWM 合成器：
/// 1. 触发 `SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)` 瞬态电源唤醒请求；
/// 2. 尝试将当前线程附着至活动输入桌面（含 `LocalSystem` 下的 `Winlogon` 锁屏桌面）；
/// 3. 注入一笔零位移相对鼠标脉冲 `SendInput(MOUSEEVENTF_MOVE, dx=0, dy=0)` 点亮物理屏而不移动光标。
#[cfg(windows)]
pub fn wake_windows_display() -> bool {
    use std::mem::size_of;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
    };

    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(es_flags: u32) -> u32;
    }

    // SAFETY: 瞬态唤醒脉冲（未带 `ES_CONTINUOUS`），不会长期锁死调用线程的电源状态。
    let power_ok =
        unsafe { SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED) } != 0;
    let _ = sync_current_thread_to_input_desktop();

    let pulse = [INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }];
    // SAFETY: 单元素连续栈切片，`cbSize` 严格匹配 `size_of::<INPUT>()`。
    let input_ok = unsafe { SendInput(&pulse, size_of::<INPUT>() as i32) } > 0;
    power_ok || input_ok
}

/// 非 Windows 平台空实现。
#[cfg(not(windows))]
pub fn wake_windows_display() -> bool {
    false
}

/// 判断当前进程是否运行于 `LocalSystem` 或以上完整性级别（用于决定启动期重试宽容预算）。
#[cfg(windows)]
pub(crate) fn is_current_process_system_privilege() -> bool {
    crate::input::win_sendinput::current_process_privilege().is_some_and(|(_, priv_info)| {
        priv_info.integrity_rid >= crate::input::win_sendinput::SECURITY_MANDATORY_SYSTEM_RID
    })
}
