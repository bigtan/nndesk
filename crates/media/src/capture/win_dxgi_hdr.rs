//! Windows DXGI HDR / WCG（`R16G16B16A16_FLOAT` scRGB）→ SDR（`B8G8R8A8_UNORM` sRGB）GPU 归一化转换器。
//!
//! 移植自上游 RustDesk PR `#16033`（*Hdr tonemap*），并深度适配 NNDesk 的 `windows` crate、
//! `DxgiScreenCapturer` 统一抓帧管线（同时覆盖 CPU staging 读回与同/跨 LUID VRAM 硬编路径）及优雅降级纪律：
//! 1. 开启 Windows HDR 时，DWM 以线性 scRGB（`R16G16B16A16_FLOAT`）合成桌面，SDR 白点位于用户设置的
//!    “SDR 内容亮度”（`DISPLAYCONFIG_SDR_WHITE_LEVEL`，如 200 nits = scRGB 2.5）而非 `1.0`；
//!    旧版仅请求 BGRA8 的 `DuplicateOutput` / `DuplicateOutput1` 会被 DXGI 直接裁切 >1.0 的高亮像素，
//!    导致画面泛白、过曝、发灰。
//! 2. 本模块使用系统内置 `d3dcompiler_47.dll` 编译轻量级全屏三角形 `vs_4_0` / `ps_4_0` 着色器，
//!    按当前输出的 `DISPLAYCONFIG_SDR_WHITE_LEVEL` 归一化、钳位至 `[0, 1]` 并执行精确 sRGB 传递函数；
//!    对 Win11 22H2+ 高级色彩 SDR（WCG，同样输出 FP16 但 1.0 即为参考白点）通过 `IDXGIOutput6::GetDesc1()`
//!    精确区分，仅执行 scRGB → sRGB 传递而不额外缩放白点。
//! 3. 每秒周期性检查 `IDXGIFactory1::IsCurrent()` 与 `DISPLAYCONFIG_SDR_WHITE_LEVEL`，动态跟踪用户拖动
//!    Windows HDR 亮度滑块或切换 HDR 开关。
//!
//! @author kongweiguang

use std::{
    ffi::{CStr, c_char, c_void},
    mem::{size_of, size_of_val},
    ptr,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use nndesk_application::AppError;
use tracing::{info, warn};
use windows::{
    Win32::{
        Devices::Display::{
            DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
            DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
            DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
            GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
        },
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS},
        Graphics::{
            Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob},
            Direct3D11::{
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
                D3D11_BUFFER_DESC, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, ID3D11Buffer, ID3D11Device,
                ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11Resource,
                ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
            },
            Dxgi::{
                Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1, IDXGIFactory1,
                IDXGIOutput, IDXGIOutput6,
            },
        },
    },
    core::{HRESULT, Interface},
};

use crate::capture::hdr_policy::{
    HDR_OUTPUT_STATE_REFRESH_INTERVAL, HdrOutputState, HdrTonemapFailureKind,
    evaluate_hdr_output_state_transition, hdr_tonemap_cbuffer_params, is_hdr10_dxgi_color_space,
};

/// 进程级不可用标记：一旦确认本机缺少 `d3dcompiler_47.dll` 或 HLSL 编译失败，
/// 后续 DXGI 采集器直接跳过 FP16 请求，退回标准 BGRA8 路径，避免反复重建抖动。
static HDR_TONEMAP_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

/// 仅从 System32 搜索加载系统内置 DLL，防止工作目录劫持。
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

/// 全屏大三角形顶点着色器（`vs_4_0` 兼容 FL 10_0+，零顶点缓冲）。
const HLSL_HDR_FULLSCREEN_VS: &str = r#"
float4 main(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}
"#;

/// 线性 scRGB（FP16）→ sRGB（BGRA8）像素归一化着色器（`ps_4_0`）：
/// 1:1 `Load` 采样避免双线性模糊，按 `inv_sdr_white` 归一化并钳位后执行 IEC 61966-2-1 sRGB OETF。
const HLSL_HDR_TO_SDR_PS: &str = r#"
Texture2D<float4> src : register(t0);
cbuffer Params : register(b0) { float inv_sdr_white; float3 pad; };
float4 main(float4 pos : SV_Position) : SV_Target {
    float3 lin = saturate(src.Load(int3(pos.xy, 0)).rgb * inv_sdr_white);
    float3 lo = lin * 12.92;
    float3 hi = 1.055 * pow(lin, 1.0 / 2.4) - 0.055;
    return float4(lerp(hi, lo, step(lin, 0.0031308)), 1.0);
}
"#;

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

