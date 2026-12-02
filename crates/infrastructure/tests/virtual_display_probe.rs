//! 虚拟显示器（超级屏）拓扑安全管理集成测试：验证驱动分类（GameViewer/Parsec/IddSample/Oray/SudoMaker）、
//! 只读宿主探测、分辨率刷新率匹配、物理拓扑快照保存与幂等 `restore_all` 回滚（绝不改动宿主机真实屏幕配置）。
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
    DisplayAdapterInfo, DisplayModeCandidate, DisplayTopologyEntry, DisplayTopologySnapshot,
    InfraError, SystemVirtualDisplayPort, VirtualDisplayDriverBackend, VirtualDisplayDriverKind,
    classify_virtual_driver, compute_primary_switch_shifts, probe_from_adapters,
    select_best_display_mode, virtual_display_state_path,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 模拟支持物理拓扑快照与驱动激活的零副作用后端，用于验证完整超级屏生命周期而不改动宿主机屏幕。
#[derive(Default)]
struct MockTopologyDriverBackend {
    next_id: Mutex<u16>,
    fail_on_create: bool,
    fail_destroy_ids: Vec<u16>,
    destroyed: Mutex<Vec<u16>>,
    restored_snapshots: Mutex<Vec<DisplayTopologySnapshot>>,
}

impl MockTopologyDriverBackend {
    /// 返回固定的双屏物理基线拓扑快照，便于精确断言还原。
    fn sample_physical_snapshot() -> DisplayTopologySnapshot {
        DisplayTopologySnapshot {
            entries: vec![
                DisplayTopologyEntry {
                    device_name: "\\\\.\\DISPLAY1".to_owned(),
                    device_string: "NVIDIA GeForce RTX 5080".to_owned(),
                    device_id: "PCI\\VEN_10DE".to_owned(),
                    active: true,
                    primary: true,
                    position_x: 0,
                    position_y: 0,
                    width: 2560,
                    height: 1440,
                    refresh_hz: 144,
                    bits_per_pel: 32,
                    detected_virtual_driver: None,
                },
                DisplayTopologyEntry {
                    device_name: "\\\\.\\DISPLAY2".to_owned(),
                    device_string: "SudoMaker Virtual Display Driver".to_owned(),
                    device_id: "ROOT\\MTTVDD\\0000".to_owned(),
                    active: false,
                    primary: false,
                    position_x: 0,
                    position_y: 0,
                    width: 0,
                    height: 0,
                    refresh_hz: 0,
                    bits_per_pel: 0,
                    detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
                },
            ],
        }
    }
}

impl VirtualDisplayDriverBackend for MockTopologyDriverBackend {
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        Ok(vec![
            DisplayAdapterInfo {
                device_name: "\\\\.\\DISPLAY1".to_owned(),
                device_string: "NVIDIA GeForce RTX 5080".to_owned(),
                device_id: "PCI\\VEN_10DE".to_owned(),
                active: true,
                primary: true,
                mirroring_driver: false,
                detected_virtual_driver: None,
            },
            DisplayAdapterInfo {
                device_name: "\\\\.\\DISPLAY2".to_owned(),
                device_string: "SudoMaker Virtual Display Driver".to_owned(),
                device_id: "ROOT\\MTTVDD\\0000".to_owned(),
                active: false,
                primary: false,
                mirroring_driver: false,
                detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
            },
        ])
    }

    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        Ok(Self::sample_physical_snapshot())
    }

    fn restore_topology_snapshot(
        &self,
        snapshot: &DisplayTopologySnapshot,
    ) -> Result<(), InfraError> {
        let mut guard = self
            .restored_snapshots
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "锁中毒".to_owned(),
            })?;
        guard.push(snapshot.clone());
        Ok(())
    }

    fn create_virtual_display(
        &self,
        _spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        if self.fail_on_create {
            return Err(InfraError::VirtualDisplay {
                reason: "模拟未安装或未插入虚拟显示器驱动".to_owned(),
            });
        }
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
            token: format!("\\\\.\\DISPLAY{}", id + 1),
        })
    }

    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        if self.fail_destroy_ids.contains(&handle.display_id) {
            return Err(InfraError::VirtualDisplay {
                reason: format!("模拟卸载 display_id={} 失败", handle.display_id),
            });
        }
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

