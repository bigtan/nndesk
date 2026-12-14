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
    ports::media::{
        VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec, VirtualDisplayTarget,
    },
};
use nndesk_domain::VirtualDisplayLifetime;
use nndesk_infrastructure::{
    DisplayAdapterInfo, DisplayModeCandidate, DisplayTopologyEntry, DisplayTopologySnapshot,
    InfraError, OnlineIddInterfaces, SystemVirtualDisplayPort, VirtualDisplayDriverBackend,
    VirtualDisplayDriverKind, classify_virtual_driver, compute_primary_switch_shifts,
    evaluate_virtual_display_capability, has_reached_min_protocol_adapters, is_mtt_vdd_hardware_id,
    probe_from_adapters, select_best_display_mode, virtual_display_ledger_path,
    virtual_display_state_path,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 模拟支持物理拓扑快照与驱动激活的零副作用后端，用于验证完整超级屏生命周期而不改动宿主机屏幕。
#[derive(Default)]
struct MockTopologyDriverBackend {
    next_id: Mutex<u16>,
    fail_on_create: bool,
    fail_on_enumerate: bool,
    fail_on_restore_topology: bool,
    fail_destroy_ids: Vec<u16>,
    headless: bool,
    virtual_display2_active: bool,
    virtual_device_name: Option<&'static str>,
    created_devices: Mutex<Vec<String>>,
    destroyed: Mutex<Vec<u16>>,
    restored_snapshots: Mutex<Vec<DisplayTopologySnapshot>>,
    preserved_devices: Mutex<Vec<String>>,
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
    /// 让枚举与创建令牌独立变化，以覆盖系统别名和查询失败时不能推断设备离线的约束。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        if self.fail_on_enumerate {
            return Err(InfraError::VirtualDisplay {
                reason: "模拟适配器枚举失败".to_owned(),
            });
        }
        let created = self.created_devices.lock().unwrap().clone();
        let disp2_name = self.virtual_device_name.unwrap_or(r"\\.\DISPLAY2");
        let disp2_active = self.virtual_display2_active
            || created.iter().any(|d| d.eq_ignore_ascii_case(disp2_name));
        let mut list = vec![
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
                device_name: disp2_name.to_owned(),
                device_string: "SudoMaker Virtual Display Driver".to_owned(),
                device_id: "ROOT\\MTTVDD\\0000".to_owned(),
                active: disp2_active,
                primary: false,
                mirroring_driver: false,
                detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
            },
        ];
        if self.virtual_display2_active
            || created
                .iter()
                .any(|d| d.eq_ignore_ascii_case(r"\\.\DISPLAY3"))
        {
            list.push(DisplayAdapterInfo {
                device_name: "\\\\.\\DISPLAY3".to_owned(),
                device_string: "SudoMaker Virtual Display Driver".to_owned(),
                device_id: "ROOT\\MTTVDD\\0000".to_owned(),
                active: true,
                primary: false,
                mirroring_driver: false,
                detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
            });
        }
        Ok(list)
    }

    /// 允许从无物理输出的基线走真实会话申请流程，避免测试直接伪造槽位或引用数。
    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        let mut snapshot = Self::sample_physical_snapshot();
        if self.headless {
            snapshot.entries.clear();
        }
        Ok(snapshot)
    }

    /// 同时核对点屏时交给 CCD 的保留清单，避免只检查驱动未拔屏而遗漏虚拟路径被分离。
    fn restore_topology_preserving_virtuals(
        &self,
        snapshot: &DisplayTopologySnapshot,
        _ccd: Option<&nndesk_infrastructure::CcdActiveTopologySnapshot>,
        preserved: &[String],
    ) -> Result<(), InfraError> {
        *self.preserved_devices.lock().unwrap() = preserved.to_vec();
        self.restore_topology_snapshot(snapshot)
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
        if self.fail_on_restore_topology {
            return Err(InfraError::VirtualDisplay {
                reason: "模拟拓扑快照还原失败（例如历史主屏已拔出）".to_owned(),
            });
        }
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
        let dev = format!("\\\\.\\DISPLAY{}", id + 1);
        self.created_devices.lock().unwrap().push(dev.clone());
        Ok(VirtualDisplayHandle::new(id, dev))
    }

    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        if self.fail_destroy_ids.contains(&handle.display_id) {
            return Err(InfraError::VirtualDisplay {
                reason: format!("模拟卸载 display_id={} 失败", handle.display_id),
            });
        }
        if let Some(dev) = handle.device_name() {
            self.created_devices
                .lock()
                .unwrap()
                .retain(|d| !d.eq_ignore_ascii_case(dev));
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
        classify_virtual_driver("MttVDD Virtual Display", "ROOT\\MTTVDD\\0000"),
        Some(VirtualDisplayDriverKind::IddSampleOrMttVdd)
    );
    assert_eq!(
        classify_virtual_driver("SudoMaker Virtual Display", "ROOT\\SUDOMAKER"),
        Some(VirtualDisplayDriverKind::SudoVda)
    );
    assert_eq!(
        classify_virtual_driver("SudoVDA Virtual Display Adapter", "ROOT\\SUDOVDA\\0000"),
        Some(VirtualDisplayDriverKind::SudoVda)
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
    real_port.reclaim_ephemeral_and_privacy()?;

    // 模拟无驱动失败场景：返回清晰 Media 错误且不遗留基线或活跃句柄。
    let missing_backend = Arc::new(MockTopologyDriverBackend {
        fail_on_create: true,
        ..Default::default()
    });
    let fail_port = SystemVirtualDisplayPort::with_backend(missing_backend);
    let err = fail_port
        .create_display(
            VirtualDisplaySpec {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                make_primary: false,
                ..Default::default()
            },
            VirtualDisplayLifetime::SessionEphemeral,
        )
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
        ..Default::default()
    };
    assert!(matches!(
        port.create_display(bad_resolution, VirtualDisplayLifetime::SessionEphemeral),
        Err(AppError::InvalidState(_))
    ));

    let bad_refresh = VirtualDisplaySpec {
        width: 1920,
        height: 1080,
        refresh_hz: 500,
        make_primary: false,
        ..Default::default()
    };
    assert!(matches!(
        port.create_display(bad_refresh, VirtualDisplayLifetime::SessionEphemeral),
        Err(AppError::InvalidState(_))
    ));
    Ok(())
}