/// 编译完成的（顶点着色器, 像素着色器）DXBC 字节码缓存对。
type CompiledShaderPair = (Vec<u8>, Vec<u8>);

/// 进程级缓存编译好的（VS, PS）DXBC 字节码，重建采集器时零重复编译开销。
static COMPILED_HDR_SHADERS: OnceLock<Result<CompiledShaderPair, String>> = OnceLock::new();

/// 查询进程级 HDR 归一化永久不可用标记。
pub(crate) fn is_hdr_tonemap_unavailable() -> bool {
    HDR_TONEMAP_UNAVAILABLE.load(Ordering::Relaxed)
}

/// 置位进程级 HDR 归一化永久不可用标记（仅在 `Permanent` 故障时调用）。
pub(crate) fn mark_hdr_tonemap_unavailable() {
    HDR_TONEMAP_UNAVAILABLE.store(true, Ordering::Relaxed);
}

/// HDR 归一化管线错误：携带故障范围分类以决定是否永久停用 FP16 采集。
pub(crate) struct HdrTonemapError {
    pub(crate) kind: HdrTonemapFailureKind,
    pub(crate) error: AppError,
}

impl HdrTonemapError {
    /// 构造进程级永久不可恢复错误（如缺少 `d3dcompiler_47.dll` 或 HLSL 编译失败）。
    fn permanent(msg: impl Into<String>) -> Self {
        Self {
            kind: HdrTonemapFailureKind::Permanent,
            error: AppError::Media(msg.into()),
        }
    }

    /// 构造设备级可回退错误（如 D3D11 纹理/视图/常量缓冲创建失败）。
    fn device_scoped(msg: impl Into<String>) -> Self {
        Self {
            kind: HdrTonemapFailureKind::DeviceScoped,
            error: AppError::Media(msg.into()),
        }
    }
}

/// 缓存的上一次输入 FP16 SRV（同时强持有源纹理，杜绝 COM 地址复用引发的 ABA 视图错绑）。
struct CachedSourceSrv {
    source_raw: usize,
    _source_texture: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
}

/// 已分配的输出 BGRA8 渲染目标纹理及对应 RTV。
struct OutputTarget {
    texture: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    width: u32,
    height: u32,
}

/// Windows DXGI scRGB FP16 → sRGB BGRA8 GPU 归一化转换器。
pub(crate) struct DxgiHdrToSdrConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    params_buffer: ID3D11Buffer,
    target: Option<OutputTarget>,
    cached_srv: Option<CachedSourceSrv>,
    device_name: [u16; 32],
    factory: Option<IDXGIFactory1>,
    output6: Option<IDXGIOutput6>,
    state: HdrOutputState,
    queried_at: Instant,
}

