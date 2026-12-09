//! Windows OLE 虚拟文件直粘（`OleSetClipboard`）与边缘拖出（`DoDragDrop`）原生适配入口。
//!
//! 线程模型与 STA 约束（极其重要）：
//! - `place_virtual_files_on_clipboard` 与 `begin_virtual_file_drag_out` **必须**在单线程套件（STA）线程
//!   上调用（例如桌面 UI 主线程，或专用泵送 Win32 消息循环的剪贴板/拖放 STA 线程）；
//! - 严禁在 Tokio MTA 工作线程直接调用，否则 `OleInitialize` 会因线程模式冲突返回 `RPC_E_CHANGED_MODE`；
//! - `place_virtual_files_on_clipboard` 返回的 `VirtualFileClipboardSession` 为 `!Send`，调用方必须在创建它的
//!   同一 STA 线程上持有并持续泵送消息，直到虚拟文件剪贴板失效或被替换；
//! - 全链路通过 `CFSTR_FILEDESCRIPTORW` + `CFSTR_FILECONTENTS`（只读顺序 `IStream`）按需 64 KiB 拉流，
//!   **零 `%TEMP%` 落盘**；Explorer 原生进度框中的取消动作通过释放 `IStream` 自动回调 `source.cancel(file_index)`。
//!
//! @author kongweiguang

#[cfg(windows)]
mod com_box;
#[cfg(windows)]
mod ole_data_object;
#[cfg(windows)]
mod ole_stream;
mod sta_drag;

use std::{
    marker::PhantomData,
    sync::{Arc, atomic::AtomicBool},
};

#[cfg(windows)]
pub use ole_data_object::create_virtual_file_data_object;
#[cfg(windows)]
pub use ole_stream::create_virtual_file_stream;
pub use sta_drag::{
    DragOutCompleteCallback, VirtualFileDragHandle, current_os_thread_id,
    spawn_virtual_file_drag_out, spawn_virtual_file_drag_with_runner,
};

use crate::{
    error::InfraError,
    platform::virtual_file_source::{
        MAX_VIRTUAL_FILE_NAME_UTF16_UNITS, VirtualFileChunkSource, VirtualFileDescriptor,
        VirtualFileError,
    },
};

/// Unix 纪元（1970-01-01）与 Win32 `FILETIME` 纪元（1601-01-01）之间的秒差。
const WINDOWS_TO_UNIX_EPOCH_SECS: u64 = 11_644_473_600;

/// Win32 `FILETIME` 每秒对应的 100 纳秒计数单位。
const FILETIME_TICKS_PER_SEC: u64 = 10_000_000;

/// Win32 `FILEDESCRIPTORW::cFileName` 固定 UTF-16 数组长度（含末尾 NUL）。
pub const WIN32_FILE_DESCRIPTOR_NAME_LEN: usize = 260;

/// `E_ABORT`（`0x80004004`）：用户或上游主动取消虚拟文件传输。
pub const HRESULT_E_ABORT_CODE: i32 = 0x8000_4004_u32 as i32;

/// `STG_E_INVALIDFUNCTION`（`0x80030001`）：顺序流不支持的操作或非法定位请求。
pub const HRESULT_STG_E_INVALIDFUNCTION_CODE: i32 = 0x8003_0001_u32 as i32;

/// `STG_E_READFAULT`（`0x8003001E`）：远端拉流失败、超时、断链或长度校验异常。
pub const HRESULT_STG_E_READFAULT_CODE: i32 = 0x8003_001E_u32 as i32;

/// `E_INVALIDARG`（`0x80070057`）：虚拟文件参数或索引非法。
pub const HRESULT_E_INVALIDARG_CODE: i32 = 0x8007_0057_u32 as i32;

/// Windows 边缘 Drag-Out（`DoDragDrop`）的最终交互结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualFileDragOutcome {
    /// 目标窗口（如桌面或资源管理器）接受了复制投放并完成或启动了流式拷贝。
    DroppedCopy,
    /// 用户按下 ESC、点击右键或上层取消信号中止了拖拽。
    Cancelled,
    /// 用户释放鼠标时落点窗口不支持接收文件投放（`DROPEFFECT_NONE`）。
    Rejected,
}