/// 只有可核验的离线设备才允许清账，未知令牌不得影响后续精确还原与全量幂等清理。
#[test]
fn virtual_display_saves_baseline_and_restores_topology_idempotently() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());

    let spec = VirtualDisplaySpec {
        width: 2560,
        height: 1440,
        refresh_hz: 120,
        make_primary: true,
        ..Default::default()
    };
    let h1 = port.create_display(spec, VirtualDisplayLifetime::SessionEphemeral)?;
    let h2 = port.create_display(spec, VirtualDisplayLifetime::SessionEphemeral)?;
    assert_eq!(port.active_handles()?.len(), 2);

    let baseline = port
        .saved_baseline_snapshot()?
        .ok_or("首次激活后必须保留物理拓扑基线快照")?;
    assert_eq!(baseline.primary_physical_device(), Some("\\\\.\\DISPLAY1"));
    assert_eq!(baseline.right_most_active_edge(), 2560);

    let unknown = VirtualDisplayHandle::new(999, "unknown");
    assert!(matches!(
        port.remove_display(&VirtualDisplayTarget::from_handle(&unknown), false),
        Err(AppError::InvalidState(_))
    ));

    // 移除第一个虚拟屏时仍有第二个在活跃，暂不清空基线。
    port.remove_display(&VirtualDisplayTarget::from_handle(&h1), false)?;
    assert_eq!(port.active_handles()?, vec![h2.clone()]);
    assert!(port.saved_baseline_snapshot()?.is_some());

    // 紧急全量还原应卸载剩余虚拟屏并按基线快照恢复原物理主屏，且二次调用幂等。
    port.reclaim_ephemeral_and_privacy()?;
    assert!(port.active_handles()?.is_empty());
    assert!(port.saved_baseline_snapshot()?.is_none());
    port.reclaim_ephemeral_and_privacy()?;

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

/// 验证即使个别虚拟屏卸载失败，`reclaim_ephemeral_and_privacy` 仍强制尝试恢复物理拓扑基线以防物理主屏黑屏。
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
        ..Default::default()
    };
    let _h1 = port.create_display(spec, VirtualDisplayLifetime::SessionEphemeral)?;
    let _h2 = port.create_display(spec, VirtualDisplayLifetime::SessionEphemeral)?;

    let err = port
        .reclaim_ephemeral_and_privacy()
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

/// 验证跨进程崩溃恢复：Worker 激活虚拟屏后未经回收意外终止，新监管器实例共享账本调用 `reclaim_ephemeral_and_privacy()` 可完整卸载并恢复物理基线。
#[test]
fn virtual_display_cross_process_crash_recovery_via_persisted_state() -> TestResult {
    let dir = tempfile::tempdir()?;
    let ledger_path = virtual_display_ledger_path(dir.path());

    // 1. 模拟子 `--worker` 进程激活虚拟屏后强杀退出。
    let worker_backend = Arc::new(MockTopologyDriverBackend::default());
    let worker_handle = {
        let worker_port = SystemVirtualDisplayPort::with_backend_and_ledger_file(
            worker_backend,
            ledger_path.clone(),
        );
        let handle = worker_port.create_display(
            VirtualDisplaySpec {
                width: 2560,
                height: 1440,
                refresh_hz: 120,
                make_primary: true,
                ..Default::default()
            },
            VirtualDisplayLifetime::SessionEphemeral,
        )?;
        assert!(ledger_path.exists());
        handle
    };

    // 2. 模拟父 Session 0 监管器（空内存态）检测到 Worker 崩溃（OS 中 \\.\DISPLAY2 仍在线），读取同一账本执行回收。
    let supervisor_backend = Arc::new(MockTopologyDriverBackend {
        virtual_display2_active: true,
        ..Default::default()
    });
    let supervisor_port = SystemVirtualDisplayPort::with_backend_and_ledger_file(
        Arc::clone(&supervisor_backend) as Arc<dyn VirtualDisplayDriverBackend>,
        ledger_path.clone(),
    );
    assert!(supervisor_port.active_handles()?.is_empty());
    supervisor_port.reclaim_ephemeral_and_privacy()?;

    assert!(!ledger_path.exists());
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

    // 3. 再次调用保持严格幂等，不重复调用驱动。
    supervisor_port.reclaim_ephemeral_and_privacy()?;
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

/// 加载失败不能把空内存当作已清理的依据，恢复文件修复后同一端口应能准确重试一次。
#[test]
fn restore_all_preserves_unreadable_recovery_state_until_retry() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_ledger_path(dir.path());
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let worker =
        SystemVirtualDisplayPort::with_backend_and_ledger_file(backend.clone(), path.clone());
    let handle = worker.create_display(
        VirtualDisplaySpec::extend(0, 1920, 1080, 60),
        VirtualDisplayLifetime::SessionEphemeral,
    )?;
    drop(worker);
    let original = std::fs::read(&path)?;
    let truncated = &original[..original.len() / 2];
    std::fs::write(&path, truncated)?;

    let recovery =
        SystemVirtualDisplayPort::with_backend_and_ledger_file(backend.clone(), path.clone());
    for _ in 0..2 {
        assert!(recovery.reclaim_ephemeral_and_privacy().is_err());
        assert_eq!(std::fs::read(&path)?, truncated);
    }
    assert!(backend.destroyed.lock().unwrap().is_empty());
    assert!(backend.restored_snapshots.lock().unwrap().is_empty());

    std::fs::write(&path, original)?;
    recovery.reclaim_ephemeral_and_privacy()?;
    recovery.reclaim_ephemeral_and_privacy()?;
    assert_eq!(*backend.destroyed.lock().unwrap(), vec![handle.display_id]);
    assert_eq!(backend.restored_snapshots.lock().unwrap().len(), 1);
    assert!(!path.exists());
    Ok(())
}