impl DxgiHdrToSdrConverter {
    /// 在指定 `ID3D11Device` 与目标输出上初始化 scRGB → sRGB 着色器管线与初始 SDR 白电平状态。
    pub(crate) fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        output: &IDXGIOutput,
        device_name: [u16; 32],
    ) -> Result<Self, HdrTonemapError> {
        let (vs_bytes, ps_bytes) = compiled_hdr_shader_bytecode()?;

        let mut vertex_shader = None;
        let mut pixel_shader = None;
        // SAFETY: `vs_bytes` 与 `ps_bytes` 均为 `D3DCompile` 产出的有效 DXBC 字节码。
        unsafe {
            device
                .CreateVertexShader(vs_bytes, None, Some(&mut vertex_shader))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!("CreateVertexShader(HDR) 失败：{err}"))
                })?;
            device
                .CreatePixelShader(ps_bytes, None, Some(&mut pixel_shader))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!("CreatePixelShader(HDR) 失败：{err}"))
                })?;
        }
        let vertex_shader = vertex_shader
            .ok_or_else(|| HdrTonemapError::device_scoped("CreateVertexShader(HDR) 返回空句柄"))?;
        let pixel_shader = pixel_shader
            .ok_or_else(|| HdrTonemapError::device_scoped("CreatePixelShader(HDR) 返回空句柄"))?;

        // 优先通过新工厂按 GDI 设备名枚举最新 `IDXGIOutput6`；未命中时退回采集器已有输出（factory 置 None 以便下次刷新重扫）。
        let (factory, output6) = match enumerate_output6(&device_name) {
            Some((f, o6)) => (Some(f), Some(o6)),
            None => (None, output.cast::<IDXGIOutput6>().ok()),
        };

        // 仅在系统具备 `IDXGIOutput6` 时才会请求 FP16，因此若描述暂不可读，保守按 HDR 路径初始化。
        let is_hdr = output6.as_ref().and_then(output_is_hdr).unwrap_or(true);
        let sdr_white_level = if is_hdr {
            query_sdr_white_level(&device_name)
        } else {
            None
        };
        if is_hdr && sdr_white_level.is_none() {
            warn!(
                "检测到 HDR 输出但暂无法读取 DISPLAYCONFIG_SDR_WHITE_LEVEL（需 Windows 10 1709+），暂按 80 nits (1.0) 处理"
            );
        }

        let init_params = hdr_tonemap_cbuffer_params(sdr_white_level);
        let buf_desc = D3D11_BUFFER_DESC {
            ByteWidth: size_of_val(&init_params) as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let init_data = D3D11_SUBRESOURCE_DATA {
            pSysMem: init_params.as_ptr().cast(),
            SysMemPitch: 0,
            SysMemSlicePitch: 0,
        };
        let mut params_buffer = None;
        // SAFETY: `init_params` 为 16 字节对齐数组且生命周期覆盖 `CreateBuffer` 调用。
        unsafe {
            device
                .CreateBuffer(&buf_desc, Some(&init_data), Some(&mut params_buffer))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!("CreateBuffer(HDR Params) 失败：{err}"))
                })?;
        }
        let params_buffer = params_buffer
            .ok_or_else(|| HdrTonemapError::device_scoped("CreateBuffer(HDR Params) 返回空句柄"))?;

        info!(
            is_hdr,
            sdr_white_level = ?sdr_white_level,
            "DXGI scRGB HDR/WCG → sRGB 归一化着色器已就绪"
        );

        Ok(Self {
            device,
            context,
            vertex_shader,
            pixel_shader,
            params_buffer,
            target: None,
            cached_srv: None,
            device_name,
            factory,
            output6,
            state: HdrOutputState {
                is_hdr,
                sdr_white_level,
            },
            queried_at: Instant::now(),
        })
    }

    /// 将输入的 `R16G16B16A16_FLOAT` 桌面纹理归一化渲染至内部持有的 `B8G8R8A8_UNORM` 纹理，
    /// 并返回该输出纹理句柄及其最新 `D3D11_TEXTURE2D_DESC`（在下次 `convert` 调用前保持有效）。
    pub(crate) fn convert(
        &mut self,
        source: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC), HdrTonemapError> {
        self.refresh_output_state();
        self.ensure_target(desc.Width, desc.Height)?;
        let srv = self.ensure_source_srv(source)?;
        let (target_tex, target_rtv, width, height) = match &self.target {
            Some(t) => (t.texture.clone(), t.rtv.clone(), t.width, t.height),
            None => {
                return Err(HdrTonemapError::device_scoped("HDR 归一化输出目标纹理缺失"));
            }
        };

        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width as f32,
            Height: height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        // SAFETY: 绑定全屏三角形归一化着色器并绘制 3 顶点，随后立即解绑 SRV/RTV，
        // 确保后续 `CopyResource` / 硬件编码器绝不看到仍处于绑定状态的渲染目标或桌面纹理。
        unsafe {
            let rtvs = [Some(target_rtv)];
            let srvs = [Some(srv)];
            let cbs = [Some(self.params_buffer.clone())];
            let null_rtvs: [Option<ID3D11RenderTargetView>; 1] = [None];
            let null_srvs: [Option<ID3D11ShaderResourceView>; 1] = [None];

            self.context.OMSetRenderTargets(Some(&rtvs), None);
            self.context.OMSetBlendState(None, None, 0xFFFF_FFFF);
            self.context.OMSetDepthStencilState(None, 0);
            self.context.RSSetState(None);
            self.context.RSSetViewports(Some(&[viewport]));
            self.context.IASetInputLayout(None);
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.VSSetShader(&self.vertex_shader, None);
            self.context.PSSetShader(&self.pixel_shader, None);
            self.context.PSSetConstantBuffers(0, Some(&cbs));
            self.context.PSSetShaderResources(0, Some(&srvs));
            self.context.Draw(3, 0);
            self.context.PSSetShaderResources(0, Some(&null_srvs));
            self.context.OMSetRenderTargets(Some(&null_rtvs), None);
        }

        let mut out_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `target_tex` 为本方法刚刚渲染完成的有效 `B8G8R8A8_UNORM` 纹理。
        unsafe { target_tex.GetDesc(&mut out_desc) };
        Ok((target_tex, out_desc))
    }

    /// 确保内部 `B8G8R8A8_UNORM` 渲染目标纹理及 RTV 与源帧分辨率严格一致。
    fn ensure_target(&mut self, width: u32, height: u32) -> Result<(), HdrTonemapError> {
        if let Some(existing) = &self.target
            && existing.width == width
            && existing.height == height
        {
            return Ok(());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        let mut rtv = None;
        // SAFETY: `self.device` 有效，创建标准同设备 BGRA8 渲染目标与 RTV。
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!(
                        "CreateTexture2D(HDR BGRA8 Target) 失败：{err}"
                    ))
                })?;
            let tex = texture.ok_or_else(|| {
                HdrTonemapError::device_scoped("CreateTexture2D(HDR BGRA8 Target) 返回空句柄")
            })?;
            let res: ID3D11Resource = tex.cast().map_err(|err| {
                HdrTonemapError::device_scoped(format!("HDR 目标纹理转 Resource 失败：{err}"))
            })?;
            self.device
                .CreateRenderTargetView(&res, None, Some(&mut rtv))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!(
                        "CreateRenderTargetView(HDR Target) 失败：{err}"
                    ))
                })?;
            let rtv = rtv.ok_or_else(|| {
                HdrTonemapError::device_scoped("CreateRenderTargetView(HDR Target) 返回空句柄")
            })?;
            self.target = Some(OutputTarget {
                texture: tex,
                rtv,
                width,
                height,
            });
        }
        Ok(())
    }

    /// 为输入 `R16G16B16A16_FLOAT` 纹理获取或缓存 `ID3D11ShaderResourceView`。
    fn ensure_source_srv(
        &mut self,
        source: &ID3D11Texture2D,
    ) -> Result<ID3D11ShaderResourceView, HdrTonemapError> {
        let source_raw = source.as_raw() as usize;
        if let Some(cached) = &self.cached_srv
            && cached.source_raw == source_raw
        {
            return Ok(cached.srv.clone());
        }
        let mut srv = None;
        // SAFETY: `source` 为有效 DXGI 桌面纹理，默认描述继承其 `R16G16B16A16_FLOAT` 格式。
        unsafe {
            let res: ID3D11Resource = source.cast().map_err(|err| {
                HdrTonemapError::device_scoped(format!("HDR 源纹理转 Resource 失败：{err}"))
            })?;
            self.device
                .CreateShaderResourceView(&res, None, Some(&mut srv))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!(
                        "CreateShaderResourceView(HDR Source) 失败：{err}"
                    ))
                })?;
        }
        let srv = srv.ok_or_else(|| {
            HdrTonemapError::device_scoped("CreateShaderResourceView(HDR Source) 返回空句柄")
        })?;
        self.cached_srv = Some(CachedSourceSrv {
            source_raw,
            _source_texture: source.clone(),
            srv: srv.clone(),
        });
        Ok(srv)
    }

    /// 每秒刷新一次显示输出的高级色彩状态与 `DISPLAYCONFIG_SDR_WHITE_LEVEL`：
    /// 当 `IDXGIFactory1::IsCurrent()` 失效时重建工厂重新按 GDI 名查找 `IDXGIOutput6`，
    /// 以捕捉动态开关 HDR、WCG ↔ HDR 切换及拖动 Windows SDR 亮度滑块。
    fn refresh_output_state(&mut self) {
        if self.queried_at.elapsed() < HDR_OUTPUT_STATE_REFRESH_INTERVAL {
            return;
        }
        self.queried_at = Instant::now();

        let factory_stale = self
            .factory
            .as_ref()
            .is_none_or(|f| unsafe { !f.IsCurrent().as_bool() });
        if factory_stale {
            if let Some((factory, output6)) = enumerate_output6(&self.device_name) {
                self.factory = Some(factory);
                self.output6 = Some(output6);
            } else {
                self.factory = None;
            }
        }

        let queried_is_hdr = self.output6.as_ref().and_then(output_is_hdr);
        let effective_is_hdr = queried_is_hdr.unwrap_or(self.state.is_hdr);
        let queried_level = if effective_is_hdr {
            query_sdr_white_level(&self.device_name)
        } else {
            None
        };

        let Some(next_state) =
            evaluate_hdr_output_state_transition(self.state, queried_is_hdr, queried_level)
        else {
            return;
        };

        info!(
            prev_hdr = self.state.is_hdr,
            next_hdr = next_state.is_hdr,
            prev_white_level = ?self.state.sdr_white_level,
            next_white_level = ?next_state.sdr_white_level,
            "DXGI 输出 HDR/SDR 白电平状态发生变化，已更新归一化着色器常量"
        );
        if next_state.is_hdr && next_state.sdr_white_level.is_none() {
            warn!("HDR 输出但暂无法读取 SDR 白电平，暂按 80 nits (1.0) 处理直至恢复");
        }
        self.state = next_state;

        let params = hdr_tonemap_cbuffer_params(next_state.sdr_white_level);
        // SAFETY: `self.params_buffer` 为 16 字节 `D3D11_USAGE_DEFAULT` 常量缓冲。
        unsafe {
            if let Ok(res) = self.params_buffer.cast::<ID3D11Resource>() {
                self.context
                    .UpdateSubresource(&res, 0, None, params.as_ptr().cast(), 0, 0);
            }
        }
    }
}