/// 将虚拟文件名编码为 Win32 `FILEDESCRIPTORW::cFileName` 所需的 260 单位 NUL 结尾 UTF-16 缓冲区。
///
/// 约束：最多写入 `MAX_VIRTUAL_FILE_NAME_UTF16_UNITS`（259）个 UTF-16 码元，末尾恒保留 NUL 终止符。
pub fn encode_file_descriptor_utf16(name: &str) -> [u16; WIN32_FILE_DESCRIPTOR_NAME_LEN] {
    let mut buf = [0u16; WIN32_FILE_DESCRIPTOR_NAME_LEN];
    for (slot, unit) in buf
        .iter_mut()
        .take(MAX_VIRTUAL_FILE_NAME_UTF16_UNITS)
        .zip(name.encode_utf16())
    {
        *slot = unit;
    }
    buf
}

/// 将 Unix 纪元秒转换为 Win32 `FILETIME` 的 `(dwLowDateTime, dwHighDateTime)` 二元组。
pub fn unix_secs_to_win32_filetime(unix_secs: u64) -> (u32, u32) {
    let ticks = unix_secs
        .saturating_add(WINDOWS_TO_UNIX_EPOCH_SECS)
        .saturating_mul(FILETIME_TICKS_PER_SEC);
    (ticks as u32, (ticks >> 32) as u32)
}

/// 将平台无关 `VirtualFileError` 映射为 Windows COM/OLE 标准 `HRESULT` 数值码（全平台可纯逻辑测试）。
pub fn map_virtual_file_error_to_hresult_code(error: &VirtualFileError) -> i32 {
    match error {
        VirtualFileError::Cancelled { .. } => HRESULT_E_ABORT_CODE,
        VirtualFileError::UnsupportedSeek { .. } => HRESULT_STG_E_INVALIDFUNCTION_CODE,
        VirtualFileError::InvalidFileName { .. } | VirtualFileError::InvalidFileIndex { .. } => {
            HRESULT_E_INVALIDARG_CODE
        }
        VirtualFileError::TimedOut { .. }
        | VirtualFileError::Disconnected { .. }
        | VirtualFileError::RemoteIo { .. }
        | VirtualFileError::SizeOverflow { .. }
        | VirtualFileError::UnexpectedEof { .. }
        | VirtualFileError::LocalIo { .. } => HRESULT_STG_E_READFAULT_CODE,
    }
}

#[cfg(windows)]
mod win_sta {
    use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};

    use crate::error::InfraError;

    /// RAII OLE STA 线程守卫：保证当前线程已进入 COM STA 套件并在释放时严格配对 `OleUninitialize`。
    pub(super) struct OleStaGuard;

    impl OleStaGuard {
        /// 初始化当前线程的 OLE STA 环境；若当前线程已初始化为 MTA 则返回明确诊断错误。
        pub(super) fn enter() -> Result<Self, InfraError> {
            // SAFETY: 按 Win32 契约在 STA 线程上初始化 OLE，仅在成功时构造守卫并在 `Drop` 中配对反初始化。
            unsafe { OleInitialize(None) }.map_err(|err| InfraError::Clipboard {
                reason: format!(
                    "初始化 Windows OLE STA 线程失败（请在 UI 主线程或专用 STA 线程调用，避免 MTA 线程）：{err}"
                ),
            })?;
            Ok(Self)
        }
    }

    impl Drop for OleStaGuard {
        /// 与 `OleInitialize` 严格配对调用 `OleUninitialize`，递减当前线程 OLE 初始化引用计数。
        fn drop(&mut self) {
            // SAFETY: 仅在 `OleStaGuard::enter` 成功调用 `OleInitialize` 后于同一 STA 线程执行。
            unsafe {
                OleUninitialize();
            }
        }
    }
}

