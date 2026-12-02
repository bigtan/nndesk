//! 虚拟显示器（超级屏）探测与安全管理骨架集成测试：验证驱动分类、绝不假成功语义与 M4 扩展后端还原闭环。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::{Arc, Mutex},
};

use nndesk_application::{
    AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};
use nndesk_infrastructure::{
    DisplayAdapterInfo, InfraError, SystemVirtualDisplayPort, VirtualDisplayDriverBackend,
    VirtualDisplayDriverKind, classify_virtual_driver, probe_from_adapters,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 模拟 M4 驱动控制后端，用于验证句柄登记、单句柄还原与紧急 `restore_all` 全量还原。
#[derive(Default)]
struct StubM4DriverBackend {
    next_id: Mutex<u16>,
    destroyed: Mutex<Vec<u16>>,
}

impl VirtualDisplayDriverBackend for StubM4DriverBackend {
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        Ok(vec![DisplayAdapterInfo {
            device_name: "\\\\.\\DISPLAY2".to_owned(),
            device_string: "NNDesk Virtual Display Adapter".to_owned(),
            device_id: "ROOT\\NNDESK_IDD\\0000".to_owned(),
            active: true,
            primary: false,
            mirroring_driver: false,
            detected_virtual_driver: Some(VirtualDisplayDriverKind::NndeskIdd),
        }])
    }

    fn create_virtual_display(
        &self,
        _spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        let mut guard = self
            .next_id
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "锁中毒".to_owned(),
            })?;
        *guard += 1;
        let id = *guard;
        Ok(VirtualDisplayHandle {
            display_id: id,
            token: format!("m4-vdd-{id}"),
        })
    }

    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        let mut guard = self
            .destroyed
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "锁中毒".to_owned(),
            })?;
        guard.push(handle.display_id);
        Ok(())
    }
}

/// 验证常见虚拟显示器驱动名称与硬件 ID 识别规则，不误报普通物理显卡。
#[test]
fn virtual_display_classifier_identifies_known_drivers() {
    assert_eq!(
        classify_virtual_driver("NVIDIA GeForce RTX 4090", "PCI\\VEN_10DE"),
        None
    );
    assert_eq!(
        classify_virtual_driver("IddSampleDriver Device", "ROOT\\DISPLAY\\0000"),
        Some(VirtualDisplayDriverKind::IddSampleOrMttVdd)
    );
    assert_eq!(
        classify_virtual_driver("Parsec Virtual Display Adapter", "ROOT\\PARSEC"),
        Some(VirtualDisplayDriverKind::ParsecVdd)
    );
    assert_eq!(
        classify_virtual_driver("NNDesk Virtual Display", "ROOT\\NNDESK_IDD"),
        Some(VirtualDisplayDriverKind::NndeskIdd)
    );
    assert_eq!(
        classify_virtual_driver("spacedesk Graphics Adapter", "ROOT\\SPACEDESK"),
        Some(VirtualDisplayDriverKind::ThirdPartyVirtualDisplay)
    );
}

/// 验证宿主真实探测可安全执行，且未启用 M4 控制后端时 `create_or_activate` 绝不假成功。
#[test]
fn system_virtual_display_probe_and_fail_closed_without_driver_control() -> TestResult {
    let port = SystemVirtualDisplayPort::new();
    let report = port.probe()?;

    #[cfg(windows)]
    {
        // Windows 主机至少能探测到枚举出的显示适配器切片（不崩溃且结构完整）。
        let _ = report.adapters.len();
    }
    let _ = probe_from_adapters(&report.adapters);

    let spec = VirtualDisplaySpec {
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        make_primary: false,
    };
    let err = port
        .create_or_activate(spec)
        .err()
        .ok_or("未启用驱动控制通道时严禁返回假成功")?;
    assert!(matches!(err, AppError::Media(_)));
    assert!(port.active_handles()?.is_empty());

    // 无活跃虚拟屏时紧急全量还原应幂等成功。
    port.restore_all()?;
    Ok(())
}

/// 验证非法分辨率或刷新率规格在触达驱动前即被拒绝。
#[test]
fn virtual_display_rejects_out_of_range_spec() -> TestResult {
    let backend = Arc::new(StubM4DriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend(backend);

    let bad_resolution = VirtualDisplaySpec {
        width: 320,
        height: 240,
        refresh_hz: 60,
        make_primary: false,
    };
    assert!(matches!(
        port.create_or_activate(bad_resolution),
        Err(AppError::InvalidState(_))
    ));

    let bad_refresh = VirtualDisplaySpec {
        width: 1920,
        height: 1080,
        refresh_hz: 500,
        make_primary: false,
    };
    assert!(matches!(
        port.create_or_activate(bad_refresh),
        Err(AppError::InvalidState(_))
    ));
    Ok(())
}

/// 验证注入 M4 扩展后端时的句柄生命周期：创建、精确还原、未知句柄拒绝与 `restore_all` 紧急全量还原。
#[test]
fn virtual_display_tracks_handles_and_restores_all() -> TestResult {
    let backend = Arc::new(StubM4DriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());

    let spec = VirtualDisplaySpec {
        width: 2560,
        height: 1440,
        refresh_hz: 120,
        make_primary: true,
    };
    let h1 = port.create_or_activate(spec)?;
    let h2 = port.create_or_activate(spec)?;
    assert_eq!(port.active_handles()?.len(), 2);

    let unknown = VirtualDisplayHandle {
        display_id: 999,
        token: "unknown".to_owned(),
    };
    assert!(matches!(
        port.restore_physical_topology(&unknown),
        Err(AppError::NotFound(_))
    ));

    port.restore_physical_topology(&h1)?;
    assert_eq!(port.active_handles()?, vec![h2.clone()]);

    port.restore_all()?;
    assert!(port.active_handles()?.is_empty());

    let destroyed = backend
        .destroyed
        .lock()
        .map_err(|_| "stub lock poisoned")?
        .clone();
    assert_eq!(destroyed, vec![h1.display_id, h2.display_id]);
    Ok(())
}