/// 验证常见虚拟显示器驱动名称与硬件 ID 识别规则（GameViewer/Parsec/IddSample/Oray/SudoMaker/NNDesk），不误报物理显卡。
#[test]
fn virtual_display_classifier_identifies_known_drivers() {
    assert_eq!(
        classify_virtual_driver("NVIDIA GeForce RTX 5080", "PCI\\VEN_10DE"),
        None
    );
    assert_eq!(
        classify_virtual_driver("AMD Radeon(TM) Graphics", "PCI\\VEN_1002"),
        None
    );
    assert_eq!(
        classify_virtual_driver("GameViewer Virtual Display Adapter", "ROOT\\GAMEVIEWER"),
        Some(VirtualDisplayDriverKind::GameViewerVdd)
    );
    assert_eq!(
        classify_virtual_driver("IddSampleDriver Device", "ROOT\\DISPLAY\\0000"),
        Some(VirtualDisplayDriverKind::IddSampleOrMttVdd)
    );
    assert_eq!(
        classify_virtual_driver("SudoMaker Virtual Display", "ROOT\\SUDOMAKER"),
        Some(VirtualDisplayDriverKind::IddSampleOrMttVdd)
    );
    assert_eq!(
        classify_virtual_driver("Parsec Virtual Display Adapter", "ROOT\\PARSEC"),
        Some(VirtualDisplayDriverKind::ParsecVdd)
    );
    assert_eq!(
        classify_virtual_driver("OrayIddDriver Device", "ROOT\\ORAY"),
        Some(VirtualDisplayDriverKind::OrayVdd)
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

/// 验证分辨率与刷新率最佳候选模式匹配算法优先精确命中、其次匹配同分辨率最接近刷新率。
#[test]
fn virtual_display_mode_matcher_selects_best_resolution_and_refresh() {
    let modes = vec![
        DisplayModeCandidate {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 2560,
            height: 1440,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 2560,
            height: 1440,
            refresh_hz: 120,
            bits_per_pel: 32,
        },
    ];

    assert_eq!(
        select_best_display_mode(&modes, 2560, 1440, 120),
        Some(modes[2])
    );
    assert_eq!(
        select_best_display_mode(&modes, 2560, 1440, 144),
        Some(modes[2])
    );
    assert_eq!(
        select_best_display_mode(&modes, 1920, 1080, 60),
        Some(modes[0])
    );
    assert_eq!(select_best_display_mode(&[], 1920, 1080, 60), None);
}

/// 验证只读探测与快照采集在真实宿主机上安全无副作用，且无驱动失败路径绝不假成功。
#[test]
fn readonly_host_probe_and_fail_closed_when_driver_missing() -> TestResult {
    let real_port = SystemVirtualDisplayPort::new();
    let report = real_port.probe()?;
    let snapshot = real_port.capture_topology_snapshot()?;
    assert_eq!(
        probe_from_adapters(&report.adapters).adapters.len(),
        report.adapters.len()
    );
    assert_eq!(snapshot.entries.len(), report.adapters.len());
    // 无活跃虚拟屏时紧急全量还原严格幂等且不触发任何宿主显示变更。
    real_port.restore_all()?;

    // 模拟无驱动失败场景：返回清晰 Media 错误且不遗留基线或活跃句柄。
    let missing_backend = Arc::new(MockTopologyDriverBackend {
        fail_on_create: true,
        ..Default::default()
    });
    let fail_port = SystemVirtualDisplayPort::with_backend(missing_backend);
    let err = fail_port
        .create_or_activate(VirtualDisplaySpec {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            make_primary: false,
        })
        .err()
        .ok_or("驱动缺失时严禁返回假成功")?;
    assert!(matches!(err, AppError::Media(_)));
    assert!(fail_port.active_handles()?.is_empty());
    assert!(fail_port.saved_baseline_snapshot()?.is_none());
    Ok(())
}

/// 验证非法分辨率或刷新率规格在触达驱动前即被拒绝。
#[test]
fn virtual_display_rejects_out_of_range_spec() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend::default());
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

/// 验证完整超级屏生命周期：激活前保存物理基线快照、精确单屏还原、全量 `restore_all` 恢复原物理主屏且多次调用幂等。
#[test]
fn virtual_display_saves_baseline_and_restores_topology_idempotently() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend::default());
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

    let baseline = port
        .saved_baseline_snapshot()?
        .ok_or("首次激活后必须保留物理拓扑基线快照")?;
    assert_eq!(baseline.primary_physical_device(), Some("\\\\.\\DISPLAY1"));
    assert_eq!(baseline.right_most_active_edge(), 2560);

    let unknown = VirtualDisplayHandle {
        display_id: 999,
        token: "unknown".to_owned(),
    };
    assert!(matches!(
        port.restore_physical_topology(&unknown),
        Err(AppError::NotFound(_))
    ));

    // 移除第一个虚拟屏时仍有第二个在活跃，暂不清空基线。
    port.restore_physical_topology(&h1)?;
    assert_eq!(port.active_handles()?, vec![h2.clone()]);
    assert!(port.saved_baseline_snapshot()?.is_some());

    // 紧急全量还原应卸载剩余虚拟屏并按基线快照恢复原物理主屏，且二次调用幂等。
    port.restore_all()?;
    assert!(port.active_handles()?.is_empty());
    assert!(port.saved_baseline_snapshot()?.is_none());
    port.restore_all()?;

    let destroyed = backend
        .destroyed
        .lock()
        .map_err(|_| "mock lock poisoned")?
        .clone();
    assert_eq!(destroyed, vec![h1.display_id, h2.display_id]);

    let restored = backend
        .restored_snapshots
        .lock()
        .map_err(|_| "mock lock poisoned")?
        .clone();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0], baseline);
    Ok(())
}

