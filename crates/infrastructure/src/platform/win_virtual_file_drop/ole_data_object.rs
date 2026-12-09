//! Windows OLE `IDataObject`、`IEnumFORMATETC` 与 `IDropSource` 实现：
//! 通过 `CFSTR_FILEDESCRIPTORW` + `CFSTR_FILECONTENTS`（`TYMED_ISTREAM`）向 Windows Explorer
//! 提供按需流式虚拟文件，兼顾 Ctrl+V 剪贴板直粘与窗口边缘 Drag-Out。
//!
//! 设计约束：
//! - `FILEDESCRIPTORW` 与 `FILEGROUPDESCRIPTORW` 在 Win32 ABI 中为 `packed(1)`，写入 `HGLOBAL`
//!   一律使用 `ptr::write_unaligned` 避免未对齐引用 UB；
//! - `STGMEDIUM` 的 `HGLOBAL` 与 `IStream` 所有权严格移交给 COM 调用方，由其通过 `ReleaseStgMedium` 释放；
//! - 每次请求 `CFSTR_FILECONTENTS`（按 `lindex` 索引）均创建独立只读顺序 `IStream`，零 `%TEMP%` 落盘。
//!
//! @author kongweiguang

use std::{
    mem::{ManuallyDrop, size_of},
    ptr,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use windows::{
    Win32::{
        Foundation::{
            DATA_S_SAMEFORMATETC, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS,
            DV_E_DVASPECT, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED, E_INVALIDARG, E_NOTIMPL,
            E_OUTOFMEMORY, FILETIME, GlobalFree, OLE_E_ADVISENOTSUPPORTED, S_FALSE, S_OK,
        },
        Storage::FileSystem::FILE_ATTRIBUTE_NORMAL,
        System::{
            Com::{
                DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject,
                IDataObject_Impl, IDataObject_Vtbl, IEnumFORMATETC, IEnumFORMATETC_Impl,
                IEnumFORMATETC_Vtbl, IEnumSTATDATA, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
                TYMED_ISTREAM,
            },
            DataExchange::RegisterClipboardFormatW,
            Memory::{GHND, GlobalAlloc, GlobalLock, GlobalUnlock},
            Ole::{DROPEFFECT, IDropSource, IDropSource_Impl, IDropSource_Vtbl},
            SystemServices::{MK_LBUTTON, MK_RBUTTON, MODIFIERKEYS_FLAGS},
        },
        UI::Shell::{
            CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, FD_ATTRIBUTES, FD_FILESIZE, FD_PROGRESSUI,
            FD_UNICODE, FD_WRITESTIME, FILEDESCRIPTORW,
        },
    },
    core::{BOOL, GUID, HRESULT, Interface, Ref, Result as WinResult},
};

use super::{
    com_box::{ComBox, ComSupportedIids},
    encode_file_descriptor_utf16,
    ole_stream::create_virtual_file_stream,
    unix_secs_to_win32_filetime,
};
use crate::{
    error::InfraError,
    platform::virtual_file_source::{
        VirtualFileChunkSource, VirtualFileDescriptor, validate_virtual_file_descriptors,
    },
};

/// 缓存注册后的 `CFSTR_FILEDESCRIPTORW` 剪贴板格式 ID。
static CF_FILE_DESCRIPTOR_W: OnceLock<u16> = OnceLock::new();

/// 缓存注册后的 `CFSTR_FILECONTENTS` 剪贴板格式 ID。
static CF_FILE_CONTENTS: OnceLock<u16> = OnceLock::new();

/// 注册并获取 `CFSTR_FILEDESCRIPTORW` 的 Win32 剪贴板格式编号。
pub(crate) fn clipboard_format_file_descriptor_w() -> Result<u16, InfraError> {
    if let Some(&cached) = CF_FILE_DESCRIPTOR_W.get() {
        return Ok(cached);
    }
    // SAFETY: `CFSTR_FILEDESCRIPTORW` 为静态 NUL 结尾 UTF-16 常量字符串指针。
    let id = unsafe { RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) };
    if id == 0 || id > u32::from(u16::MAX) {
        return Err(InfraError::Clipboard {
            reason: format!("注册 CFSTR_FILEDESCRIPTORW 剪贴板格式失败（返回 {id}）"),
        });
    }
    let format = id as u16;
    let _ = CF_FILE_DESCRIPTOR_W.set(format);
    Ok(format)
}

