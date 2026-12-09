//! Windows OLE 自定义只读顺序 `IStream` 实现：供 `CFSTR_FILECONTENTS` 按需拉流，
//! 零 `%TEMP%` 落盘，并与 `SequentialVirtualFileStream` 状态机一一对应。
//!
//! 设计约束：
//! - 仅实现顺序只读语义；`Read` 每次向上游最多拉取 64 KiB，`Stat` 准确报告声明大小供 Explorer 绘制进度条；
//! - `Seek` 仅允许查询当前位置（`STREAM_SEEK_CUR + 0` 或无位移 `STREAM_SEEK_SET`），其余定位返回 `STG_E_INVALIDFUNCTION`；
//! - 当 Explorer 用户在原生复制对话框点击“取消”释放 `IStream` 时，底层 `SequentialVirtualFileStream::drop`
//!   会自动向数据源补发 `cancel(file_index)`。
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    ptr,
    sync::{Arc, Mutex},
};

use windows::{
    Win32::{
        Foundation::{
            E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, FILETIME, S_FALSE, S_OK, STG_E_ACCESSDENIED,
            STG_E_INVALIDFUNCTION, STG_E_INVALIDPOINTER, STG_E_READFAULT,
        },
        System::Com::{
            CoTaskMemAlloc, ISequentialStream, ISequentialStream_Impl, IStream, IStream_Impl,
            IStream_Vtbl, LOCKTYPE, STATFLAG, STATFLAG_NONAME, STATSTG, STGC, STGM_READ,
            STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET,
        },
    },
    core::{GUID, HRESULT, Interface, PWSTR, Ref, Result as WinResult},
};

use super::{
    com_box::{ComBox, ComSupportedIids},
    map_virtual_file_error_to_hresult_code, unix_secs_to_win32_filetime,
};
use crate::platform::virtual_file_source::{
    DEFAULT_VIRTUAL_FILE_CHUNK_BYTES, SequentialVirtualFileStream, VirtualFileChunkSource,
    VirtualFileDescriptor, VirtualSeekOrigin,
};

/// 基于 `SequentialVirtualFileStream` 的 COM 只读顺序 `IStream` 适配器。
pub(crate) struct VirtualFileComStream {
    inner: Mutex<SequentialVirtualFileStream>,
}

impl ComSupportedIids for VirtualFileComStream {
    /// 声明支持 `IStream` 与其父接口 `ISequentialStream` 的 `QueryInterface` 查询。
    fn matches_iid(iid: &GUID) -> bool {
        *iid == IStream::IID || *iid == ISequentialStream::IID
    }
}

/// 绑定至 `IStream` 静态虚表的 COM 堆对象别名。
type VirtualFileComStreamBox = ComBox<VirtualFileComStream, IStream>;

/// `VirtualFileComStreamBox` 对应的静态 `IStream_Vtbl`。
static VIRTUAL_FILE_STREAM_VTABLE: IStream_Vtbl = IStream_Vtbl::new::<VirtualFileComStreamBox, 0>();

impl VirtualFileComStream {
    /// 以指定文件索引、元数据和数据源构造新的只读顺序 COM `IStream` 实现。
    pub(crate) fn new(
        file_index: usize,
        descriptor: VirtualFileDescriptor,
        source: Arc<dyn VirtualFileChunkSource>,
    ) -> Self {
        Self {
            inner: Mutex::new(SequentialVirtualFileStream::new(
                file_index, descriptor, source,
            )),
        }
    }
}

/// 直接构造绑定至自定义 `VirtualFileChunkSource` 的 Windows COM `IStream` 对象。
///
/// 主要用途：供 `VirtualFileDataObject` 响应 `CFSTR_FILECONTENTS`，以及供外置集成测试在不触碰
/// 真实系统剪贴板/拖放的前提下直接调用 `IStream::Read`、`IStream::Stat` 与 `IStream::Seek`。
pub fn create_virtual_file_stream(
    file_index: usize,
    descriptor: VirtualFileDescriptor,
    source: Arc<dyn VirtualFileChunkSource>,
) -> IStream {
    ComBox::into_interface(
        VirtualFileComStream::new(file_index, descriptor, source),
        &VIRTUAL_FILE_STREAM_VTABLE,
    )
}