/// 验证即使个别虚拟屏卸载失败，`restore_all` 仍强制尝试恢复物理拓扑基线以防物理主屏黑屏。
#[test]
fn virtual_display_restore_all_still_restores_baseline_on_partial_destroy_failure() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend {
        fail_destroy_ids: vec![1],
        ..Default::default()
    });
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());
    let spec = VirtualDisplaySpec {
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        make_primary: true,
    };
    let _h1 = port.create_or_activate(spec)?;
    let _h2 = port.create_or_activate(spec)?;

    let err = port
        .restore_all()
        .err()
        .ok_or("句柄 1 卸载失败时必须向上报告错误")?;
    assert!(matches!(err, AppError::Media(_)));
    // 句柄 2 仍被成功卸载，且物理拓扑基线快照仍被执行了恢复。
    assert_eq!(port.active_handles()?.len(), 1);
    let restored = backend
        .restored_snapshots
        .lock()
        .map_err(|_| "mock lock poisoned")?
        .clone();
    assert_eq!(restored.len(), 1);
    Ok(())
}

/// 验证跨进程崩溃恢复：Worker 激活虚拟屏后未经 `restore_all` 意外终止，新监管器实例共享状态文件调用 `restore_all()` 可完整卸载并恢复物理基线。
#[test]
fn virtual_display_cross_process_crash_recovery_via_persisted_state() -> TestResult {
    let dir = tempfile::tempdir()?;
    let state_path = virtual_display_state_path(dir.path());

    // 1. 模拟子 `--worker` 进程激活虚拟屏后强杀退出（不调用 restore_all）。
    let worker_backend = Arc::new(MockTopologyDriverBackend::default());
    let worker_handle = {
        let worker_port = SystemVirtualDisplayPort::with_backend_and_state_file(
            worker_backend,
            state_path.clone(),
        );
        let handle = worker_port.create_or_activate(VirtualDisplaySpec {
            width: 2560,
            height: 1440,
            refresh_hz: 120,
            make_primary: true,
        })?;
        assert!(state_path.exists());
        handle
    };

    // 2. 模拟父 Session 0 监管器（空内存态）检测到 Worker 崩溃，读取同一状态文件执行 `restore_all()`。
    let supervisor_backend = Arc::new(MockTopologyDriverBackend::default());
    let supervisor_port = SystemVirtualDisplayPort::with_backend_and_state_file(
        Arc::clone(&supervisor_backend) as Arc<dyn VirtualDisplayDriverBackend>,
        state_path.clone(),
    );
    assert!(supervisor_port.active_handles()?.is_empty());
    supervisor_port.restore_all()?;

    assert!(!state_path.exists());
    let destroyed = supervisor_backend
        .destroyed
        .lock()
        .map_err(|_| "mock lock poisoned")?
        .clone();
    assert_eq!(destroyed, vec![worker_handle.display_id]);

    let restored = supervisor_backend
        .restored_snapshots
        .lock()
        .map_err(|_| "mock lock poisoned")?
        .clone();
    assert_eq!(restored.len(), 1);
    assert_eq!(
        restored[0],
        MockTopologyDriverBackend::sample_physical_snapshot()
    );

    // 3. 再次调用 `restore_all()` 保持严格幂等，不重复调用驱动。
    supervisor_port.restore_all()?;
    assert_eq!(
        supervisor_backend
            .destroyed
            .lock()
            .map_err(|_| "mock lock poisoned")?
            .len(),
        1
    );
    Ok(())
}