/// 通过 `IDXGIOutput6::GetDesc1()` 判定输出当前是否处于 HDR10（`G2084_NONE_P2020`）色彩空间。
fn output_is_hdr(output6: &IDXGIOutput6) -> Option<bool> {
    // SAFETY: 只读查询 DXGI 1.6 输出描述符。
    let desc = unsafe { output6.GetDesc1().ok()? };
    Some(is_hdr10_dxgi_color_space(desc.ColorSpace.0))
}

/// 创建全新 `IDXGIFactory1` 并按 GDI `DeviceName` 重新枚举对应 `IDXGIOutput6`（避开陈旧工厂快照）。
fn enumerate_output6(device_name: &[u16; 32]) -> Option<(IDXGIFactory1, IDXGIOutput6)> {
    // SAFETY: 标准 DXGI 工厂与适配器/输出只读枚举。
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut adapter_index = 0u32;
        loop {
            let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(adapter_index) {
                Ok(a) => a,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => break,
            };
            adapter_index += 1;

            let mut output_index = 0u32;
            loop {
                let output: IDXGIOutput = match adapter.EnumOutputs(output_index) {
                    Ok(o) => o,
                    Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(_) => break,
                };
                output_index += 1;

                if let Ok(desc) = output.GetDesc()
                    && wide_eq(&desc.DeviceName, device_name)
                {
                    let output6 = output.cast::<IDXGIOutput6>().ok()?;
                    return Some((factory, output6));
                }
            }
        }
    }
    None
}