impl ISequentialStream_Impl for VirtualFileComStreamBox {
    /// 响应 COM `ISequentialStream::Read`：按 64 KiB 分块经数据源拉流填充调用方缓冲区。
    ///
    /// 返回约定：读满 `cb` 字节返回 `S_OK`；因到达 EOF 读出不足 `cb` 字节返回 `S_FALSE`；
    /// 取消映射为 `E_ABORT`，远端或通道故障映射为 `STG_E_READFAULT`。
    fn Read(&self, pv: *mut c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        if cb > 0 && pv.is_null() {
            if !pcbread.is_null() {
                // SAFETY: 已检查 `pcbread` 非空且由 COM 调用方提供可写输出槽位。
                unsafe {
                    ptr::write(pcbread, 0);
                }
            }
            return STG_E_INVALIDPOINTER;
        }

        let mut guard = match self.inner.lock() {
            Ok(guard) => guard,
            Err(_) => {
                if !pcbread.is_null() {
                    // SAFETY: 已检查 `pcbread` 非空。
                    unsafe {
                        ptr::write(pcbread, 0);
                    }
                }
                return STG_E_READFAULT;
            }
        };

        let result = if cb == 0 {
            guard.read_into(&mut [])
        } else {
            // SAFETY: COM 契约保证调用方在 `cb > 0` 时提供至少 `cb` 字节连续可写内存 `pv`。
            let dst = unsafe { std::slice::from_raw_parts_mut(pv.cast::<u8>(), cb as usize) };
            guard.read_into(dst)
        };

        match result {
            Ok(read_len) => {
                if !pcbread.is_null() {
                    // SAFETY: 已检查 `pcbread` 非空，写入本次实际读取字节数。
                    unsafe {
                        ptr::write(pcbread, read_len as u32);
                    }
                }
                if read_len < cb as usize {
                    S_FALSE
                } else {
                    S_OK
                }
            }
            Err(err) => {
                if !pcbread.is_null() {
                    // SAFETY: 已检查 `pcbread` 非空，出错时按 COM 约定归零已读计数。
                    unsafe {
                        ptr::write(pcbread, 0);
                    }
                }
                HRESULT(map_virtual_file_error_to_hresult_code(&err))
            }
        }
    }

