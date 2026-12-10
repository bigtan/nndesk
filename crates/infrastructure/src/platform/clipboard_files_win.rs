//! Windows `CF_HDROP` 原生剪贴板文件列表读写实现（作为 `clipboard_files` 内部平台子模块挂载）。
//!
//! @author kongweiguang

use std::{ffi::c_void, mem::size_of, path::PathBuf, ptr};

use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

use super::MAX_CLIPBOARD_FILES_COUNT;
use crate::error::InfraError;

const CF_HDROP_FORMAT: u32 = 15;
const GMEM_MOVEABLE_ZERO: u32 = 0x0002 | 0x0040;

/// Win32 `DROPFILES` 20 字节标准头部（`f_wide = 1` 表示紧随其后为 UTF-16LE 双 NUL 列表）。
#[repr(C)]
struct RawDropFilesHeader {
    p_files: u32,
    pt_x: i32,
    pt_y: i32,
    f_nc: i32,
    f_wide: i32,
}

#[link(name = "user32")]
unsafe extern "system" {
    /// 打开 Windows 系统剪贴板以读取或写入数据。
    fn OpenClipboard(hwnd_new_owner: isize) -> i32;
    /// 关闭先前由当前线程打开的系统剪贴板。
    fn CloseClipboard() -> i32;
    /// 清空系统剪贴板并使当前线程接管所有权。
    fn EmptyClipboard() -> i32;
    /// 非阻塞检测系统剪贴板是否包含指定格式的数据。
    fn IsClipboardFormatAvailable(format: u32) -> i32;
    /// 获取系统剪贴板中指定格式的数据句柄。
    fn GetClipboardData(format: u32) -> isize;
    /// 将指定格式全局内存句柄写入并移交系统剪贴板托管。
    fn SetClipboardData(format: u32, mem: isize) -> isize;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    /// 分配供剪贴板传递的可移动全局内存块。
    fn GlobalAlloc(flags: u32, bytes: usize) -> isize;
    /// 锁定全局内存块并返回可读写裸指针。
    fn GlobalLock(mem: isize) -> *mut u8;
    /// 解除全局内存块锁定。
    fn GlobalUnlock(mem: isize) -> i32;
    /// 在移交系统剪贴板失败时释放全局内存块。
    fn GlobalFree(mem: isize) -> isize;
}

struct ClipboardOpenGuard;

impl Drop for ClipboardOpenGuard {
    /// 离开作用域时确保与成功的 `OpenClipboard` 配对关闭剪贴板锁。
    fn drop(&mut self) {
        // SAFETY: 与成功的 `OpenClipboard` 配对关闭。
        let _ = unsafe { CloseClipboard() };
    }
}

/// 读取 Windows 系统剪贴板中的 `CF_HDROP` 本地文件路径列表（至多 `MAX_CLIPBOARD_FILES_COUNT` 项）。
pub(super) fn read_cf_hdrop() -> Result<Vec<PathBuf>, InfraError> {
    // SAFETY: 先非阻塞检测是否存在 `CF_HDROP` 格式，避免无谓抢占剪贴板锁。
    if unsafe { IsClipboardFormatAvailable(CF_HDROP_FORMAT) } == 0 {
        return Ok(Vec::new());
    }
    if unsafe { OpenClipboard(0) } == 0 {
        return Err(InfraError::Clipboard {
            reason: "打开 Windows 剪贴板读取 CF_HDROP 失败".to_owned(),
        });
    }
    let _guard = ClipboardOpenGuard;

    let raw_handle = unsafe { GetClipboardData(CF_HDROP_FORMAT) };
    if raw_handle == 0 {
        return Ok(Vec::new());
    }
    let hdrop = HDROP(raw_handle as *mut c_void);
    // SAFETY: `0xFFFF_FFFF` 查询 `HDROP` 中包含的文件数量。
    let count = unsafe { DragQueryFileW(hdrop, 0xFFFF_FFFF, None) } as usize;
    let capped = count.min(MAX_CLIPBOARD_FILES_COUNT);
    let mut files = Vec::with_capacity(capped);
    for idx in 0..capped {
        let char_len = unsafe { DragQueryFileW(hdrop, idx as u32, None) } as usize;
        if char_len == 0 {
            continue;
        }
        let mut buf = vec![0u16; char_len + 1];
        let copied = unsafe { DragQueryFileW(hdrop, idx as u32, Some(&mut buf)) } as usize;
        if copied > 0 {
            files.push(PathBuf::from(String::from_utf16_lossy(&buf[..copied])));
        }
    }
    Ok(files)
}

/// 将本地文件路径列表按 UTF-16LE `DROPFILES` 结构写入 Windows 系统剪贴板 `CF_HDROP`。
pub(super) fn write_cf_hdrop(paths: &[PathBuf]) -> Result<(), InfraError> {
    let mut wide_list: Vec<u16> = Vec::new();
    for p in paths {
        let s = p.to_string_lossy();
        if s.contains('\0') {
            return Err(InfraError::Clipboard {
                reason: "剪贴板文件路径不能包含内嵌 NUL 字符".to_owned(),
            });
        }
        wide_list.extend(s.encode_utf16());
        wide_list.push(0);
    }
    wide_list.push(0);

    let header_size = size_of::<RawDropFilesHeader>();
    let payload_bytes = wide_list.len() * size_of::<u16>();
    let total_bytes = header_size + payload_bytes;

    // SAFETY: 分配可移动全局内存供 `SetClipboardData` 移交系统托管。
    let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE_ZERO, total_bytes) };
    if hmem == 0 {
        return Err(InfraError::Clipboard {
            reason: "分配 CF_HDROP 全局内存失败".to_owned(),
        });
    }
    let ptr_mem = unsafe { GlobalLock(hmem) };
    if ptr_mem.is_null() {
        let _ = unsafe { GlobalFree(hmem) };
        return Err(InfraError::Clipboard {
            reason: "锁定 CF_HDROP 全局内存失败".to_owned(),
        });
    }

    // SAFETY: `total_bytes` 精确容纳 20 字节 `RawDropFilesHeader` 与双 NUL 宽字符数组。
    unsafe {
        let header = RawDropFilesHeader {
            p_files: header_size as u32,
            pt_x: 0,
            pt_y: 0,
            f_nc: 0,
            f_wide: 1,
        };
        ptr::write_unaligned(ptr_mem.cast::<RawDropFilesHeader>(), header);
        ptr::copy_nonoverlapping(
            wide_list.as_ptr().cast::<u8>(),
            ptr_mem.add(header_size),
            payload_bytes,
        );
        let _ = GlobalUnlock(hmem);
    }

    if unsafe { OpenClipboard(0) } == 0 {
        let _ = unsafe { GlobalFree(hmem) };
        return Err(InfraError::Clipboard {
            reason: "打开 Windows 剪贴板写入 CF_HDROP 失败".to_owned(),
        });
    }
    let _guard = ClipboardOpenGuard;
    let _ = unsafe { EmptyClipboard() };
    // SAFETY: `SetClipboardData` 成功后 `hmem` 所有权归 Windows 剪贴板，失败时由本函数 `GlobalFree`。
    if unsafe { SetClipboardData(CF_HDROP_FORMAT, hmem) } == 0 {
        let _ = unsafe { GlobalFree(hmem) };
        return Err(InfraError::Clipboard {
            reason: "SetClipboardData(CF_HDROP) 写入失败".to_owned(),
        });
    }
    Ok(())
}