/// 注册并获取 `CFSTR_FILECONTENTS` 的 Win32 剪贴板格式编号。
pub(crate) fn clipboard_format_file_contents() -> Result<u16, InfraError> {
    if let Some(&cached) = CF_FILE_CONTENTS.get() {
        return Ok(cached);
    }
    // SAFETY: `CFSTR_FILECONTENTS` 为静态 NUL 结尾 UTF-16 常量字符串指针。
    let id = unsafe { RegisterClipboardFormatW(CFSTR_FILECONTENTS) };
    if id == 0 || id > u32::from(u16::MAX) {
        return Err(InfraError::Clipboard {
            reason: format!("注册 CFSTR_FILECONTENTS 剪贴板格式失败（返回 {id}）"),
        });
    }
    let format = id as u16;
    let _ = CF_FILE_CONTENTS.set(format);
    Ok(format)
}

/// 实现 Windows OLE `IDataObject` 的虚拟文件数据源，向 Explorer 暴露描述符列表与按需拉流 `IStream`。
pub(crate) struct VirtualFileDataObject {
    files: Arc<[VirtualFileDescriptor]>,
    source: Arc<dyn VirtualFileChunkSource>,
    cf_descriptor: u16,
    cf_contents: u16,
}

impl ComSupportedIids for VirtualFileDataObject {
    /// 声明支持 `IDataObject` 接口查询。
    fn matches_iid(iid: &GUID) -> bool {
        *iid == IDataObject::IID
    }
}

/// 绑定至 `IDataObject` 虚表的 COM 堆对象别名。
type VirtualFileDataObjectBox = ComBox<VirtualFileDataObject, IDataObject>;

/// `VirtualFileDataObjectBox` 对应的静态 `IDataObject_Vtbl`。
static VIRTUAL_FILE_DATA_OBJECT_VTABLE: IDataObject_Vtbl =
    IDataObject_Vtbl::new::<VirtualFileDataObjectBox, 0>();

impl VirtualFileDataObject {
    /// 校验文件列表并构造 `VirtualFileDataObject` 实例。
    pub(crate) fn try_new(
        files: Vec<VirtualFileDescriptor>,
        source: Arc<dyn VirtualFileChunkSource>,
    ) -> Result<Self, InfraError> {
        let validated = validate_virtual_file_descriptors(&files)?;
        if validated.len() > i32::MAX as usize {
            return Err(InfraError::invalid_input(
                "files",
                "虚拟文件数量超出 Win32 lindex 上限",
            ));
        }
        let cf_descriptor = clipboard_format_file_descriptor_w()?;
        let cf_contents = clipboard_format_file_contents()?;
        Ok(Self {
            files: Arc::from(validated),
            source,
            cf_descriptor,
            cf_contents,
        })
    }

    /// 构造标准 `FORMATETC` 描述列表供 `IEnumFORMATETC` 枚举。
    fn supported_formats(&self) -> Vec<FORMATETC> {
        vec![
            FORMATETC {
                cfFormat: self.cf_descriptor,
                ptd: ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            },
            FORMATETC {
                cfFormat: self.cf_contents,
                ptd: ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_ISTREAM.0 as u32,
            },
        ]
    }

    /// 将当前批次虚拟文件序列化为紧凑 `FILEGROUPDESCRIPTORW`（`cItems + N * FILEDESCRIPTORW`）`HGLOBAL`。
    fn build_file_group_descriptor_medium(&self) -> WinResult<STGMEDIUM> {
        let header_size = size_of::<u32>();
        let item_size = size_of::<FILEDESCRIPTORW>();
        let total_bytes = self
            .files
            .len()
            .checked_mul(item_size)
            .and_then(|bytes| bytes.checked_add(header_size))
            .ok_or_else(|| windows::core::Error::from(E_OUTOFMEMORY))?;

        // SAFETY: `GHND` 分配零初始化可移动全局内存块；后续如锁定失败立即配对 `GlobalFree`。
        let hglobal = unsafe { GlobalAlloc(GHND, total_bytes) }
            .map_err(|_| windows::core::Error::from(E_OUTOFMEMORY))?;

        // SAFETY: `hglobal` 刚刚由 `GlobalAlloc` 成功分配，锁定获取连续可写字节指针。
        let locked = unsafe { GlobalLock(hglobal) }.cast::<u8>();
        if locked.is_null() {
            // SAFETY: 锁定失败时释放刚分配的 `HGLOBAL`，避免句柄泄漏。
            let _ = unsafe { GlobalFree(Some(hglobal)) };
            return Err(E_OUTOFMEMORY.into());
        }

        // SAFETY: `locked` 至少包含 `header_size + files.len() * item_size` 字节，按 packed(1) 布局非对齐写入。
        unsafe {
            ptr::write_unaligned(locked.cast::<u32>(), self.files.len() as u32);
            let mut cursor = locked.add(header_size);
            for desc in self.files.iter() {
                let entry = build_win32_file_descriptor(desc);
                ptr::write_unaligned(cursor.cast::<FILEDESCRIPTORW>(), entry);
                cursor = cursor.add(item_size);
            }
            let _ = GlobalUnlock(hglobal);
        }

        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: hglobal },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }
}

