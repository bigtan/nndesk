//! 虚拟显示器（超级屏）基础探测与安全管理骨架实现。
//!
//! 设计原则：
//! - Windows 平台使用 `EnumDisplayDevicesW` 真实枚举本机显示适配器并识别常见虚拟显示器驱动；
//! - 未安装受支持驱动或未接入 M4 驱动控制后端时，绝不返回假成功，而是给出清晰、可操作的安装与排查提示；
//! - 预留 `VirtualDisplayDriverBackend` 扩展点与句柄登记表，为 M4 超级屏深度集成及异常退出拓扑还原打好地基。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use nndesk_application::{
    AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};

use crate::error::InfraError;

const MIN_VIRTUAL_WIDTH: u32 = 640;
const MAX_VIRTUAL_WIDTH: u32 = 7680;
const MIN_VIRTUAL_HEIGHT: u32 = 480;
const MAX_VIRTUAL_HEIGHT: u32 = 4320;
const MIN_VIRTUAL_REFRESH_HZ: u16 = 30;
const MAX_VIRTUAL_REFRESH_HZ: u16 = 240;

/// 识别到的常见虚拟显示器驱动家族分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum VirtualDisplayDriverKind {
    /// NNDesk 未来 M4 自研或内置适配的 IddCx 虚拟显示器驱动。
    NndeskIdd,
    /// 开源 Virtual Display Driver / IddSampleDriver / MikeTheTech MttVDD / SudoMaker 系列。
    IddSampleOrMttVdd,
    /// Parsec Virtual Display Adapter。
    ParsecVdd,
    /// Spacedesk / Amyuni 等第三方通用虚拟显示器驱动。
    ThirdPartyVirtualDisplay,
}

impl VirtualDisplayDriverKind {
    /// 返回面向用户提示的驱动名称。
    pub fn display_name(self) -> &'static str {
        match self {
            Self::NndeskIdd => "NNDesk Virtual Display (IddCx)",
            Self::IddSampleOrMttVdd => "Virtual Display Driver (IddCx/MttVDD)",
            Self::ParsecVdd => "Parsec Virtual Display Adapter",
            Self::ThirdPartyVirtualDisplay => "第三方虚拟显示器驱动",
        }
    }
}

/// 操作系统枚举出的单个显示适配器元数据。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisplayAdapterInfo {
    pub device_name: String,
    pub device_string: String,
    pub device_id: String,
    pub active: bool,
    pub primary: bool,
    pub mirroring_driver: bool,
    pub detected_virtual_driver: Option<VirtualDisplayDriverKind>,
}

/// 本机显示适配器与虚拟显示器驱动探测结果摘要。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VirtualDisplayProbeReport {
    pub adapters: Vec<DisplayAdapterInfo>,
    pub virtual_drivers: Vec<VirtualDisplayDriverKind>,
}

impl VirtualDisplayProbeReport {
    /// 判断当前系统是否至少识别到一个虚拟显示器驱动。
    pub fn has_virtual_driver(&self) -> bool {
        !self.virtual_drivers.is_empty()
    }
}

/// M4 超级屏驱动控制扩展点：未来接入具体 IddCx IOCTL / 管道控制后端时实现此 Trait。
pub trait VirtualDisplayDriverBackend: Send + Sync {
    /// 枚举当前主机显示适配器列表。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError>;

    /// 调用真实虚拟显示驱动创建或激活指定规格的虚拟显示器。
    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError>;

    /// 通过驱动移除指定虚拟显示器并还原原物理主屏拓扑。
    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError>;
}

/// 基于当前宿主操作系统的默认只读探测后端：真实枚举适配器，驱动控制调用明确返回可操作错误（绝不假成功）。
#[derive(Clone, Debug, Default)]
pub struct OsProbeOnlyDisplayBackend;

impl VirtualDisplayDriverBackend for OsProbeOnlyDisplayBackend {
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        enumerate_host_display_adapters()
    }

    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        let report = probe_from_adapters(&self.enumerate_adapters()?);
        if report.has_virtual_driver() {
            let names = report
                .virtual_drivers
                .iter()
                .map(|kind| kind.display_name())
                .collect::<Vec<_>>()
                .join("、");
            return Err(InfraError::VirtualDisplay {
                reason: format!(
                    "已探测到虚拟显示器驱动（{names}），但当前版本尚未启用 M4 驱动控制通道，无法自动创建 {}x{}@{}Hz 超级屏；请手动启用虚拟显示器或升级至 M4 超级屏版本",
                    spec.width, spec.height, spec.refresh_hz
                ),
            });
        }
        Err(InfraError::VirtualDisplay {
            reason: format!(
                "未检测到受支持的虚拟显示器驱动（请求 {}x{}@{}Hz，共扫描 {} 个显示适配器）；请安装 Windows IddCx Virtual Display Driver（如 Virtual-Display-Driver / Parsec VDD）并重启后重试",
                spec.width,
                spec.height,
                spec.refresh_hz,
                report.adapters.len()
            ),
        })
    }

    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        Err(InfraError::VirtualDisplay {
            reason: format!(
                "当前仅运行在探测模式，无法卸载外部虚拟显示器句柄（display_id={}）",
                handle.display_id
            ),
        })
    }
}