/// 防窥接管后若恢复文件损坏，关机清理仍需尝试点亮物理屏，同时保留未核验的槽位及原文件。
#[test]
fn unreadable_state_does_not_block_live_physical_recovery() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_ledger_path(dir.path());
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port =
        SystemVirtualDisplayPort::with_backend_and_ledger_file(backend.clone(), path.clone());
    let handle = port.acquire_privacy_takeover(1920, 1080, 60)?;
    let original = std::fs::read(&path)?;
    let truncated = &original[..original.len() / 2];
    std::fs::write(&path, truncated)?;

    assert!(port.reclaim_ephemeral_and_privacy().is_err());
    assert_eq!(
        *backend.restored_snapshots.lock().unwrap(),
        vec![MockTopologyDriverBackend::sample_physical_snapshot()]
    );
    assert!(backend.destroyed.lock().unwrap().is_empty());
    assert_eq!(port.active_handles()?, vec![handle.clone()]);
    assert_eq!(port.privacy_takeover_ref_count()?, 1);
    assert_eq!(std::fs::read(&path)?, truncated);

    std::fs::write(&path, original)?;
    port.reclaim_ephemeral_and_privacy()?;
    assert_eq!(*backend.destroyed.lock().unwrap(), vec![handle.display_id]);
    assert_eq!(port.privacy_takeover_ref_count()?, 0);
    assert!(!path.exists());
    Ok(())
}

/// 读盘与物理屏恢复同时失败时要报告两项原因，保留手动屏与专用屏，避免丢失故障线索。
#[test]
fn live_recovery_preserves_manual_displays_and_reports_both_failures() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_ledger_path(dir.path());
    let backend = Arc::new(MockTopologyDriverBackend {
        fail_on_restore_topology: true,
        ..Default::default()
    });
    let port =
        SystemVirtualDisplayPort::with_backend_and_ledger_file(backend.clone(), path.clone());
    let manual = port.create_display(
        VirtualDisplaySpec::extend(0, 1920, 1080, 60),
        VirtualDisplayLifetime::SessionEphemeral,
    )?;
    let private = port.acquire_privacy_takeover(1920, 1080, 60)?;
    std::fs::write(&path, b"{")?;
    let error = port
        .reclaim_ephemeral_and_privacy()
        .expect_err("两项失败均须报告")
        .to_string();
    assert!(error.contains("解析状态文件失败"));
    assert!(error.contains("模拟拓扑快照还原失败"));
    assert_eq!(
        *backend.preserved_devices.lock().unwrap(),
        vec![
            manual.device_name().unwrap(),
            private.device_name().unwrap()
        ]
    );
    assert_eq!(port.active_handles()?, vec![manual, private]);
    assert!(backend.destroyed.lock().unwrap().is_empty());
    assert_eq!(std::fs::read(&path)?, b"{");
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

/// 真实故障回归：磁盘残留“空 `active_handles` + 孤立过期 `baseline_snapshot`”毒丸文件时，
/// `restore_all()` 必须零副作用直接清除该过期文件（绝不触碰宿主机显示），`create_or_activate()` 也不得复用该过期基线。
#[test]
fn virtual_display_purges_orphaned_baseline_without_touching_host_display() -> TestResult {
    let dir = tempfile::tempdir()?;
    let state_path = virtual_display_state_path(dir.path());

    let stale_json = r#"{
  "schema_version": 1,
  "active_handles": [],
  "baseline_snapshot": {
    "entries": [
      {
        "device_name": "\\\\.\\DISPLAY10",
        "device_string": "GameViewer Virtual Display Adapter",
        "device_id": "Root\\GameViewerIddDriver",
        "active": true,
        "primary": true,
        "position_x": 0,
        "position_y": 0,
        "width": 3840,
        "height": 2160,
        "refresh_hz": 144,
        "bits_per_pel": 32,
        "detected_virtual_driver": "GameViewerVdd"
      }
    ]
  }
}"#;
    std::fs::write(&state_path, stale_json)?;

    // 1. 启动/退出触发回收：不得回放孤立过期快照，并立即删除毒丸文件。
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend_and_state_file(
        Arc::clone(&backend) as Arc<dyn VirtualDisplayDriverBackend>,
        state_path.clone(),
    );
    port.reclaim_ephemeral_and_privacy()?;
    assert!(
        !state_path.exists(),
        "孤立无句柄的过期状态文件必须在回收后立即删除"
    );
    assert!(
        backend
            .restored_snapshots
            .lock()
            .map_err(|_| "mock lock poisoned")?
            .is_empty(),
        "无托管虚拟屏句柄时严禁调用 restore_topology_snapshot 覆写用户桌面"
    );

    // 2. 若在激活新虚拟屏前磁盘存在孤立过期状态文件，不得将其合并为新会话基线，必须采集实时物理基线。
    std::fs::write(&state_path, stale_json)?;
    let _handle = port.create_display(
        VirtualDisplaySpec {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            make_primary: false,
            ..Default::default()
        },
        VirtualDisplayLifetime::SessionEphemeral,
    )?;
    let saved = port
        .saved_baseline_snapshot()?
        .ok_or("激活后应保存实时物理基线")?;
    assert_eq!(
        saved,
        MockTopologyDriverBackend::sample_physical_snapshot(),
        "绝不能把孤立旧快照污染为新会话的物理基线"
    );
    Ok(())
}