/// 构造单条 Win32 `FILEDESCRIPTORW`（启用 `FD_PROGRESSUI`、`FD_FILESIZE`、`FD_ATTRIBUTES` 与 `FD_UNICODE`）。
fn build_win32_file_descriptor(desc: &VirtualFileDescriptor) -> FILEDESCRIPTORW {
    let mut flags = (FD_FILESIZE.0 | FD_PROGRESSUI.0 | FD_ATTRIBUTES.0 | FD_UNICODE.0) as u32;
    let mut write_time = FILETIME::default();
    if let Some(secs) = desc.modified_unix_secs {
        let (low, high) = unix_secs_to_win32_filetime(secs);
        write_time = FILETIME {
            dwLowDateTime: low,
            dwHighDateTime: high,
        };
        flags |= FD_WRITESTIME.0 as u32;
    }

    FILEDESCRIPTORW {
        dwFlags: flags,
        dwFileAttributes: FILE_ATTRIBUTE_NORMAL.0,
        ftLastWriteTime: write_time,
        nFileSizeHigh: (desc.size >> 32) as u32,
        nFileSizeLow: desc.size as u32,
        cFileName: encode_file_descriptor_utf16(&desc.name),
        ..FILEDESCRIPTORW::default()
    }
}

impl IDataObject_Impl for VirtualFileDataObjectBox {
    /// 响应 Explorer 对 `CFSTR_FILEDESCRIPTORW` 与 `CFSTR_FILECONTENTS(lindex)` 的按需取数请求。
    fn GetData(&self, pformatetcin: *const FORMATETC) -> WinResult<STGMEDIUM> {
        if pformatetcin.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: 已验证 `pformatetcin` 非空，按只读方式拷贝 `FORMATETC` 值。
        let fmt = unsafe { ptr::read(pformatetcin) };
        if fmt.dwAspect != DVASPECT_CONTENT.0 {
            return Err(DV_E_DVASPECT.into());
        }

        if fmt.cfFormat == self.cf_descriptor {
            if fmt.lindex != -1 {
                return Err(DV_E_LINDEX.into());
            }
            if (fmt.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
                return Err(DV_E_TYMED.into());
            }
            return self.build_file_group_descriptor_medium();
        }

        if fmt.cfFormat == self.cf_contents {
            if (fmt.tymed & (TYMED_ISTREAM.0 as u32)) == 0 {
                return Err(DV_E_TYMED.into());
            }
            if fmt.lindex < 0 || (fmt.lindex as usize) >= self.files.len() {
                return Err(DV_E_LINDEX.into());
            }
            let file_index = fmt.lindex as usize;
            let stream = create_virtual_file_stream(
                file_index,
                self.files[file_index].clone(),
                Arc::clone(&self.source),
            );
            return Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream)),
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }

        Err(DV_E_FORMATETC.into())
    }

    /// 虚拟文件数据对象仅支持由 `GetData` 分配媒介，不支持调用方预分配目标缓冲的 `GetDataHere`。
    fn GetDataHere(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *mut STGMEDIUM,
    ) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    /// 告知 Explorer 当前对象是否支持指定剪贴板格式、`lindex` 与媒介类型（`TYMED_HGLOBAL` / `TYMED_ISTREAM`）。
    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        if pformatetc.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: 已验证 `pformatetc` 非空，按只读方式拷贝 `FORMATETC` 值。
        let fmt = unsafe { ptr::read(pformatetc) };
        if fmt.dwAspect != DVASPECT_CONTENT.0 {
            return DV_E_DVASPECT;
        }

        if fmt.cfFormat == self.cf_descriptor {
            if fmt.lindex != -1 {
                return DV_E_LINDEX;
            }
            if (fmt.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
                return DV_E_TYMED;
            }
            return S_OK;
        }

        if fmt.cfFormat == self.cf_contents {
            if (fmt.tymed & (TYMED_ISTREAM.0 as u32)) == 0 {
                return DV_E_TYMED;
            }
            let valid_index =
                fmt.lindex == -1 || (fmt.lindex >= 0 && (fmt.lindex as usize) < self.files.len());
            if !valid_index {
                return DV_E_LINDEX;
            }
            return S_OK;
        }

        DV_E_FORMATETC
    }

    /// 报告所有格式与目标设备无关，按 COM 契约返回 `DATA_S_SAMEFORMATETC`。
    fn GetCanonicalFormatEtc(
        &self,
        pformatectin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        if pformatetcout.is_null() {
            return E_INVALIDARG;
        }
        if !pformatectin.is_null() {
            // SAFETY: 已检查输入与输出指针均非空，复制并置空设备无关指针 `ptd`。
            unsafe {
                let mut canonical = ptr::read(pformatectin);
                canonical.ptd = ptr::null_mut();
                ptr::write(pformatetcout, canonical);
            }
        }
        DATA_S_SAMEFORMATETC
    }

    /// 虚拟文件投放源为只读数据源，不接纳外部写入任意格式。
    fn SetData(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *const STGMEDIUM,
        _frelease: BOOL,
    ) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    /// 枚举 `DATADIR_GET` 支持的 `CFSTR_FILEDESCRIPTORW` 与 `CFSTR_FILECONTENTS` 格式。
    fn EnumFormatEtc(&self, dwdirection: u32) -> WinResult<IEnumFORMATETC> {
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        Ok(ComBox::into_interface(
            VirtualFileFormatEnumerator::new(self.supported_formats()),
            &VIRTUAL_FILE_ENUM_FORMAT_VTABLE,
        ))
    }

    /// 不支持 OLE 变更订阅（Advise），按规范返回 `OLE_E_ADVISENOTSUPPORTED`。
    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Ref<'_, IAdviseSink>,
    ) -> WinResult<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    /// 不支持取消 Advise 连接。
    fn DUnadvise(&self, _dwconnection: u32) -> WinResult<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    /// 不支持枚举 Advise 连接。
    fn EnumDAdvise(&self) -> WinResult<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