/// 实现 `VirtualDisplayPort` 的安全管理适配器，维护活动虚拟屏句柄表并保障紧急还原语义。
#[derive(Clone)]
pub struct SystemVirtualDisplayPort {
    backend: Arc<dyn VirtualDisplayDriverBackend>,
    active_handles: Arc<Mutex<Vec<VirtualDisplayHandle>>>,
}

impl Default for SystemVirtualDisplayPort {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemVirtualDisplayPort {
    /// 构造默认宿主探测与安全管理骨架实例。
    pub fn new() -> Self {
        Self::with_backend(Arc::new(OsProbeOnlyDisplayBackend))
    }

    /// 注入自定义驱动后端（用于 M4 真实 IddCx 驱动接入或确定性集成测试）。
    pub fn with_backend(backend: Arc<dyn VirtualDisplayDriverBackend>) -> Self {
        Self {
            backend,
            active_handles: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// 执行一次主机显示适配器与虚拟显示器驱动探测，返回结构化诊断报告。
    pub fn probe(&self) -> Result<VirtualDisplayProbeReport, AppError> {
        let adapters = self.backend.enumerate_adapters()?;
        Ok(probe_from_adapters(&adapters))
    }

    /// 返回当前由本实例托管的活跃虚拟显示器句柄快照。
    pub fn active_handles(&self) -> Result<Vec<VirtualDisplayHandle>, AppError> {
        let guard = self.lock_handles()?;
        Ok(guard.clone())
    }

    /// 获取活动句柄表互斥锁。
    fn lock_handles(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, Vec<VirtualDisplayHandle>>, InfraError> {
        self.active_handles
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "虚拟显示器状态锁已中毒".to_owned(),
            })
    }
}

impl VirtualDisplayPort for SystemVirtualDisplayPort {
    /// 校验分辨率与刷新率规格并委托底层驱动创建；未安装驱动时明确返回错误，绝不假成功。
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        validate_virtual_display_spec(spec)?;
        let handle = self.backend.create_virtual_display(spec)?;
        let mut guard = self.lock_handles()?;
        if !guard.iter().any(|item| item == &handle) {
            guard.push(handle.clone());
        }
        Ok(handle)
    }

    /// 精确还原指定虚拟显示器句柄；拒绝未登记句柄以避免误操作用户原有物理显示器。
    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        let tracked = {
            let guard = self.lock_handles()?;
            guard.iter().any(|item| item == handle)
        };
        if !tracked {
            return Err(AppError::NotFound(format!(
                "未找到受托管的虚拟显示器句柄（display_id={}）",
                handle.display_id
            )));
        }
        self.backend.destroy_virtual_display(handle)?;
        let mut guard = self.lock_handles()?;
        guard.retain(|item| item != handle);
        Ok(())
    }

    /// 紧急全量还原所有由 NNDesk 创建的虚拟显示器；无活跃句柄时幂等成功，部分失败时仍继续尝试其余句柄。
    fn restore_all(&self) -> Result<(), AppError> {
        let snapshot = {
            let guard = self.lock_handles()?;
            guard.clone()
        };
        if snapshot.is_empty() {
            return Ok(());
        }

        let mut failures = Vec::new();
        let mut restored = Vec::new();
        for handle in snapshot {
            match self.backend.destroy_virtual_display(&handle) {
                Ok(()) => restored.push(handle),
                Err(err) => failures.push(format!("display_id={}: {err}", handle.display_id)),
            }
        }
        {
            let mut guard = self.lock_handles()?;
            guard.retain(|item| !restored.contains(item));
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(AppError::from(InfraError::VirtualDisplay {
                reason: format!("部分虚拟显示器未能还原：{}", failures.join("；")),
            }))
        }
    }
}

/// 按显示适配器描述与设备 ID 匹配已知虚拟显示器驱动特征。
pub fn classify_virtual_driver(
    device_string: &str,
    device_id: &str,
) -> Option<VirtualDisplayDriverKind> {
    let combined = format!(
        "{} {}",
        device_string.to_ascii_lowercase(),
        device_id.to_ascii_lowercase()
    );
    if combined.contains("nndesk") && (combined.contains("virtual") || combined.contains("idd")) {
        return Some(VirtualDisplayDriverKind::NndeskIdd);
    }
    if combined.contains("parsec virtual display") || combined.contains("parsecvda") {
        return Some(VirtualDisplayDriverKind::ParsecVdd);
    }
    if combined.contains("iddsampledriver")
        || combined.contains("mttvdd")
        || combined.contains("sudomaker")
        || combined.contains("virtual display driver")
        || combined.contains("indirect display")
    {
        return Some(VirtualDisplayDriverKind::IddSampleOrMttVdd);
    }
    if combined.contains("spacedesk")
        || combined.contains("amyuni")
        || combined.contains("virtual display")
    {
        return Some(VirtualDisplayDriverKind::ThirdPartyVirtualDisplay);
    }
    None
}

