//! Windows DXGI 纯显存（VRAM）零拷贝采集载体、同适配器 LUID 校验、D3D11 设备构造
//! 与 **4 槽环形 GPU 采集拷贝纹理池** 辅助模块。
//!
//! 设计原因：将旧单槽 `GpuCopyTextureCache` 升级为 **4 槽环形 GPU 纹理池**（`GPU_COPY_TEXTURE_RING_SLOTS = 4`），
//! 彻底消除异步硬件 MFT（RTWorkQ）或静帧缓存仍在后台读取上一帧纹理期间被下一帧 `CopyResource` 原地覆写引起的花屏撕裂。
//!
//! @author kongweiguang

#[path = "win_dxgi_meta.rs"]
mod meta;

use nndesk_application::{
    AppError,
    ports::media::{CursorInfo, DirtyRect, PixelFormat},
};
use tracing::debug;
use windows::{
    Win32::Graphics::{
        Direct3D::{
            D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_9_1,
            D3D_FEATURE_LEVEL_9_3, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
        },
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device,
            ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
        },
        Dxgi::{
            Common::{DXGI_FORMAT, DXGI_FORMAT_UNKNOWN},
            IDXGIAdapter1, IDXGIDevice,
        },
    },
    core::Interface,
};

use crate::{
    capture::win_dxgi_bridge::DxgiDuplicateFailure,
    frame_pool::{FrameSurface, GpuSurfaceBackend},
};
pub(crate) use meta::DxgiMetadataExtractor;

/// DXGI 显存采集拷贝环形纹理池深度（4 槽轮转，隔离采集 `CopyResource` 与异步编码器读取）。
pub const GPU_COPY_TEXTURE_RING_SLOTS: usize = 4;

/// 纯显存（VRAM）零拷贝采集帧：直接持有 `ID3D11Texture2D` GPU 纹理，免除 CPU staging 读回。
#[derive(Clone, Debug)]
pub struct GpuCapturedFrame {
    pub display_id: u16,
    pub width: u32,
    pub height: u32,
    pub texture: ID3D11Texture2D,
    pub capture_timestamp_us: u64,
    pub dirty_rects: Vec<DirtyRect>,
    pub cursor: Option<CursorInfo>,
}

// SAFETY: `ID3D11Texture2D` 所属设备已开启 `SetMultithreadProtected(true)`，可在采集与编码线程间安全移交。
unsafe impl Send for GpuCapturedFrame {}

impl GpuCapturedFrame {
    /// 生成跨平台 `FrameSurface::GpuHandle` 轻量化描述符。
    pub fn as_frame_surface_descriptor(&self) -> FrameSurface {
        FrameSurface::GpuHandle {
            backend: GpuSurfaceBackend::D3D11Texture2D,
            width: self.width,
            height: self.height,
            pixel_format: PixelFormat::Bgra8,
            shared_handle: self.texture.as_raw() as usize as u64,
        }
    }
}

/// DXGI 显存零拷贝抓取结果。
#[derive(Clone, Debug)]
pub enum GpuCaptureOutcome {
    Frame(GpuCapturedFrame),
    Unchanged,
    AccessLost,
}

/// 4 槽环形纯显存 `D3D11_USAGE_DEFAULT` 采集拷贝纹理池。
pub struct GpuCopyTextureCache {
    slots: [Option<ID3D11Texture2D>; GPU_COPY_TEXTURE_RING_SLOTS],
    cursor: usize,
    device_raw: usize,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl Default for GpuCopyTextureCache {
    /// 返回未分配槽位的空环形显存纹理池。
    fn default() -> Self {
        Self::new()
    }
}

impl GpuCopyTextureCache {
    /// 创建空的 4 槽环形显存纹理池。
    pub const fn new() -> Self {
        Self {
            slots: [None, None, None, None],
            cursor: 0,
            device_raw: 0,
            width: 0,
            height: 0,
            format: DXGI_FORMAT_UNKNOWN,
        }
    }

    /// 释放全部槽位纹理并归零游标（用于切屏、重绑共享设备或 `ACCESS_LOST`）。
    pub fn reset(&mut self) {
        self.slots = [None, None, None, None];
        self.cursor = 0;
        self.device_raw = 0;
        self.width = 0;
        self.height = 0;
        self.format = DXGI_FORMAT_UNKNOWN;
    }