/// 验证当拓扑快照还原失败但全部 `active_handles` 均已回收时，本次向上报错不吞错，
/// 同时强制清空 `baseline_snapshot` 并删除磁盘文件，杜绝每次启停反复触发死循环。
#[test]
fn virtual_display_restore_all_clears_baseline_after_handles_drained_on_topology_error()
-> TestResult {
    let dir = tempfile::tempdir()?;
    let ledger_path = virtual_display_ledger_path(dir.path());
    let backend = Arc::new(MockTopologyDriverBackend {
        fail_on_restore_topology: true,
        ..Default::default()
    });
    let port = SystemVirtualDisplayPort::with_backend_and_ledger_file(
        Arc::clone(&backend) as Arc<dyn VirtualDisplayDriverBackend>,
        ledger_path.clone(),
    );

    let _h1 = port.create_display(
        VirtualDisplaySpec {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            make_primary: true,
            ..Default::default()
        },
        VirtualDisplayLifetime::SessionEphemeral,
    )?;
    assert!(ledger_path.exists());

    // 首次回收：拓扑还原报错但句柄销毁成功 -> 向上报错，同时清除基线与状态文件。
    let err = port
        .reclaim_ephemeral_and_privacy()
        .err()
        .ok_or("拓扑还原失败时本次调用必须向上暴露错误")?;
    assert!(matches!(err, AppError::Media(_)));
    assert!(port.active_handles()?.is_empty());
    assert!(port.saved_baseline_snapshot()?.is_none());
    assert!(
        !ledger_path.exists(),
        "所有句柄清空后必须删除持久化文件，禁止残留空句柄+过期快照形成死循环"
    );

    // 二次回收：严格幂等零操作，不再反复调用拓扑还原。
    port.reclaim_ephemeral_and_privacy()?;
    assert_eq!(
        backend
            .restored_snapshots
            .lock()
            .map_err(|_| "mock lock poisoned")?
            .len(),
        1
    );
    Ok(())
}

/// 根因回归：卸载驱动后磁盘即使残留 `vdd_settings.xml`，只要在线管道与 PnP 接口均离线且无可用虚拟显示适配器，
/// `evaluate_virtual_display_capability` 必须返回 `false`（杜绝能力误报）；一旦 SudoVDA 或 MttVDD 真实在线则返回 `true`。
#[test]
fn virtual_display_capability_never_false_positives_on_stale_xml_without_online_interface()
-> TestResult {
    let dir = tempfile::tempdir()?;
    let stale_xml = dir.path().join("vdd_settings.xml");
    std::fs::write(
        &stale_xml,
        "<vdd_settings><monitors><count>1</count></monitors></vdd_settings>",
    )?;
    assert!(stale_xml.exists());

    let physical_only = vec![DisplayAdapterInfo {
        device_name: "\\\\.\\DISPLAY1".to_owned(),
        device_string: "NVIDIA GeForce RTX 5080".to_owned(),
        device_id: "PCI\\VEN_10DE".to_owned(),
        active: true,
        primary: true,
        mirroring_driver: false,
        detected_virtual_driver: None,
    }];

    // 无任何在线管道/PnP 接口且仅有物理显卡时，必须判定为 false
    let offline = OnlineIddInterfaces::default();
    assert!(!offline.has_any_connectable());
    assert!(!evaluate_virtual_display_capability(
        offline,
        &physical_only,
        |adapter| adapter.active
    ));

    // SudoVDA PnP 设备接口单独在线（尚未接入 SudoVDA IOCTL 插屏握手）时绝不能误报可握手或可用
    let sudo_online = OnlineIddInterfaces {
        sudo_vda_online: true,
        ..Default::default()
    };
    assert!(!sudo_online.has_any_connectable());
    assert_eq!(sudo_online.primary_driver_label(), None);
    assert!(!evaluate_virtual_display_capability(
        sudo_online,
        &physical_only,
        |adapter| adapter.active
    ));

    // SudoVDA 已作为可用 GDI 显示适配器挂载时，由 rank_usable_virtual_adapters 承接并判定为 true
    let with_mounted_sudo = vec![
        physical_only[0].clone(),
        DisplayAdapterInfo {
            device_name: "\\\\.\\DISPLAY2".to_owned(),
            device_string: "SudoVDA Virtual Display Adapter".to_owned(),
            device_id: "ROOT\\SUDOVDA\\0000".to_owned(),
            active: true,
            primary: false,
            mirroring_driver: false,
            detected_virtual_driver: Some(VirtualDisplayDriverKind::SudoVda),
        },
    ];
    assert!(evaluate_virtual_display_capability(
        sudo_online,
        &with_mounted_sudo,
        |adapter| adapter.active
    ));

    // MttVDD 管道触发 ERROR_ACCESS_DENIED 且无其他可握手接口时，绝不能误报可握手或可用
    let mtt_denied = OnlineIddInterfaces {
        mtt_vdd_pipe_online: true,
        mtt_vdd_pipe_access_denied: true,
        ..Default::default()
    };
    assert!(!mtt_denied.has_any_connectable());
    assert_eq!(mtt_denied.primary_driver_label(), None);
    assert!(!evaluate_virtual_display_capability(
        mtt_denied,
        &physical_only,
        |adapter| adapter.active
    ));

    // MttVDD 管道被拒但存在在线 Parsec VDD 时，由 Parsec 承接并判定为可握手
    let mtt_denied_parsec_ok = OnlineIddInterfaces {
        mtt_vdd_pipe_online: true,
        mtt_vdd_pipe_access_denied: true,
        parsec_vdd_online: true,
        ..Default::default()
    };
    assert!(mtt_denied_parsec_ok.has_any_connectable());
    assert_eq!(
        mtt_denied_parsec_ok.primary_driver_label(),
        Some("Parsec Virtual Display Adapter")
    );
    assert!(evaluate_virtual_display_capability(
        mtt_denied_parsec_ok,
        &physical_only,
        |adapter| adapter.active
    ));

    // MttVDD 真实命名管道在线且未被拒绝访问时应判定为 true
    let mtt_online = OnlineIddInterfaces {
        mtt_vdd_pipe_online: true,
        ..Default::default()
    };
    assert!(mtt_online.has_any_connectable());
    assert_eq!(
        mtt_online.primary_driver_label(),
        Some("Virtual Display Driver (MttVDD)")
    );
    assert!(evaluate_virtual_display_capability(
        mtt_online,
        &physical_only,
        |adapter| adapter.active
    ));

    // 当 MttVDD 因 count == 0 处于 PnP 禁用态（命名管道离线但 mtt_vdd_pnp_installed == true）时，
    // 仍必须识别驱动已就绪且可唤醒重新建屏
    let mtt_pnp_disabled = OnlineIddInterfaces {
        mtt_vdd_pnp_installed: true,
        ..Default::default()
    };
    assert!(mtt_pnp_disabled.has_any_connectable());
    assert_eq!(
        mtt_pnp_disabled.primary_driver_label(),
        Some("Virtual Display Driver (MttVDD)")
    );
    assert!(evaluate_virtual_display_capability(
        mtt_pnp_disabled,
        &physical_only,
        |adapter| adapter.active
    ));
    Ok(())
}