/// 通过 Win32 CCD (`QueryDisplayConfig` + `DisplayConfigGetDeviceInfo`) 读取指定 GDI 设备的
/// `DISPLAYCONFIG_SDR_WHITE_LEVEL`（1000 == 80 nits）；查询失败或为 0 时返回 `None`。
fn query_sdr_white_level(device_name: &[u16; 32]) -> Option<u32> {
    for attempt in 0..3 {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        // SAFETY: 标准 Win32 CCD 活跃路径缓冲区尺寸只读查询。
        let size_rc = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if size_rc != ERROR_SUCCESS || path_count == 0 {
            return None;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: `paths` 与 `modes` 容量严格匹配 `path_count` / `mode_count`。
        let query_rc = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if query_rc == ERROR_INSUFFICIENT_BUFFER && attempt < 2 {
            continue;
        }
        if query_rc != ERROR_SUCCESS {
            return None;
        }

        for path in &paths[..path_count as usize] {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            // SAFETY: `source.header` 类型与尺寸均已精确初始化。
            let src_ok =
                unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } == ERROR_SUCCESS.0 as i32;
            if !src_ok || !wide_eq(&source.viewGdiDeviceName, device_name) {
                continue;
            }

            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                SDRWhiteLevel: 0,
            };
            // SAFETY: `white.header` 类型与尺寸均已精确初始化，指向当前匹配路径的显示目标。
            let white_ok =
                unsafe { DisplayConfigGetDeviceInfo(&mut white.header) } == ERROR_SUCCESS.0 as i32;
            if white_ok && white.SDRWhiteLevel != 0 {
                return Some(white.SDRWhiteLevel);
            }
        }
        return None;
    }
    None
}