/// 验证设为主屏时的坐标平移算法：消除新主屏 `(0, 0)` 与原主屏/负坐标副屏的重叠并保留相对排布。
#[test]
fn primary_switch_shifts_existing_active_displays_without_overlap() {
    let single = MockTopologyDriverBackend::sample_physical_snapshot();
    assert_eq!(
        compute_primary_switch_shifts(&single, "\\\\.\\DISPLAY2", 1920),
        vec![("\\\\.\\DISPLAY1".to_owned(), 1920, 0)]
    );

    let multi_with_negative = DisplayTopologySnapshot {
        entries: vec![
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY1".to_owned(),
                device_string: "Left Monitor".to_owned(),
                device_id: "PCI\\1".to_owned(),
                active: true,
                primary: false,
                position_x: -1920,
                position_y: 120,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                bits_per_pel: 32,
                detected_virtual_driver: None,
            },
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY2".to_owned(),
                device_string: "Primary Monitor".to_owned(),
                device_id: "PCI\\2".to_owned(),
                active: true,
                primary: true,
                position_x: 0,
                position_y: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 144,
                bits_per_pel: 32,
                detected_virtual_driver: None,
            },
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY3".to_owned(),
                device_string: "Virtual Display".to_owned(),
                device_id: "ROOT\\VDD".to_owned(),
                active: false,
                primary: false,
                position_x: 0,
                position_y: 0,
                width: 0,
                height: 0,
                refresh_hz: 0,
                bits_per_pel: 0,
                detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
            },
        ],
    };
    let shifts = compute_primary_switch_shifts(&multi_with_negative, "\\\\.\\DISPLAY3", 3840);
    assert_eq!(
        shifts,
        vec![
            ("\\\\.\\DISPLAY1".to_owned(), 3840, 120),
            ("\\\\.\\DISPLAY2".to_owned(), 5760, 0),
        ]
    );

    // 若现有活跃显示器均已位于新主屏右侧，则无需额外平移。
    let already_right = DisplayTopologySnapshot {
        entries: vec![DisplayTopologyEntry {
            device_name: "\\\\.\\DISPLAY1".to_owned(),
            device_string: "Right Monitor".to_owned(),
            device_id: "PCI\\1".to_owned(),
            active: true,
            primary: false,
            position_x: 4000,
            position_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            bits_per_pel: 32,
            detected_virtual_driver: None,
        }],
    };
    assert!(compute_primary_switch_shifts(&already_right, "\\\\.\\DISPLAY2", 1920).is_empty());
}