/// 孤儿清理不能替代会话释放，即使请求中的编号已变化，两个引用与延迟回收能力也必须保留。
#[test]
fn untracked_detach_preserves_active_headless_sessions() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend {
        headless: true,
        ..Default::default()
    });
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());
    let handle = port
        .acquire_headless_session(1920, 1080, 60)?
        .ok_or("未创建无头屏")?;
    assert_eq!(
        port.acquire_headless_session(1920, 1080, 60)?,
        Some(handle.clone())
    );
    let result = port.remove_display(
        &VirtualDisplayTarget::by_id_and_device(99, Some(r"\\.\display2".to_owned())),
        false,
    );
    assert_eq!(port.headless_session_ref_count()?, 2);
    assert_eq!(port.active_handles()?, vec![handle]);
    assert!(matches!(result, Err(AppError::InvalidState(_))));
    assert!(backend.destroyed.lock().unwrap().is_empty());
    assert!(backend.restored_snapshots.lock().unwrap().is_empty());
    assert_eq!(port.release_headless_session()?, None);
    let epoch = port.release_headless_session()?.ok_or("未生成回收令牌")?;
    assert!(port.reclaim_headless_if_idle(epoch, 0)?);
    assert!(port.active_handles()?.is_empty());
    Ok(())
}

/// 显式挂载不得覆盖无头屏的所有权，否则后续按名卸载会误以为该槽属于用户。
#[test]
fn occupied_headless_slot_cannot_be_reassigned() -> TestResult {
    use nndesk_infrastructure::VirtualDisplayMountMode;

    let backend = Arc::new(MockTopologyDriverBackend {
        headless: true,
        ..Default::default()
    });
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());
    let handle = port
        .acquire_headless_session(1920, 1080, 60)?
        .ok_or("无头主屏未创建")?;
    let spec = VirtualDisplaySpec::extend(0, 1920, 1080, 60);
    let result = port.attach_slot(0, spec, VirtualDisplayMountMode::Extended);
    assert_eq!(*backend.next_id.lock().unwrap(), 1);
    assert!(matches!(result, Err(AppError::Conflict(_))));
    assert_eq!(port.active_handles()?, vec![handle]);
    assert_eq!(port.headless_session_ref_count()?, 1);
    assert!(
        port.remove_display(
            &VirtualDisplayTarget::by_id_and_device(1, Some(r"\\.\DISPLAY2".to_owned())),
            false,
        )
        .is_err()
    );
    Ok(())
}

/// 克隆端口并发指定相同槽位时只允许一次驱动挂载，释放后该槽可再次申请。
#[test]
fn cloned_ports_share_slot_ownership_during_mount() -> TestResult {
    use nndesk_infrastructure::VirtualDisplayMountMode;

    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let spec = VirtualDisplaySpec::extend(0, 1920, 1080, 60);
    let workers = [port.clone(), port.clone()].map(|worker| {
        let start = barrier.clone();
        std::thread::spawn(move || {
            start.wait();
            worker.attach_slot(0, spec, VirtualDisplayMountMode::Extended)
        })
    });
    let results = workers.map(|worker| worker.join().expect("挂载线程异常退出"));
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert!(
        results
            .iter()
            .any(|result| matches!(result, Err(AppError::Conflict(_))))
    );
    assert_eq!(*backend.next_id.lock().unwrap(), 1);
    port.detach_slot(0)?;
    port.attach_slot(0, spec, VirtualDisplayMountMode::Extended)?;
    assert_eq!(*backend.next_id.lock().unwrap(), 2);
    Ok(())
}