    /// 返回当前已实际分配的环形纹理槽位数（`0..=4`，供外置测试核验轮转分配）。
    pub fn allocated_slot_count(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    /// 轮转获取下一个与源桌面尺寸/格式/设备匹配的默认显存纹理槽位（连续 4 次调用返回 4 张互不别名纹理）。
    pub fn ensure(
        &mut self,
        device: &ID3D11Device,
        src_desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11Texture2D, AppError> {
        let dev_raw = device.as_raw() as usize;
        if self.device_raw != dev_raw
            || self.width != src_desc.Width
            || self.height != src_desc.Height
            || self.format != src_desc.Format
        {
            self.reset();
            self.device_raw = dev_raw;
            self.width = src_desc.Width;
            self.height = src_desc.Height;
            self.format = src_desc.Format;
        }
        let slot_idx = self.cursor;
        self.cursor = (self.cursor + 1) % GPU_COPY_TEXTURE_RING_SLOTS;
        if let Some(existing) = &self.slots[slot_idx] {
            return Ok(existing.clone());
        }

        let mut dst_desc = *src_desc;
        dst_desc.Usage = D3D11_USAGE_DEFAULT;
        dst_desc.BindFlags = (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32;
        dst_desc.CPUAccessFlags = 0;
        dst_desc.MiscFlags = 0;
        dst_desc.MipLevels = 1;
        dst_desc.ArraySize = 1;

        let mut created = None;
        // SAFETY: `device` 有效，`dst_desc` 为合法默认显存纹理描述。
        unsafe {
            device
                .CreateTexture2D(&dst_desc, None, Some(&mut created))
                .map_err(|err| AppError::Media(format!("创建 DXGI 环形显存纹理失败：{err}")))?;
        }
        let tex = created
            .ok_or_else(|| AppError::Media("CreateTexture2D 返回空环形显存纹理".to_owned()))?;
        self.slots[slot_idx] = Some(tex.clone());
        Ok(tex)
    }
}

/// 核验外部传入的共享 `ID3D11Device` 是否与目标 `IDXGIAdapter1` 具有相同 `AdapterLuid`。
pub(crate) fn device_matches_adapter(
    device: &ID3D11Device,
    target_adapter: &IDXGIAdapter1,
) -> bool {
    // SAFETY: 仅查询 DXGI 设备与适配器的只读描述符并比对 `AdapterLuid`。
    unsafe {
        let (Ok(target_desc), Ok(dxgi_dev)) =
            (target_adapter.GetDesc1(), device.cast::<IDXGIDevice>())
        else {
            return false;
        };
        let Ok(dev_desc) = dxgi_dev.GetAdapter().and_then(|a| a.GetDesc()) else {
            return false;
        };
        dev_desc.AdapterLuid.LowPart == target_desc.AdapterLuid.LowPart
            && dev_desc.AdapterLuid.HighPart == target_desc.AdapterLuid.HighPart
    }
}

const D3D11_CAPTURE_FEATURE_LEVELS: [D3D_FEATURE_LEVEL; 6] = [
    D3D_FEATURE_LEVEL_11_1,
    D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_10_0,
    D3D_FEATURE_LEVEL_9_3,
    D3D_FEATURE_LEVEL_9_1,
];

/// DXGI 采集侧 `D3D11CreateDevice` 标志降级梯队描述。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct D3d11CaptureDeviceTier {
    pub label: &'static str,
    pub flags_bits: u32,
    pub requires_video_support: bool,
    pub requires_bgra_support: bool,
}

/// 构造单条 DXGI 采集设备创建标志降级梯队元数据。
const fn make_tier(
    label: &'static str,
    flags_bits: u32,
    vid: bool,
    bgra: bool,
) -> D3d11CaptureDeviceTier {
    D3d11CaptureDeviceTier {
        label,
        flags_bits,
        requires_video_support: vid,
        requires_bgra_support: bgra,
    }
}

const CAPTURE_DEVICE_TIERS: [D3d11CaptureDeviceTier; 3] = [
    make_tier(
        "BGRA+VIDEO",
        D3D11_CREATE_DEVICE_BGRA_SUPPORT.0 | D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0,
        true,
        true,
    ),
    make_tier("BGRA", D3D11_CREATE_DEVICE_BGRA_SUPPORT.0, false, true),
    make_tier("DEFAULT", 0, false, false),
];

/// 返回 DXGI 采集设备创建的三级降级梯队列表。
pub const fn d3d11_capture_device_creation_tiers() -> &'static [D3d11CaptureDeviceTier] {
    &CAPTURE_DEVICE_TIERS
}

/// 返回 DXGI 采集设备支持降级的 D3D11 特性级别数值序列。
pub const fn d3d11_capture_feature_level_values() -> &'static [i32] {
    &[0xB100, 0xB000, 0xA100, 0xA000, 0x9300, 0x9100]
}

/// 构造携带可选 HRESULT 的 DXGI Desktop Duplication 初始化失败记录。
fn dup_fail(hresult: Option<i32>, msg: impl Into<String>) -> DxgiDuplicateFailure {
    DxgiDuplicateFailure {
        hresult,
        error: AppError::Media(msg.into()),
    }
}

/// 在指定 DXGI 适配器上按三级标志 + 完整特性级别梯队创建多线程保护的独立 D3D11 采集设备。
pub(crate) unsafe fn create_adapter_d3d11_device(
    adapter: &IDXGIAdapter1,
) -> Result<(ID3D11Device, ID3D11DeviceContext), DxgiDuplicateFailure> {
    let mut last_failure = None;
    for (idx, tier) in CAPTURE_DEVICE_TIERS.iter().enumerate() {
        let (mut device, mut context, mut fl) = (None, None, D3D_FEATURE_LEVEL::default());
        // SAFETY: 传入有效 `IDXGIAdapter1` 与只读特性级别切片探测最兼容设备组合。
        let res = unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                Default::default(),
                D3D11_CREATE_DEVICE_FLAG(tier.flags_bits),
                Some(&D3D11_CAPTURE_FEATURE_LEVELS),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut fl),
                Some(&mut context),
            )
        };
        match res {
            Ok(()) => {
                let device = device.ok_or_else(|| dup_fail(None, "未返回 D3D11Device"))?;
                let context = context.ok_or_else(|| dup_fail(None, "未返回 D3D11DeviceContext"))?;
                if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                    let _ = unsafe { mt.SetMultithreadProtected(true) };
                }
                if idx > 0 {
                    debug!(tier = tier.label, fl = fl.0, "DXGI 采集设备已降级创建成功");
                }
                return Ok((device, context));
            }
            Err(err) => {
                last_failure = Some(dup_fail(
                    Some(err.code().0),
                    format!("D3D11CreateDevice 失败：{err}"),
                ));
            }
        }
    }
    Err(last_failure.unwrap_or_else(|| dup_fail(None, "所有 D3D11 降级梯队均未命中")))
}