/// 比较两个以 NUL 结尾的 UTF-16 固定缓冲内容是否相等。
fn wide_eq(a: &[u16], b: &[u16]) -> bool {
    let end = |s: &[u16]| s.iter().position(|&ch| ch == 0).unwrap_or(s.len());
    a[..end(a)] == b[..end(b)]
}

/// 获取（并缓存）编译后的 HDR 归一化全屏 VS 与 PS DXBC 字节码。
fn compiled_hdr_shader_bytecode() -> Result<(&'static [u8], &'static [u8]), HdrTonemapError> {
    let cached = COMPILED_HDR_SHADERS.get_or_init(|| {
        let compile = load_d3d_compile()?;
        let vs = compile_hlsl(compile, HLSL_HDR_FULLSCREEN_VS, c"main", c"vs_4_0")?;
        let ps = compile_hlsl(compile, HLSL_HDR_TO_SDR_PS, c"main", c"ps_4_0")?;
        Ok((vs, ps))
    });
    match cached {
        Ok((vs, ps)) => Ok((vs.as_slice(), ps.as_slice())),
        Err(msg) => Err(HdrTonemapError::permanent(msg.clone())),
    }
}

/// 从 System32 动态加载 `d3dcompiler_47.dll` 中的 `D3DCompile` 符号（仅在 HDR 桌面首次触发）。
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

/// 调用 `D3DCompile` 编译内联 HLSL 源码并拷贝输出 DXBC 字节码，随后自动释放 `ID3DBlob`。
fn compile_hlsl(
    compile: FnD3DCompile,
    source: &str,
    entry: &CStr,
    target: &CStr,
) -> Result<Vec<u8>, String> {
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
            0,
            0,
            &mut code_raw,
            &mut err_raw,
        )
    };
    let err_blob = if err_raw.is_null() {
        None
    } else {
        // SAFETY: `D3DCompile` 返回的非空错误对象为 `ID3DBlob`。
        Some(unsafe { ID3DBlob::from_raw(err_raw) })
    };
    let code_blob = if code_raw.is_null() {
        None
    } else {
        // SAFETY: `D3DCompile` 返回的非空字节码对象为 `ID3DBlob`。
        Some(unsafe { ID3DBlob::from_raw(code_raw) })
    };

    if hr.is_err() {
        let diag = err_blob
            .as_ref()
            .map(|b| {
                // SAFETY: 读取 `ID3DBlob` 诊断缓冲区内容。
                unsafe {
                    let ptr = b.GetBufferPointer().cast::<u8>();
                    let len = b.GetBufferSize();
                    if ptr.is_null() || len == 0 {
                        String::new()
                    } else {
                        String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len)).into_owned()
                    }
                }
            })
            .unwrap_or_default();
        return Err(format!("HDR HLSL({target:?}) 编译失败：{hr:?} {diag}"));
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