/// 从已枚举适配器切片聚合探测报告并去重识别到的虚拟驱动种类。
pub fn probe_from_adapters(adapters: &[DisplayAdapterInfo]) -> VirtualDisplayProbeReport {
    let mut virtual_drivers = Vec::new();
    for adapter in adapters {
        let detected = adapter
            .detected_virtual_driver
            .or_else(|| classify_virtual_driver(&adapter.device_string, &adapter.device_id));
        if let Some(kind) = detected
            && !virtual_drivers.contains(&kind)
        {
            virtual_drivers.push(kind);
        }
    }
    VirtualDisplayProbeReport {
        adapters: adapters.to_vec(),
        virtual_drivers,
    }
}

/// 校验客户端请求的虚拟显示器分辨率与刷新率位于合理安全范围内。
fn validate_virtual_display_spec(spec: VirtualDisplaySpec) -> Result<(), InfraError> {
    if !(MIN_VIRTUAL_WIDTH..=MAX_VIRTUAL_WIDTH).contains(&spec.width)
        || !(MIN_VIRTUAL_HEIGHT..=MAX_VIRTUAL_HEIGHT).contains(&spec.height)
    {
        return Err(InfraError::invalid_input(
            "virtual_display.resolution",
            format!(
                "虚拟显示器分辨率 {}x{} 超出支持范围（{MIN_VIRTUAL_WIDTH}x{MIN_VIRTUAL_HEIGHT}..={MAX_VIRTUAL_WIDTH}x{MAX_VIRTUAL_HEIGHT}）",
                spec.width, spec.height
            ),
        ));
    }
    if !(MIN_VIRTUAL_REFRESH_HZ..=MAX_VIRTUAL_REFRESH_HZ).contains(&spec.refresh_hz) {
        return Err(InfraError::invalid_input(
            "virtual_display.refresh_hz",
            format!(
                "虚拟显示器刷新率 {}Hz 超出支持范围（{MIN_VIRTUAL_REFRESH_HZ}..={MAX_VIRTUAL_REFRESH_HZ}）",
                spec.refresh_hz
            ),
        ));
    }
    Ok(())
}

/// 在 Windows 上通过 `EnumDisplayDevicesW` 枚举全部显示适配器；非 Windows 返回空集合并由上层提示。
#[cfg(windows)]
fn enumerate_host_display_adapters() -> Result<Vec<DisplayAdapterInfo>, InfraError> {
    use std::mem::size_of;

    use windows::Win32::Graphics::Gdi::{
        DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICE_MIRRORING_DRIVER, DISPLAY_DEVICE_PRIMARY_DEVICE,
        DISPLAY_DEVICEW, EnumDisplayDevicesW,
    };

    const MAX_ADAPTERS: u32 = 128;
    let mut adapters = Vec::new();
    for dev_num in 0..MAX_ADAPTERS {
        let mut device = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `device` 已清零并正确设置结构体大小 `cb`，`lpdevice` 传入 `None` 表示按索引枚举本机显示适配器。
        let ok = unsafe { EnumDisplayDevicesW(None, dev_num, &mut device, 0) };
        if !ok.as_bool() {
            break;
        }
        let device_name = utf16_null_terminated(&device.DeviceName);
        let device_string = utf16_null_terminated(&device.DeviceString);
        let device_id = utf16_null_terminated(&device.DeviceID);
        let flags = device.StateFlags.0;
        let active = (flags & DISPLAY_DEVICE_ACTIVE.0) != 0;
        let primary = (flags & DISPLAY_DEVICE_PRIMARY_DEVICE.0) != 0;
        let mirroring_driver = (flags & DISPLAY_DEVICE_MIRRORING_DRIVER.0) != 0;
        let detected_virtual_driver = classify_virtual_driver(&device_string, &device_id);
        adapters.push(DisplayAdapterInfo {
            device_name,
            device_string,
            device_id,
            active,
            primary,
            mirroring_driver,
            detected_virtual_driver,
        });
    }
    Ok(adapters)
}

/// 非 Windows 平台当前无本地 IddCx 虚拟显示枚举实现，安全返回空适配器列表。
#[cfg(not(windows))]
fn enumerate_host_display_adapters() -> Result<Vec<DisplayAdapterInfo>, InfraError> {
    Ok(Vec::new())
}

/// 将 Win32 定长 UTF-16 缓冲截取至首个 NUL 终止符并解码为 Rust `String`。
#[cfg(windows)]
fn utf16_null_terminated(buffer: &[u16]) -> String {
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}