/// Windows 剪贴板虚拟文件投放会话句柄（`!Send`，绑定至创建它的 STA 线程）。
///
/// 生命周期语义：
/// - 只要会话存活，系统 OLE 剪贴板即保持当前 `IDataObject` 注册，允许用户在 Explorer 按 `Ctrl+V` 按需直粘；
/// - 显式调用 `clear()` 或丢弃该会话时，仅在我们的 `IDataObject` 仍为当前剪贴板所有者时安全清空，
///   不会误覆盖用户之后新复制的其他内容。
pub struct VirtualFileClipboardSession {
    #[cfg(windows)]
    data_object: windows::Win32::System::Com::IDataObject,
    #[cfg(windows)]
    cleared: bool,
    #[cfg(windows)]
    sequence_after_place: Option<u64>,
    #[cfg(windows)]
    _sta_guard: win_sta::OleStaGuard,
    _not_send: PhantomData<*const ()>,
}

impl VirtualFileClipboardSession {
    /// 返回 `OleSetClipboard` 成功后立即观测到的系统剪贴板变更序号，
    /// 供调用方传给 `SystemClipboardPort::note_external_clipboard_write` 避免轮询泵误清空防回环池。
    pub fn clipboard_sequence_after_place(&self) -> Option<u64> {
        #[cfg(windows)]
        {
            self.sequence_after_place
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    /// 判断当前虚拟文件对象是否仍为系统 OLE 剪贴板的活动所有者。
    pub fn is_current(&self) -> bool {
        #[cfg(windows)]
        {
            if self.cleared {
                return false;
            }
            // SAFETY: 在持有 `OleStaGuard` 的同一 STA 线程查询当前 OLE 剪贴板所有者。
            unsafe { windows::Win32::System::Ole::OleIsCurrentClipboard(&self.data_object) }.is_ok()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// 主动撤销当前虚拟文件剪贴板注册（若用户已复制新内容则不覆盖）。
    pub fn clear(&mut self) -> Result<(), InfraError> {
        #[cfg(windows)]
        {
            if self.cleared {
                return Ok(());
            }
            if self.is_current() {
                // SAFETY: 仅在确认当前剪贴板仍由本对象持有时置空 OLE 剪贴板。
                unsafe { windows::Win32::System::Ole::OleSetClipboard(None) }.map_err(|err| {
                    InfraError::Clipboard {
                        reason: format!("清理 Windows OLE 虚拟文件剪贴板失败：{err}"),
                    }
                })?;
            }
            self.cleared = true;
            Ok(())
        }
        #[cfg(not(windows))]
        {
            Err(InfraError::Unsupported {
                feature: "win_virtual_file_clipboard",
                reason: "仅 Windows 平台支持 OLE 虚拟文件剪贴板直粘".to_string(),
            })
        }
    }

    /// 在 Windows 平台上返回内部 `IDataObject` 引用，便于上层调试或诊断状态。
    #[cfg(windows)]
    pub fn data_object(&self) -> &windows::Win32::System::Com::IDataObject {
        &self.data_object
    }
}

impl Drop for VirtualFileClipboardSession {
    /// 会话释放前自动脱离 OLE 剪贴板（若仍为当前所有者），防止 `OleUninitialize` 后出现悬空回调。
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            let _ = self.clear();
        }
    }
}

/// 将虚拟文件清单以延迟渲染 OLE `IDataObject` 放入 Windows 系统剪贴板，供资源管理器 `Ctrl+V` 按需直粘。
///
/// 约束：
/// - 必须在 STA 线程（UI 主线程或专用 OLE STA 线程）调用；
/// - 返回的 `VirtualFileClipboardSession` 必须保留在该 STA 线程直到投放结束，期间需持续泵送 Win32 消息；
/// - 零 `%TEMP%` 落盘，仅在 Explorer 实际粘贴时按 64 KiB 拉流。
pub fn place_virtual_files_on_clipboard(
    files: Vec<VirtualFileDescriptor>,
    source: Arc<dyn VirtualFileChunkSource>,
) -> Result<VirtualFileClipboardSession, InfraError> {
    #[cfg(windows)]
    {
        let sta_guard = win_sta::OleStaGuard::enter()?;
        let data_object = create_virtual_file_data_object(files, source)?;
        // SAFETY: 当前线程已由 `sta_guard` 确认为有效 OLE STA 线程，`data_object` 为合法 COM 对象。
        unsafe { windows::Win32::System::Ole::OleSetClipboard(&data_object) }.map_err(|err| {
            InfraError::Clipboard {
                reason: format!("通过 OleSetClipboard 注册虚拟文件失败：{err}"),
            }
        })?;

        let sequence_after_place =
            crate::platform::clipboard_privacy::system_clipboard_change_sequence();
        Ok(VirtualFileClipboardSession {
            data_object,
            cleared: false,
            sequence_after_place,
            _sta_guard: sta_guard,
            _not_send: PhantomData,
        })
    }

    #[cfg(not(windows))]
    {
        let _ = (files, source);
        Err(InfraError::Unsupported {
            feature: "win_virtual_file_clipboard",
            reason: "仅 Windows 平台支持通过 OleSetClipboard 投放虚拟文件".to_string(),
        })
    }
}

/// 在当前 Windows STA 线程启动原生边缘 Drag-Out（`DoDragDrop`），支持拖拽远端虚拟文件直接落入本地桌面或资源管理器。
///
/// 约束：
/// - 必须在 STA 线程（且处于鼠标左键按下拖拽上下文）调用；`DoDragDrop` 会同步运行模态 OLE 消息循环直到松手或取消；
/// - 可通过 `cancel_flag` 从其他线程安全请求取消拖拽；拖拽取消时会自动向 `source` 补发各文件索引的 `cancel` 通知；
/// - 零 `%TEMP%` 落盘，仅当落点接收时由目标进程通过 `IStream::Read` 按需拉取。
pub fn begin_virtual_file_drag_out(
    files: Vec<VirtualFileDescriptor>,
    source: Arc<dyn VirtualFileChunkSource>,
    cancel_flag: Option<Arc<AtomicBool>>,
) -> Result<VirtualFileDragOutcome, InfraError> {
    #[cfg(windows)]
    {
        use windows::Win32::{
            Foundation::{DRAGDROP_S_CANCEL, DRAGDROP_S_DROP},
            System::Ole::{DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop},
        };

        let _sta_guard = win_sta::OleStaGuard::enter()?;
        let file_count = files.len();
        let data_object = create_virtual_file_data_object(files, Arc::clone(&source))?;
        let cancelled = cancel_flag.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let drop_source = ole_data_object::create_virtual_file_drop_source(cancelled);
        let mut final_effect = DROPEFFECT_NONE;

        // SAFETY: 当前线程已处于 OLE STA，传入有效 `IDataObject` 与 `IDropSource` 发起模态拖放循环。
        let hr = unsafe {
            DoDragDrop(
                &data_object,
                &drop_source,
                DROPEFFECT_COPY,
                &mut final_effect as *mut DROPEFFECT,
            )
        };

        if hr == DRAGDROP_S_DROP {
            if final_effect != DROPEFFECT_NONE {
                return Ok(VirtualFileDragOutcome::DroppedCopy);
            }
            return Ok(VirtualFileDragOutcome::Rejected);
        }

        if hr == DRAGDROP_S_CANCEL {
            for idx in 0..file_count {
                source.cancel(idx);
            }
            return Ok(VirtualFileDragOutcome::Cancelled);
        }

        Err(InfraError::Clipboard {
            reason: format!(
                "Windows DoDragDrop 虚拟文件拖出失败（HRESULT=0x{:08X}）",
                hr.0 as u32
            ),
        })
    }

    #[cfg(not(windows))]
    {
        let _ = (files, source, cancel_flag);
        Err(InfraError::Unsupported {
            feature: "win_virtual_file_drag_out",
            reason: "仅 Windows 平台支持 DoDragDrop 虚拟文件边缘拖出".to_string(),
        })
    }
}