/// 防窥既可专用也可借用满槽时的手动屏，保护仅限接管目标，退出后手动屏仍可正常卸载。
#[test]
fn untracked_detach_preserves_dedicated_and_reused_privacy_displays() -> TestResult {
    for manual_count in [0, 3] {
        let backend = Arc::new(MockTopologyDriverBackend::default());
        let port = SystemVirtualDisplayPort::with_backend(backend.clone());
        for slot in 0..manual_count {
            port.create_display(
                VirtualDisplaySpec::extend(slot, 1920, 1080, 60),
                VirtualDisplayLifetime::SessionEphemeral,
            )?;
        }
        let handle = port.acquire_privacy_takeover(1920, 1080, 60)?;
        let device = handle.device_name().ok_or("无防窥设备名")?;
        assert!(matches!(
            port.remove_display(
                &VirtualDisplayTarget::by_id_and_device(99, Some(device.to_owned())),
                false
            ),
            Err(AppError::InvalidState(_))
        ));
        assert_eq!(port.privacy_takeover_ref_count()?, 1);
        assert!(port.active_handles()?.contains(&handle));
        assert!(backend.destroyed.lock().unwrap().is_empty());
        if manual_count > 0 {
            port.remove_display(
                &VirtualDisplayTarget::by_id_and_device(99, Some(r"\\.\DISPLAY3".to_owned())),
                false,
            )?;
        }
        port.release_privacy_takeover()?;
        if manual_count > 0 {
            port.remove_display(
                &VirtualDisplayTarget::by_id_and_device(99, Some(device.to_owned())),
                false,
            )?;
        }
        assert!(!port.active_handles()?.contains(&handle));
    }
    Ok(())
}

/// 已持有原句柄的会话也必须尊重后续防窥借用，退出接管后同一请求应能重试成功。
#[test]
fn tracked_detach_respects_privacy_borrow_until_release() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());
    for slot in 0..3 {
        port.create_display(
            VirtualDisplaySpec::extend(slot, 1920, 1080, 60),
            VirtualDisplayLifetime::SessionEphemeral,
        )?;
    }
    let borrowed = port.acquire_privacy_takeover(1920, 1080, 60)?;
    assert!(matches!(
        port.remove_display(&VirtualDisplayTarget::from_handle(&borrowed), false),
        Err(AppError::InvalidState(_))
    ));
    assert!(backend.destroyed.lock().unwrap().is_empty());
    assert!(port.active_handles()?.contains(&borrowed));
    port.release_privacy_takeover()?;
    port.remove_display(&VirtualDisplayTarget::from_handle(&borrowed), false)?;
    assert!(!port.active_handles()?.contains(&borrowed));
    Ok(())
}

/// 两个卸载入口必须对同名物理屏、合成名和没有受管句柄的 CG 设备作出一致的保留决定。
#[test]
fn untracked_detach_rejects_ambiguous_device_identity() {
    let backend = Arc::new(MockTopologyDriverBackend {
        virtual_display2_active: true,
        virtual_device_name: Some("cgdisplay:virtual:65537"),
        ..Default::default()
    });
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());
    for device in [r"\\.\DISPLAY1", "unknown", "cgdisplay:virtual:65537"] {
        assert!(matches!(
            port.remove_display(
                &VirtualDisplayTarget::by_id_and_device(1, Some(device.to_owned())),
                false
            ),
            Err(AppError::InvalidState(_))
        ));
    }
    assert!(backend.destroyed.lock().unwrap().is_empty());
}

/// 令牌失配时，同名在线、设备身份不明和编号复用都不能触发清账，原句柄必须可重试。
#[test]
fn unmatched_token_requires_confirmed_offline_device() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend {
        virtual_display2_active: true,
        ..Default::default()
    });
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());
    let active = port.create_display(
        VirtualDisplaySpec::extend(0, 1920, 1080, 60),
        VirtualDisplayLifetime::SessionEphemeral,
    )?;
    for token in [
        r"slot=1;device=\\.\display2",
        r"device=\\.\DISPLAY3",
        r"device=\\.\DISPLAY1",
        "device=NNDesk Virtual Display #1",
        "slot=0",
        "",
    ] {
        let target = VirtualDisplayTarget {
            display_id: Some(active.display_id),
            device_name: VirtualDisplayHandle::new(active.display_id, token)
                .device_name()
                .map(str::to_owned),
            token: Some(token.to_owned()),
        };
        assert!(
            matches!(
                port.remove_display(&target, false),
                Err(AppError::InvalidState(_))
            ),
            "{token:?}"
        );
    }
    assert_eq!(port.active_handles()?, vec![active.clone()]);
    assert!(backend.destroyed.lock().unwrap().is_empty());
    assert!(backend.restored_snapshots.lock().unwrap().is_empty());
    port.remove_display(&VirtualDisplayTarget::from_handle(&active), false)?;
    assert!(port.active_handles()?.is_empty());
    Ok(())
}

/// 同一 CG 设备号的长短名称必须互认，枚举失败也不能像明确停用的适配器一样清账。
#[test]
fn unmatched_token_distinguishes_platform_alias_and_probe_failure_from_offline() {
    let mac = SystemVirtualDisplayPort::with_backend(Arc::new(MockTopologyDriverBackend {
        virtual_display2_active: true,
        virtual_device_name: Some("cgdisplay:virtual:65537"),
        ..Default::default()
    }));
    let alias = VirtualDisplayHandle::new(1, "slot=0;device=cgdisplay:65537");
    assert!(matches!(
        mac.remove_display(&VirtualDisplayTarget::from_handle(&alias), false),
        Err(AppError::InvalidState(_))
    ));

    let handle = VirtualDisplayHandle::new(1, r"slot=0;device=\\.\DISPLAY2");
    let unavailable = SystemVirtualDisplayPort::with_backend(Arc::new(MockTopologyDriverBackend {
        fail_on_enumerate: true,
        ..Default::default()
    }));
    assert!(matches!(
        unavailable.remove_display(&VirtualDisplayTarget::from_handle(&handle), false),
        Err(AppError::InvalidState(_))
    ));
    let offline =
        SystemVirtualDisplayPort::with_backend(Arc::new(MockTopologyDriverBackend::default()));
    assert!(matches!(
        offline.remove_display(&VirtualDisplayTarget::from_handle(&handle), false),
        Err(AppError::NotFound(_))
    ));
}