/// 面向 `VirtualFileDataObject` 的轻量 `IEnumFORMATETC` 枚举器实现。
struct VirtualFileFormatEnumerator {
    formats: Vec<FORMATETC>,
    cursor: AtomicUsize,
}

impl ComSupportedIids for VirtualFileFormatEnumerator {
    /// 声明支持 `IEnumFORMATETC` 接口查询。
    fn matches_iid(iid: &GUID) -> bool {
        *iid == IEnumFORMATETC::IID
    }
}

/// 绑定至 `IEnumFORMATETC` 虚表的 COM 堆对象别名。
type VirtualFileFormatEnumeratorBox = ComBox<VirtualFileFormatEnumerator, IEnumFORMATETC>;

/// `VirtualFileFormatEnumeratorBox` 对应的静态 `IEnumFORMATETC_Vtbl`。
static VIRTUAL_FILE_ENUM_FORMAT_VTABLE: IEnumFORMATETC_Vtbl =
    IEnumFORMATETC_Vtbl::new::<VirtualFileFormatEnumeratorBox, 0>();

impl VirtualFileFormatEnumerator {
    /// 构造从索引 0 开始的格式枚举器。
    fn new(formats: Vec<FORMATETC>) -> Self {
        Self {
            formats,
            cursor: AtomicUsize::new(0),
        }
    }
}

impl IEnumFORMATETC_Impl for VirtualFileFormatEnumeratorBox {
    /// 按 COM 枚举器契约依次写出至多 `celt` 条 `FORMATETC` 记录。
    fn Next(&self, celt: u32, rgelt: *mut FORMATETC, pceltfetched: *mut u32) -> HRESULT {
        if celt > 0 && rgelt.is_null() {
            return E_INVALIDARG;
        }
        if celt > 1 && pceltfetched.is_null() {
            return E_INVALIDARG;
        }

        let start = self.cursor.load(Ordering::Acquire);
        let available = self.formats.len().saturating_sub(start);
        let to_copy = available.min(celt as usize);

        for idx in 0..to_copy {
            // SAFETY: COM 调用方为 `rgelt` 提供至少 `celt` 个连续 `FORMATETC` 槽位。
            unsafe {
                ptr::write(rgelt.add(idx), self.formats[start + idx]);
            }
        }
        self.cursor.store(start + to_copy, Ordering::Release);

        if !pceltfetched.is_null() {
            // SAFETY: 已检查 `pceltfetched` 非空。
            unsafe {
                ptr::write(pceltfetched, to_copy as u32);
            }
        }

        if to_copy == celt as usize {
            S_OK
        } else {
            S_FALSE
        }
    }