    /// 虚拟文件流严格只读，拒绝所有写入调用。
    fn Write(&self, _pv: *const c_void, _cb: u32, pcbwritten: *mut u32) -> HRESULT {
        if !pcbwritten.is_null() {
            // SAFETY: 已检查 `pcbwritten` 非空。
            unsafe {
                ptr::write(pcbwritten, 0);
            }
        }
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for VirtualFileComStreamBox {
    /// 仅支持查询当前读取偏移（如 `Seek(0, STREAM_SEEK_CUR)`），拒绝任意随机跳转。
    fn Seek(
        &self,
        dlibmove: i64,
        dworigin: STREAM_SEEK,
        plibnewposition: *mut u64,
    ) -> WinResult<()> {
        let origin = if dworigin == STREAM_SEEK_SET {
            VirtualSeekOrigin::Start
        } else if dworigin == STREAM_SEEK_CUR {
            VirtualSeekOrigin::Current
        } else if dworigin == STREAM_SEEK_END {
            VirtualSeekOrigin::End
        } else {
            return Err(STG_E_INVALIDFUNCTION.into());
        };

        let guard = self
            .inner
            .lock()
            .map_err(|_| windows::core::Error::from(STG_E_READFAULT))?;
        let current = guard
            .seek_query(origin, dlibmove)
            .map_err(|_| windows::core::Error::from(STG_E_INVALIDFUNCTION))?;

        if !plibnewposition.is_null() {
            // SAFETY: 已检查 `plibnewposition` 非空，写入当前逻辑偏移位置。
            unsafe {
                ptr::write(plibnewposition, current);
            }
        }
        Ok(())
    }

    /// 只读顺序流不支持变更大小。
    fn SetSize(&self, _libnewsize: u64) -> WinResult<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    /// 支持 Shell 辅助路径通过 `IStream::CopyTo` 以 64 KiB 分块流式拷贝至目标 `IStream`。
    fn CopyTo(
        &self,
        pstm: Ref<'_, IStream>,
        cb: u64,
        pcbread: *mut u64,
        pcbwritten: *mut u64,
    ) -> WinResult<()> {
        let target = pstm
            .as_ref()
            .ok_or_else(|| windows::core::Error::from(E_POINTER))?;

        let mut total_read = 0u64;
        let mut total_written = 0u64;
        let mut remaining = cb;
        let mut buffer = vec![0u8; DEFAULT_VIRTUAL_FILE_CHUNK_BYTES];

        while remaining > 0 {
            let want = remaining.min(buffer.len() as u64) as usize;
            let read_len = {
                let mut guard = self
                    .inner
                    .lock()
                    .map_err(|_| windows::core::Error::from(STG_E_READFAULT))?;
                guard.read_into(&mut buffer[..want]).map_err(|err| {
                    windows::core::Error::from(HRESULT(map_virtual_file_error_to_hresult_code(
                        &err,
                    )))
                })?
            };

            if read_len == 0 {
                break;
            }
            total_read = total_read.saturating_add(read_len as u64);
            remaining = remaining.saturating_sub(read_len as u64);

            let mut written_chunk = 0u32;
            // SAFETY: `buffer[..read_len]` 为有效只读切片，传入目标 COM `IStream::Write` 写入。
            let write_hr = unsafe {
                target.Write(
                    buffer.as_ptr().cast::<c_void>(),
                    read_len as u32,
                    Some(&mut written_chunk),
                )
            };
            total_written = total_written.saturating_add(u64::from(written_chunk));
            if write_hr.is_err() {
                write_u64_out(pcbread, total_read);
                write_u64_out(pcbwritten, total_written);
                return Err(write_hr.into());
            }
        }

        write_u64_out(pcbread, total_read);
        write_u64_out(pcbwritten, total_written);
        Ok(())
    }

    /// 只读流不支持事务提交。
    fn Commit(&self, _grfcommitflags: &STGC) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    /// 只读流不支持事务回滚。
    fn Revert(&self) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    /// 只读顺序流不支持区域锁。
    fn LockRegion(&self, _liboffset: u64, _cb: u64, _dwlocktype: &LOCKTYPE) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    /// 只读顺序流不支持区域解锁。
    fn UnlockRegion(&self, _liboffset: u64, _cb: u64, _dwlocktype: u32) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    /// 向资源管理器报告 `cbSize`、只读属性、修改时间与可选文件名（按 `STATFLAG_NONAME` 控制分配）。
    fn Stat(&self, pstatstg: *mut STATSTG, grfstatflag: &STATFLAG) -> WinResult<()> {
        if pstatstg.is_null() {
            return Err(E_POINTER.into());
        }

        let (name, declared_size, modified_unix_secs) = {
            let guard = self
                .inner
                .lock()
                .map_err(|_| windows::core::Error::from(STG_E_READFAULT))?;
            (
                guard.descriptor().name.clone(),
                guard.declared_size(),
                guard.descriptor().modified_unix_secs,
            )
        };

        let mut stat = STATSTG {
            r#type: STGTY_STREAM.0 as u32,
            cbSize: declared_size,
            grfMode: STGM_READ,
            ..STATSTG::default()
        };

        if let Some(secs) = modified_unix_secs {
            let (low, high) = unix_secs_to_win32_filetime(secs);
            stat.mtime = FILETIME {
                dwLowDateTime: low,
                dwHighDateTime: high,
            };
        }

        if *grfstatflag != STATFLAG_NONAME {
            let utf16: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let byte_len = utf16.len().saturating_mul(std::mem::size_of::<u16>());
            // SAFETY: 按 COM `IStream::Stat` 契约使用 `CoTaskMemAlloc` 分配 UTF-16 名称，
            // 后续由 COM 调用方负责通过 `CoTaskMemFree` 释放。
            let raw_mem = unsafe { CoTaskMemAlloc(byte_len) }.cast::<u16>();
            if raw_mem.is_null() {
                return Err(E_OUTOFMEMORY.into());
            }
            // SAFETY: `raw_mem` 已按 `utf16.len() * 2` 字节成功分配且不与 `utf16` 重叠。
            unsafe {
                ptr::copy_nonoverlapping(utf16.as_ptr(), raw_mem, utf16.len());
            }
            stat.pwcsName = PWSTR(raw_mem);
        }

        // SAFETY: 已验证 `pstatstg` 非空，写入完整初始化的 `STATSTG`。
        unsafe {
            ptr::write(pstatstg, stat);
        }
        Ok(())
    }

    /// 顺序拉流不支持无状态复制游标，避免多游标并发乱序读取同一远端通道。
    fn Clone(&self) -> WinResult<IStream> {
        Err(E_NOTIMPL.into())
    }
}

/// 在输出指针非空时写入 `u64` 计数，供 `IStream::CopyTo` 统一回填统计。
fn write_u64_out(slot: *mut u64, value: u64) {
    if !slot.is_null() {
        // SAFETY: 已验证调用方提供的输出指针非空。
        unsafe {
            ptr::write(slot, value);
        }
    }
}