/// 回归锁死 `SystemVirtualDisplayPort` 严格按稳定 `token` 匹配卸载：
/// 1. 当活跃列表里 A 的旧 ID 为 1、B 重编号后也变成 1 时，按 B 的 token 卸载只销毁 B，A 必须完好保留；
/// 2. 携带有效但不存在的 token 即使 display_id 与 A 相同，也必须返回 `NotFound`，绝不误拆 A。
#[test]
fn system_virtual_display_port_matches_rebound_handle_by_token() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());

    let handle_a = port.create_display(
        VirtualDisplaySpec::extend(0, 1920, 1080, 60),
        VirtualDisplayLifetime::SessionEphemeral,
    )?;
    let handle_b = port.create_display(
        VirtualDisplaySpec::extend(1, 2560, 1440, 60),
        VirtualDisplayLifetime::SessionEphemeral,
    )?;
    assert_ne!(handle_a.token, handle_b.token);

    // 模拟 B 重编号后与 A 的旧 display_id 冲突（均等于 handle_a.display_id）
    let mut rebound_b = handle_b.clone();
    rebound_b.display_id = handle_a.display_id;

    // 携带不存在的有效 token 即使 display_id 撞上 A，也绝不能回退到数字 ID 误拆 A
    let unknown_same_id = VirtualDisplayHandle::with_slot_mode(
        handle_a.display_id,
        0,
        handle_a.mode,
        "slot=0;device=\\\\.\\DISPLAY999",
    );
    assert!(matches!(
        port.remove_display(&VirtualDisplayTarget::from_handle(&unknown_same_id), false),
        Err(AppError::NotFound(_))
    ));
    assert_eq!(port.active_handles()?.len(), 2);

    // 按 B 的稳定 token 卸载：必须只销毁 B，A 依然保留在 active_handles 中
    port.remove_display(&VirtualDisplayTarget::from_handle(&rebound_b), false)?;
    assert_eq!(port.active_handles()?, vec![handle_a.clone()]);
    let destroyed = backend
        .destroyed
        .lock()
        .map_err(|_| "mock lock poisoned")?
        .clone();
    assert_eq!(destroyed, vec![handle_b.display_id]);
    Ok(())
}

/// 回归锁死 `SystemVirtualDisplayPort::remove_display` 按设备名卸载孤儿与受管屏的安全约束：
/// 1. 在线孤儿虚拟屏（`\\.\DISPLAY3`）按设备名精确卸载成功；
/// 2. 合成名或离线/不存在设备名必须返回 `InvalidState` / `NotFound`，绝不报「假成功」；
/// 3. 设备名未命中活跃句柄时绝不回退到可能复用的数字 `display_id` 误拆其他活跃句柄。
#[test]
fn system_virtual_display_port_detaches_untracked_virtual_display_by_device_name() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend {
        virtual_display2_active: true,
        ..Default::default()
    });
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());

    // 先创建一个已受管句柄（display_id = 1, \\.\DISPLAY2），确保不同设备名但同 ID=1 绝不会误拆它
    let active_handle = port.create_display(
        VirtualDisplaySpec::extend(0, 1920, 1080, 60),
        VirtualDisplayLifetime::SessionEphemeral,
    )?;

    // 合成名（含空白字符）无法核实底层设备身份，即使 display_id 撞上 active_handle 也必须返回 InvalidState，绝不假成功、绝不误拆
    assert!(matches!(
        port.remove_display(
            &VirtualDisplayTarget::by_id_and_device(
                active_handle.display_id,
                Some("NNDesk Virtual Display #1".to_owned()),
            ),
            false,
        ),
        Err(AppError::InvalidState(_))
    ));
    // 合法设备名但已不在适配器列表中：已确认离线，返回 NotFound
    assert!(matches!(
        port.remove_display(
            &VirtualDisplayTarget::by_id_and_device(
                active_handle.display_id,
                Some("\\\\.\\DISPLAY9".to_owned()),
            ),
            false,
        ),
        Err(AppError::NotFound(_))
    ));
    assert_eq!(port.active_handles()?.len(), 1);

    // 真实在线外部虚拟屏 \\.\DISPLAY3（即使传入与 active_handle 相同的 display_id）仅卸载 \\.\DISPLAY3，绝不误删 active_handle（\\.\DISPLAY2）
    port.remove_display(
        &VirtualDisplayTarget::by_id_and_device(
            active_handle.display_id,
            Some("\\\\.\\DISPLAY3".to_owned()),
        ),
        false,
    )?;
    assert_eq!(port.active_handles()?.len(), 1);

    // 按 \\.\DISPLAY2 卸载时精确命中并移除 active_handle
    port.remove_display(
        &VirtualDisplayTarget::by_id_and_device(99, Some("\\\\.\\DISPLAY2".to_owned())),
        false,
    )?;
    assert!(port.active_handles()?.is_empty());
    Ok(())
}

