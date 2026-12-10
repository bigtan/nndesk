//! Windows 系统内置 `d3dcompiler_47.dll` 统一安全加载与 HLSL → DXBC 编译工具模块。
//!
//! 设计原因与安全取舍：
//! - 统一收口 `capture/win_dxgi_hdr.rs`、`codec/win_d3d11_shader.rs` 与 `codec/win_d3d11_ayuv_shader.rs`
//!   三处重复的 `D3DCompile` 动态加载逻辑，消除三份平行 FFI 声明与维护漂移；
//! - 强制使用 `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` 仅从系统目录加载内置 DLL，
//!   根治旧版 `LoadLibraryW` 受当前工作目录劫持的风险；
//! - 统一以 `D3DCOMPILE_OPTIMIZATION_LEVEL3` 编译并将输出 `ID3DBlob` 立即交由 RAII 句柄接管释放，
//!   同时进程级 `OnceLock` 缓存符号入口实现零重复加载开销。
//!
//! @author kongweiguang

use std::{
    ffi::{CStr, c_char, c_void},
    ptr,
    sync::OnceLock,
};

use windows::{
    Win32::Graphics::Direct3D::ID3DBlob,
    core::{HRESULT, Interface},
};

/// 仅从 System32 搜索加载系统内置 DLL，防止工作目录劫持。
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

/// Win32 `D3DCOMPILE_OPTIMIZATION_LEVEL3`：对全屏像素着色器启用最高级指令优化。
const D3DCOMPILE_OPTIMIZATION_LEVEL3: u32 = 1 << 15;

/// 编译完成的（顶点着色器, 像素着色器）DXBC 字节码缓存对。
pub(crate) type CompiledShaderPair = (Vec<u8>, Vec<u8>);

type FnD3DCompile = unsafe extern "system" fn(
    p_src_data: *const c_void,
    src_data_size: usize,
    p_source_name: *const c_char,
    p_defines: *const c_void,
    p_include: *const c_void,
    p_entrypoint: *const c_char,
    p_target: *const c_char,
    flags1: u32,
    flags2: u32,
    pp_code: *mut *mut c_void,
    pp_error_msgs: *mut *mut c_void,
) -> HRESULT;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryExW(
        lp_lib_file_name: *const u16,
        h_file: *mut c_void,
        dw_flags: u32,
    ) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *const c_void;
}

/// 进程级缓存 `d3dcompiler_47.dll` 的 `D3DCompile` 函数入口。
static D3D_COMPILE_FN: OnceLock<Result<FnD3DCompile, String>> = OnceLock::new();

/// 从 System32 动态加载并进程级缓存 `d3dcompiler_47.dll` 导出的 `D3DCompile` 符号。
fn load_d3d_compile() -> Result<FnD3DCompile, String> {
    let cached = D3D_COMPILE_FN.get_or_init(|| {
        let dll_name: Vec<u16> = "d3dcompiler_47.dll\0".encode_utf16().collect();
        // SAFETY: 仅从 System32 搜索加载系统内置 `d3dcompiler_47.dll`，常驻进程无需卸载。
        let module = unsafe {
            LoadLibraryExW(
                dll_name.as_ptr(),
                ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err("无法从 System32 加载 d3dcompiler_47.dll".to_owned());
        }
        // SAFETY: 查询标准导出函数 `D3DCompile`。
        let sym = unsafe { GetProcAddress(module, c"D3DCompile".as_ptr()) };
        if sym.is_null() {
            return Err("d3dcompiler_47.dll 未导出 D3DCompile".to_owned());
        }
        // SAFETY: 函数签名严格匹配 Win32 `D3DCompile`。
        Ok(unsafe { std::mem::transmute::<*const c_void, FnD3DCompile>(sym) })
    });
    cached.clone()
}

/// 调用 `D3DCompile` 将单段内联 HLSL 源码编译为 DXBC 字节码并立即释放底层 `ID3DBlob`。
pub(crate) fn compile_hlsl(source: &str, entry: &CStr, target: &CStr) -> Result<Vec<u8>, String> {
    let compile = load_d3d_compile()?;
    let mut code_raw: *mut c_void = ptr::null_mut();
    let mut err_raw: *mut c_void = ptr::null_mut();
    // SAFETY: 传入有效源码切片与 NUL 结尾入口/目标串，返回 COM 指针立即移交 RAII `ID3DBlob`。
    let hr = unsafe {
        compile(
            source.as_ptr().cast(),
            source.len(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            entry.as_ptr(),
            target.as_ptr(),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code_raw,
            &mut err_raw,
        )
    };
    // SAFETY: `D3DCompile` 输出的非空指针均为有效 `ID3DBlob` COM 对象。
    let err_blob = (!err_raw.is_null()).then(|| unsafe { ID3DBlob::from_raw(err_raw) });
    // SAFETY: `D3DCompile` 输出的非空指针均为有效 `ID3DBlob` COM 对象。
    let code_blob = (!code_raw.is_null()).then(|| unsafe { ID3DBlob::from_raw(code_raw) });

    if hr.is_err() {
        let diag = err_blob
            .as_ref()
            .map(|blob| {
                // SAFETY: 读取 `ID3DBlob` 诊断缓冲区内容。
                unsafe {
                    let ptr = blob.GetBufferPointer().cast::<u8>();
                    let len = blob.GetBufferSize();
                    if ptr.is_null() || len == 0 {
                        String::new()
                    } else {
                        String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len)).into_owned()
                    }
                }
            })
            .unwrap_or_default();
        return Err(format!(
            "HLSL({entry:?}/{target:?}) 编译失败：{hr:?} {diag}"
        ));
    }

    let blob = code_blob.ok_or_else(|| "D3DCompile 成功但未返回字节码 Blob".to_owned())?;
    // SAFETY: 读取编译成功的 DXBC 字节切片并拷贝为自有 `Vec<u8>`。
    unsafe {
        let ptr = blob.GetBufferPointer().cast::<u8>();
        let len = blob.GetBufferSize();
        if ptr.is_null() || len == 0 {
            return Err("D3DCompile 返回空字节码缓冲区".to_owned());
        }
        Ok(std::slice::from_raw_parts(ptr, len).to_vec())
    }
}
