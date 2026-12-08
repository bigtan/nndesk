//! Win32 线程输入桌面零泄漏 RAII 附着守卫，供专用 `SendInput` 线程与 DXGI 抓屏线程共享。
//!
//! 根因治本说明：
//! - Microsoft Win32 `CloseDesktop` 明确规定：若调用进程内任意线程仍附着于该桌面句柄，
//!   `CloseDesktop` 必返回 `FALSE`（`ERROR_BUSY / 170`），导致每 200ms 泄漏 1 个内核 `HDESK` 句柄；
//! - 本守卫通过 `GetUserObjectInformationW(UOI_NAME)` 比对当前线程桌面与活动输入桌面名：
//!   同桌面时直接 `CloseDesktop(new_desk)` 跳过多余 `SetThreadDesktop`；
//!   仅在真正切桌面（如 `Default` ↔ `Winlogon`）时执行 `SetThreadDesktop(new_desk)` 并释放上一任不再使用的句柄；
//!   线程退出析构时先切回 `original_desktop` 再释放 `owned_desktop`，实现严格零句柄泄漏。
//!
//! @author kongweiguang

use std::{cell::RefCell, mem::size_of_val};

/// Win32 `DF_ALLOWOTHERACCOUNTHOOK`（`0x0001`），对齐 Sunshine `syncThreadDesktop` 打开输入桌面标志。
pub const DF_ALLOWOTHERACCOUNTHOOK_FLAG: u32 = 0x0001;
/// Win32 `GENERIC_ALL`（`0x1000_0000`）桌面访问掩码。
pub const GENERIC_ALL_DESKTOP_ACCESS: u32 = 0x1000_0000;

/// Win32 线程输入桌面 RAII 附着守卫。
pub(crate) struct ThreadDesktopAttachment {
    /// 线程初始桌面句柄（来自 `GetThreadDesktop(GetCurrentThreadId())`，由系统托管，绝不可调用 `CloseDesktop`）。
    original_desktop: isize,
    /// 当前线程由本守卫通过 `OpenInputDesktop` 打开并经 `SetThreadDesktop` 持有的桌面句柄。
    owned_desktop: Option<isize>,
}

impl ThreadDesktopAttachment {
    /// 捕获当前 OS 线程初始桌面句柄，建立零泄漏基线。
    pub(crate) fn capture_current() -> Self {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn GetThreadDesktop(dw_thread_id: u32) -> isize;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThreadId() -> u32;
        }
        // SAFETY: 只读查询当前线程关联桌面句柄，不转移所有权。
        let original_desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
        Self {
            original_desktop,
            owned_desktop: None,
        }
    }

    /// 将当前线程同步至活动输入桌面并返回 `(attached_ok, desktop_name)`。
    pub(crate) fn sync_with_flags(&mut self, open_flags: u32) -> (bool, Option<String>) {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> isize;
            fn SetThreadDesktop(h_desktop: isize) -> i32;
            fn CloseDesktop(h_desktop: isize) -> i32;
            fn GetThreadDesktop(dw_thread_id: u32) -> isize;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThreadId() -> u32;
        }

        // SAFETY: 仅对未附着或已被新桌面取代的 `OpenInputDesktop` 句柄调用 `CloseDesktop`，杜绝 `ERROR_BUSY (170)` 泄漏。
        unsafe {
            let current_desktop = GetThreadDesktop(GetCurrentThreadId());
            let current_name = query_desktop_name(current_desktop);
            let new_desk = OpenInputDesktop(open_flags, 0, GENERIC_ALL_DESKTOP_ACCESS);
            if new_desk == 0 {
                return (false, current_name);
            }
            let new_name = query_desktop_name(new_desk);
            if current_desktop != 0 && new_name.is_some() && new_name == current_name {
                let _ = CloseDesktop(new_desk);
                return (true, new_name);
            }
            let attached = SetThreadDesktop(new_desk) != 0;
            if attached {
                if let Some(old_desk) = self.owned_desktop.replace(new_desk) {
                    let _ = CloseDesktop(old_desk);
                }
                (true, new_name)
            } else {
                let _ = CloseDesktop(new_desk);
                (false, new_name)
            }
        }
    }
}

impl Drop for ThreadDesktopAttachment {
    /// 线程退出前先恢复初始桌面再释放持有的 `OpenInputDesktop` 句柄，保证 `CloseDesktop` 永不因占用失败。
    fn drop(&mut self) {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn SetThreadDesktop(h_desktop: isize) -> i32;
            fn CloseDesktop(h_desktop: isize) -> i32;
        }
        if let Some(old_desk) = self.owned_desktop.take() {
            // SAFETY: 先切回初始系统桌面句柄以解除对 `old_desk` 的线程绑定，再配对关闭 `old_desk`。
            unsafe {
                if self.original_desktop != 0 {
                    let _ = SetThreadDesktop(self.original_desktop);
                }
                let _ = CloseDesktop(old_desk);
            }
        }
    }
}

/// 读取给定 Win32 桌面句柄的 `UOI_NAME` 名称（如 `"Default"` / `"Winlogon"`）。
unsafe fn query_desktop_name(hdesk: isize) -> Option<String> {
    const UOI_NAME: i32 = 2;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetUserObjectInformationW(
            h_obj: isize,
            n_index: i32,
            pv_info: *mut core::ffi::c_void,
            n_length: u32,
            lpn_length_needed: *mut u32,
        ) -> i32;
    }

    if hdesk == 0 {
        return None;
    }
    let mut name_buf = [0u16; 128];
    let mut needed = 0u32;
    let ok = unsafe {
        GetUserObjectInformationW(
            hdesk,
            UOI_NAME,
            name_buf.as_mut_ptr().cast(),
            size_of_val(&name_buf) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    let end = name_buf
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(name_buf.len());
    let name = String::from_utf16_lossy(&name_buf[..end]);
    (!name.trim().is_empty()).then_some(name)
}

thread_local! {
    static THREAD_DESKTOP_ATTACHMENT: RefCell<ThreadDesktopAttachment> =
        RefCell::new(ThreadDesktopAttachment::capture_current());
}

/// 将当前纯净零窗口 OS 线程安全附着至活动输入桌面并返回 `(attached_ok, desktop_name)`。
pub(crate) fn sync_current_thread_to_input_desktop_with_name(
    open_flags: u32,
) -> (bool, Option<String>) {
    THREAD_DESKTOP_ATTACHMENT.with(|cell| cell.borrow_mut().sync_with_flags(open_flags))
}

/// 将当前纯净零窗口 OS 线程安全附着至活动输入桌面（`DF_ALLOWOTHERACCOUNTHOOK` + `GENERIC_ALL`，零 `HDESK` 句柄泄漏）。
pub fn sync_current_thread_to_input_desktop() -> bool {
    sync_current_thread_to_input_desktop_with_name(DF_ALLOWOTHERACCOUNTHOOK_FLAG).0
}