/// 回归锁死 `create_display` 在旧版 v1 `virtual_display_state.json` 仍残留 `active_idd_slots[slot=0]` 时自动迁移并顺延到槽位 1。
#[test]
fn create_or_activate_skips_slot_occupied_only_in_persisted_idd_slots() -> TestResult {
    let dir = std::env::temp_dir().join(format!(
        "nndesk-vdd-slot0-idd-only-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir)?;
    let state_path = dir.join("virtual_display_state.json");
    let seeded = serde_json::json!({
        "schema_version": 1,
        "active_handles": [],
        "active_idd_slots": [
            {
                "slot": 0,
                "protocol": "MttVdd",
                "driver_index": 0,
                "device_name": "\\\\.\\DISPLAY2",
                "mode": "HeadlessPrimary"
            }
        ]
    });
    std::fs::write(&state_path, serde_json::to_vec(&seeded)?)?;

    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend_and_state_file(backend, state_path.clone());
    let attached = port.create_display(
        VirtualDisplaySpec::extend(0, 1920, 1080, 60),
        VirtualDisplayLifetime::SessionEphemeral,
    )?;
    assert_eq!(
        attached.slot, 1,
        "槽位 0 被持久化 active_idd_slots 占用时必须顺延分配到槽位 1，绝不报 Conflict"
    );

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// 回归测试：精确匹配 MttVDD 硬件 ID，并校验 MttVDD PnP 重启多屏到达计数阈值判定。
#[test]
fn mtt_vdd_hardware_id_and_min_protocol_adapter_arrival_gate() {
    assert!(is_mtt_vdd_hardware_id("Root\\MttVDD"));
    assert!(is_mtt_vdd_hardware_id("  root\\mttvdd\0 "));
    assert!(is_mtt_vdd_hardware_id("MttVDD"));
    assert!(is_mtt_vdd_hardware_id("ROOT\\IDDSAMPLEDRIVER"));
    assert!(is_mtt_vdd_hardware_id("IddSampleDriver"));
    assert!(!is_mtt_vdd_hardware_id("ROOT\\PARSEC_VDD"));
    assert!(!is_mtt_vdd_hardware_id("PCI\\VEN_10DE&DEV_2684"));
    assert!(!is_mtt_vdd_hardware_id(""));

    let make_mtt = |name: &str| DisplayAdapterInfo {
        device_name: name.to_owned(),
        device_string: "Virtual Display Driver".to_owned(),
        device_id: "ROOT\\MTTVDD\\0000".to_owned(),
        active: true,
        primary: false,
        mirroring_driver: false,
        detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
    };

    let one_mtt = vec![make_mtt("\\\\.\\DISPLAY2")];
    let two_mtt = vec![make_mtt("\\\\.\\DISPLAY2"), make_mtt("\\\\.\\DISPLAY3")];

    assert!(!has_reached_min_protocol_adapters(
        &one_mtt,
        |a| a.active,
        Some("mtt_vdd"),
        Some(2),
    ));
    assert!(has_reached_min_protocol_adapters(
        &two_mtt,
        |a| a.active,
        Some("mtt_vdd"),
        Some(2),
    ));
    assert!(has_reached_min_protocol_adapters(
        &one_mtt,
        |a| a.active,
        Some("mtt_vdd"),
        Some(1),
    ));
    assert!(has_reached_min_protocol_adapters(
        &one_mtt,
        |a| a.active,
        Some("parsec_vdd"),
        None,
    ));
}

/// 回归锁死：实机 Ledger v2 中残留已离线的僵尸 `pending_idd_slots`（如旧驱动/重启/改名遗留的槽位 0..2）时，
/// 在 `observe_and_sync` / `create_display` 阶段必须按 OS 真值清理离线僵尸槽位，
/// 彻底杜绝分配出 `slot = 3` 触发 `virtual_display.slot` 超限拒绝。
#[test]
fn os_reconcile_prunes_stale_zombie_pending_idd_slots_before_allocating_new_display() -> TestResult
{
    let dir = std::env::temp_dir().join(format!(
        "nndesk-vdd-prune-zombie-idd-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir)?;
    let ledger_path = virtual_display_ledger_path(&dir);
    let seeded = serde_json::json!({
        "schema_version": 2,
        "resident_config": { "enabled": false, "count": 1, "width": 1920, "height": 1080, "refresh_hz": 60 },
        "managed_displays": [],
        "pending_idd_slots": [
            { "slot": 0, "protocol": "MttVdd", "driver_index": 0, "device_name": "\\\\.\\DISPLAY3", "mode": "Extended" },
            { "slot": 1, "protocol": "MttVdd", "driver_index": 1, "device_name": "\\\\.\\DISPLAY4", "mode": "Extended" },
            { "slot": 2, "protocol": "MttVdd", "driver_index": 2, "device_name": "\\\\.\\DISPLAY5", "mode": "Extended" }
        ]
    });
    std::fs::write(&ledger_path, serde_json::to_vec(&seeded)?)?;

    // 系统当前无任何在线虚拟屏（DISPLAY3..5 均已离线），3 个僵尸槽位全部被清理并分配空闲 slot 0。
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port =
        SystemVirtualDisplayPort::with_os_backend_and_state_file(backend, ledger_path.clone());
    let created = port.create_display(
        VirtualDisplaySpec::extend(0, 1920, 1080, 60),
        VirtualDisplayLifetime::SessionEphemeral,
    )?;
    assert_eq!(
        created.slot, 0,
        "清理 3 个离线僵尸 pending_idd_slots 后必须回收并分配空闲槽位 0，而非误触 slot = 3 超限"
    );

    let disk_after: serde_json::Value = serde_json::from_slice(&std::fs::read(&ledger_path)?)?;
    let persisted_idds = disk_after
        .get("pending_idd_slots")
        .and_then(|v| v.as_array());
    assert!(
        persisted_idds.is_none_or(|arr| arr.is_empty()),
        "离线僵尸 pending_idd_slots 必须已在持久化账本中清理：{persisted_idds:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