    /// 跳过指定数量的格式条目；若超出剩余数量返回 `S_FALSE`。
    fn Skip(&self, celt: u32) -> WinResult<()> {
        let start = self.cursor.load(Ordering::Acquire);
        let target = start.saturating_add(celt as usize);
        if target > self.formats.len() {
            self.cursor.store(self.formats.len(), Ordering::Release);
            return Err(S_FALSE.into());
        }
        self.cursor.store(target, Ordering::Release);
        Ok(())
    }

    /// 重置枚举游标至第一条格式。
    fn Reset(&self) -> WinResult<()> {
        self.cursor.store(0, Ordering::Release);
        Ok(())
    }

    /// 克隆一份保持当前游标位置的新枚举器实例。
    fn Clone(&self) -> WinResult<IEnumFORMATETC> {
        let cloned = VirtualFileFormatEnumerator {
            formats: self.formats.clone(),
            cursor: AtomicUsize::new(self.cursor.load(Ordering::Acquire)),
        };
        Ok(ComBox::into_interface(
            cloned,
            &VIRTUAL_FILE_ENUM_FORMAT_VTABLE,
        ))
    }
}

/// 面向 `DoDragDrop` 的 `IDropSource` 实现：响应 ESC / 右键 / 外部取消信号与左键释放落点。
pub(crate) struct VirtualFileDropSource {
    cancelled: Arc<AtomicBool>,
}

impl ComSupportedIids for VirtualFileDropSource {
    /// 声明支持 `IDropSource` 接口查询。
    fn matches_iid(iid: &GUID) -> bool {
        *iid == IDropSource::IID
    }
}

/// 绑定至 `IDropSource` 虚表的 COM 堆对象别名。
type VirtualFileDropSourceBox = ComBox<VirtualFileDropSource, IDropSource>;

/// `VirtualFileDropSourceBox` 对应的静态 `IDropSource_Vtbl`。
static VIRTUAL_FILE_DROP_SOURCE_VTABLE: IDropSource_Vtbl =
    IDropSource_Vtbl::new::<VirtualFileDropSourceBox, 0>();

impl VirtualFileDropSource {
    /// 构造带可选外部取消标记的拖放源对象。
    pub(crate) fn new(cancelled: Arc<AtomicBool>) -> Self {
        Self { cancelled }
    }
}

impl IDropSource_Impl for VirtualFileDropSourceBox {
    /// 决定拖拽继续、取消还是在当前目标释放：ESC、右键或外部取消信号立即中止拖拽；左键松开触发 Drop。
    fn QueryContinueDrag(&self, fescapepressed: BOOL, grfkeystate: MODIFIERKEYS_FLAGS) -> HRESULT {
        if fescapepressed.as_bool()
            || (grfkeystate.0 & MK_RBUTTON.0) != 0
            || self.cancelled.load(Ordering::Acquire)
        {
            self.cancelled.store(true, Ordering::Release);
            return DRAGDROP_S_CANCEL;
        }
        if (grfkeystate.0 & MK_LBUTTON.0) == 0 {
            return DRAGDROP_S_DROP;
        }
        S_OK
    }

    /// 交由 Windows Shell 使用系统默认拖拽复制光标反馈。
    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// 直接构造包含指定虚拟文件清单与按需拉流源的 Windows OLE `IDataObject`。
///
/// 适用场景：供 `place_virtual_files_on_clipboard`、`begin_virtual_file_drag_out` 以及外置测试直接调用
/// `QueryGetData` / `EnumFormatEtc` / `GetData` 验证协议交互，不触碰真实系统剪贴板或桌面拖放。
pub fn create_virtual_file_data_object(
    files: Vec<VirtualFileDescriptor>,
    source: Arc<dyn VirtualFileChunkSource>,
) -> Result<IDataObject, InfraError> {
    let data_object = VirtualFileDataObject::try_new(files, source)?;
    Ok(ComBox::into_interface(
        data_object,
        &VIRTUAL_FILE_DATA_OBJECT_VTABLE,
    ))
}

/// 构造 `DoDragDrop` 所需的 `IDropSource` 实例。
pub(crate) fn create_virtual_file_drop_source(cancelled: Arc<AtomicBool>) -> IDropSource {
    ComBox::into_interface(
        VirtualFileDropSource::new(cancelled),
        &VIRTUAL_FILE_DROP_SOURCE_VTABLE,
    )
}
