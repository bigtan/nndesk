//! Stage B 虚拟显示器驱动根因修复、Ledger v2 (`virtual_display_ledger.json`) 与统一协调器回归测试。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::{Arc, Mutex},
};

use nndesk_application::{
    AppError, DisplayDescriptor,
    ports::media::{
        VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec, VirtualDisplayTarget,
    },
};
use nndesk_domain::{
    ResidentDisplayConfig, VirtualDisplayControlModel, VirtualDisplayDriverKind,
    VirtualDisplayLifetime,
};
use nndesk_infrastructure::{
    DisplayAdapterInfo, DisplayTopologyEntry, DisplayTopologySnapshot, HardwareEncodeGpuBinding,
    IddDriverController, IddDriverTransport, InfraError, MacVirtualDisplayBackend,
    MttObservedState, MttVddOpError, SystemVirtualDisplayPort, VirtualDisplayDiagKind,
    VirtualDisplayDiagnostic, VirtualDisplayDriverBackend, VirtualDisplayMountMode,
    build_mtt_pipe_commands, encode_amyuni_plug_packet, parse_cg_display_id,
    pick_plugged_virtual_adapter, rank_usable_virtual_adapters_with_preference,
    render_mtt_vdd_settings_xml, virtual_display_ledger_path, virtual_display_state_path,
};

type TestResult = Result<(), Box<dyn Error>>;
type LiveVirtualRecord = (String, u32, u32, u16, VirtualDisplayDriverKind);
type MttCallRecord = (u8, Option<(u32, u32, u16)>, Vec<(u32, u32, u16)>);

/// 模拟完整支持物理屏、预存在虚拟屏、哑显示器分辨率与物理熄屏/复原记录的后端。
#[derive(Default)]
struct ReconcilerMockBackend {
    next_id: Mutex<u16>,
    physical_on: Mutex<bool>,
    physical_res: Mutex<(u32, u32)>,
    physical_supported_modes: Mutex<Vec<(u32, u32)>>,
    live_virtuals: Mutex<Vec<LiveVirtualRecord>>,
    destroyed_devices: Mutex<Vec<String>>,
    restore_calls: Mutex<Vec<Vec<String>>>,
    blank_calls: Mutex<Vec<(String, Vec<String>)>>,
}

impl ReconcilerMockBackend {
    fn with_physical(width: u32, height: u32, supported_modes: Vec<(u32, u32)>) -> Self {
        Self {
            physical_on: Mutex::new(true),
            physical_res: Mutex::new((width, height)),
            physical_supported_modes: Mutex::new(supported_modes),
            ..Default::default()
        }
    }

    fn seed_external_virtual(
        &self,
        dev: &str,
        w: u32,
        h: u32,
        hz: u16,
        kind: VirtualDisplayDriverKind,
    ) {
        self.live_virtuals
            .lock()
            .unwrap()
            .push((dev.to_owned(), w, h, hz, kind));
    }
}

impl VirtualDisplayDriverBackend for ReconcilerMockBackend {
    fn control_model(&self) -> VirtualDisplayControlModel {
        VirtualDisplayControlModel::CountBasedPool
    }

    fn supported_resolutions(&self, device_name: &str) -> Vec<(u32, u32)> {
        if device_name.eq_ignore_ascii_case(r"\\.\DISPLAY1") {
            self.physical_supported_modes.lock().unwrap().clone()
        } else {
            vec![(1920, 1080), (2560, 1440)]
        }
    }

    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        let mut out = Vec::new();
        let (pw, ph) = *self.physical_res.lock().unwrap();
        let phys_on = *self.physical_on.lock().unwrap();
        if pw > 0 && ph > 0 {
            out.push(DisplayAdapterInfo {
                device_name: r"\\.\DISPLAY1".to_owned(),
                device_string: "NVIDIA GeForce RTX 5080".to_owned(),
                device_id: r"PCI\VEN_10DE".to_owned(),
                active: phys_on,
                primary: phys_on,
                mirroring_driver: false,
                detected_virtual_driver: None,
            });
        }
        for (dev, _, _, _, kind) in self.live_virtuals.lock().unwrap().iter() {
            out.push(DisplayAdapterInfo {
                device_name: dev.clone(),
                device_string: kind.display_name().to_owned(),
                device_id: r"ROOT\MTTVDD\0000".to_owned(),
                active: true,
                primary: false,
                mirroring_driver: false,
                detected_virtual_driver: Some(*kind),
            });
        }
        Ok(out)
    }

    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        let mut entries = Vec::new();
        let phys_on = *self.physical_on.lock().unwrap();
        let (pw, ph) = *self.physical_res.lock().unwrap();
        if pw > 0 && ph > 0 {
            entries.push(DisplayTopologyEntry {
                device_name: r"\\.\DISPLAY1".to_owned(),
                device_string: "NVIDIA GeForce RTX 5080".to_owned(),
                device_id: r"PCI\VEN_10DE".to_owned(),
                active: phys_on,
                primary: phys_on,
                position_x: 0,
                position_y: 0,
                width: if phys_on { pw } else { 0 },
                height: if phys_on { ph } else { 0 },
                refresh_hz: 60,
                bits_per_pel: 32,
                detected_virtual_driver: None,
            });
        }
        for (i, (dev, w, h, hz, kind)) in self.live_virtuals.lock().unwrap().iter().enumerate() {
            entries.push(DisplayTopologyEntry {
                device_name: dev.clone(),
                device_string: kind.display_name().to_owned(),
                device_id: r"ROOT\MTTVDD\0000".to_owned(),
                active: true,
                primary: !phys_on && i == 0,
                position_x: (i as i32 + 1) * 1920,
                position_y: 0,
                width: *w,
                height: *h,
                refresh_hz: *hz,
                bits_per_pel: 32,
                detected_virtual_driver: Some(*kind),
            });
        }
        Ok(DisplayTopologySnapshot { entries })
    }

    fn blank_physical_displays_for_privacy(
        &self,
        primary_virtual_device: &str,
        _virtual_width: u32,
        preserved_virtual_devices: &[String],
    ) -> Result<(), InfraError> {
        *self.physical_on.lock().unwrap() = false;
        self.blank_calls.lock().unwrap().push((
            primary_virtual_device.to_owned(),
            preserved_virtual_devices.to_vec(),
        ));
        Ok(())
    }

    fn restore_topology_preserving_virtuals(
        &self,
        _snapshot: &DisplayTopologySnapshot,
        _ccd_snapshot: Option<&nndesk_infrastructure::CcdActiveTopologySnapshot>,
        preserved_virtual_devices: &[String],
    ) -> Result<(), InfraError> {
        *self.physical_on.lock().unwrap() = true;
        self.restore_calls
            .lock()
            .unwrap()
            .push(preserved_virtual_devices.to_vec());
        Ok(())
    }

    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        let mut id_g = self.next_id.lock().unwrap();
        *id_g += 1;
        let id = *id_g;
        let dev = format!(r"\\.\DISPLAY{}", id + 9);
        self.live_virtuals.lock().unwrap().push((
            dev.clone(),
            spec.width,
            spec.height,
            spec.refresh_hz,
            VirtualDisplayDriverKind::IddSampleOrMttVdd,
        ));
        Ok(VirtualDisplayHandle::with_slot_mode(
            id,
            spec.slot,
            spec.mode,
            format!("slot={};device={dev}", spec.slot),
        ))
    }

    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        if let Some(dev) = handle.device_name() {
            self.destroyed_devices.lock().unwrap().push(dev.to_owned());
            self.live_virtuals
                .lock()
                .unwrap()
                .retain(|(d, _, _, _, _)| !d.eq_ignore_ascii_case(dev));
        }
        Ok(())
    }
}

/// 1. 验证 Ledger v2 持久化、常驻屏跨 `reclaim_ephemeral_and_privacy` / `startup_self_heal` 完整保留、
///    `allow_resident` 权限保护、`promote_ephemeral_to_resident` 与 `purge_all_including_resident`（不误拆 External）。
#[test]
fn ledger_v2_preserves_resident_across_reclaim_and_startup_self_heal() -> TestResult {
    let dir = tempfile::tempdir()?;
    let ledger_path = virtual_display_ledger_path(dir.path());
    let backend = Arc::new(ReconcilerMockBackend::with_physical(
        2560,
        1440,
        vec![(2560, 1440)],
    ));
    backend.seed_external_virtual(
        r"\\.\DISPLAY50",
        1920,
        1080,
        60,
        VirtualDisplayDriverKind::GameViewerVdd,
    );

    let port = SystemVirtualDisplayPort::with_backend_and_ledger_file(
        backend.clone(),
        ledger_path.clone(),
    );

    // 1. 配置常驻虚拟屏并验证自动协调创建 1 块 Resident
    let cfg = ResidentDisplayConfig {
        enabled: true,
        count: 1,
        width: 1920,
        height: 1080,
        refresh_hz: 60,
    };
    port.set_resident_config(cfg)?;
    assert_eq!(port.resident_config(), cfg);
    assert!(ledger_path.exists());
    let disk: serde_json::Value = serde_json::from_slice(&std::fs::read(&ledger_path)?)?;
    assert_eq!(disk["schema_version"].as_u64(), Some(2));

    // 2. 创建 1 块 SessionEphemeral 并开启 PrivacyOverlay 真熄屏
    let eph = port.create_display(
        VirtualDisplaySpec::extend(1, 2560, 1440, 120),
        VirtualDisplayLifetime::SessionEphemeral,
    )?;
    let priv_h = port.acquire_privacy_takeover(1920, 1080, 60)?;
    assert!(!*backend.physical_on.lock().unwrap());

    // 3. 常规 remove_display(allow_resident=false) 必须以 PermissionDenied 拒绝删除 Resident
    let res_handle = port
        .managed_displays()?
        .into_iter()
        .find(|d| d.lifetime == VirtualDisplayLifetime::Resident)
        .ok_or("missing resident")?
        .to_handle();
    assert!(matches!(
        port.remove_display(&VirtualDisplayTarget::from_handle(&res_handle), false),
        Err(AppError::PermissionDenied(_))
    ));

    // 4. reclaim_ephemeral_and_privacy 必须点亮物理屏（保留 Resident 与 External）并仅回收 Ephemeral + PrivacyOverlay
    port.reclaim_ephemeral_and_privacy()?;
    assert!(*backend.physical_on.lock().unwrap());
    let destroyed = backend.destroyed_devices.lock().unwrap().clone();
    assert!(destroyed.contains(&eph.device_name().unwrap().to_owned()));
    assert!(destroyed.contains(&priv_h.device_name().unwrap().to_owned()));
    assert!(!destroyed.contains(&res_handle.device_name().unwrap().to_owned()));
    assert!(!destroyed.contains(&r"\\.\DISPLAY50".to_owned()));

    let remaining = port.managed_displays()?;
    assert!(
        remaining
            .iter()
            .any(|d| d.lifetime == VirtualDisplayLifetime::Resident)
    );
    assert!(
        remaining
            .iter()
            .any(|d| d.lifetime == VirtualDisplayLifetime::External)
    );
    let last_restore = backend
        .restore_calls
        .lock()
        .unwrap()
        .last()
        .cloned()
        .unwrap();
    assert!(
        last_restore
            .iter()
            .any(|d| d == res_handle.device_name().unwrap())
    );

    // 5. 冷重启新实例调用 startup_self_heal：保留/协调 Resident，清理遗留 v1 文件
    let v1_path = virtual_display_state_path(dir.path());
    std::fs::write(&v1_path, b"{\"schema_version\":1,\"active_handles\":[]}")?;
    let rebooted = SystemVirtualDisplayPort::with_backend_and_ledger_file(
        backend.clone(),
        ledger_path.clone(),
    );
    rebooted.startup_self_heal()?;
    assert!(!v1_path.exists());
    assert_eq!(rebooted.resident_config(), cfg);
    assert_eq!(
        rebooted
            .managed_displays()?
            .iter()
            .filter(|d| d.lifetime == VirtualDisplayLifetime::Resident)
            .count(),
        1
    );

    // 6. purge_all_including_resident 回收 Resident 但绝不销毁 External
    rebooted.purge_all_including_resident()?;
    assert!(rebooted.active_handles()?.is_empty());
    assert!(
        backend
            .live_virtuals
            .lock()
            .unwrap()
            .iter()
            .any(|(d, _, _, _, _)| d == r"\\.\DISPLAY50")
    );
    Ok(())
}

/// 2. 验证 `observe_and_sync()` 裁剪失踪屏、按 `resident_config` 收编既有虚拟屏、`External` 唯一活跃屏保护与 `annotate_displays()`。
#[test]
fn observe_and_sync_adopts_resident_or_marks_external_with_sole_display_guard() -> TestResult {
    // A. 未开启常驻时真正的第三方虚拟屏（GameViewerVdd）标记为 External，多屏时允许移除，唯一活跃屏时拒绝移除
    let headless_ext = Arc::new(ReconcilerMockBackend::with_physical(0, 0, vec![]));
    headless_ext.seed_external_virtual(
        r"\\.\DISPLAY2",
        1920,
        1080,
        60,
        VirtualDisplayDriverKind::GameViewerVdd,
    );
    let port_ext = SystemVirtualDisplayPort::with_backend(headless_ext.clone());
    port_ext.observe_and_sync()?;

    let mut descs = vec![DisplayDescriptor {
        id: 1,
        name: r"\\.\DISPLAY2".to_owned(),
        is_virtual: true,
        ..Default::default()
    }];
    port_ext.annotate_displays(&mut descs);
    assert_eq!(
        descs[0].virtual_lifetime,
        Some(VirtualDisplayLifetime::External)
    );
    assert!(!descs[0].removable); // 唯一活跃屏不可移除

    assert!(matches!(
        port_ext.remove_display(
            &VirtualDisplayTarget::by_id_and_device(1, Some(r"\\.\DISPLAY2".to_owned())),
            false,
        ),
        Err(AppError::InvalidState(_))
    ));

    // 加入第二块第三方屏后 External 可被移除；移除后若在 OS 消失，observe_and_sync 自动裁剪
    headless_ext.seed_external_virtual(
        r"\\.\DISPLAY3",
        1920,
        1080,
        60,
        VirtualDisplayDriverKind::GameViewerVdd,
    );
    port_ext.observe_and_sync()?;
    port_ext.remove_display(
        &VirtualDisplayTarget::by_id_and_device(2, Some(r"\\.\DISPLAY3".to_owned())),
        false,
    )?;
    assert_eq!(port_ext.managed_displays()?.len(), 1);

    // A2. 低分哑屏（1024x768）无头主机已有 MttVDD 屏且未开常驻：observe_and_sync 暂记 External，
    //     连入调用 ensure_headless_display 后原地收编为软件管理的 SessionEphemeral 而非保留 External 或重复插第 2 块屏
    let mtt_adopt_backend = Arc::new(ReconcilerMockBackend::with_physical(
        1024,
        768,
        vec![(1024, 768)],
    ));
    mtt_adopt_backend.seed_external_virtual(
        r"\\.\DISPLAY2",
        1920,
        1080,
        60,
        VirtualDisplayDriverKind::IddSampleOrMttVdd,
    );
    let mtt_port = SystemVirtualDisplayPort::with_backend(mtt_adopt_backend.clone());
    mtt_port.observe_and_sync()?;
    let mut mtt_descs = vec![
        DisplayDescriptor {
            id: 0,
            name: r"\\.\DISPLAY1".to_owned(),
            is_virtual: false,
            ..Default::default()
        },
        DisplayDescriptor {
            id: 1,
            name: r"\\.\DISPLAY2".to_owned(),
            is_virtual: true,
            ..Default::default()
        },
    ];
    mtt_port.annotate_displays(&mut mtt_descs);
    assert_eq!(
        mtt_descs[1].virtual_lifetime,
        Some(VirtualDisplayLifetime::External)
    );
    let adopted = mtt_port
        .ensure_headless_display(1920, 1080, 60)?
        .expect("低分哑屏场景应原地收编既有 MttVDD 屏");
    assert_eq!(adopted.device_name(), Some(r"\\.\DISPLAY2"));
    assert_eq!(mtt_adopt_backend.live_virtuals.lock().unwrap().len(), 1);
    mtt_port.annotate_displays(&mut mtt_descs);
    assert_eq!(
        mtt_descs[1].virtual_lifetime,
        Some(VirtualDisplayLifetime::SessionEphemeral)
    );
    assert!(mtt_descs[1].removable);

    // 模拟 OS 中 DISPLAY2 被外部拔掉
    headless_ext.live_virtuals.lock().unwrap().clear();
    port_ext.observe_and_sync()?;
    assert!(port_ext.managed_displays()?.is_empty());

    // B. 开启常驻时预存在虚拟屏被自动收编为 Resident
    let dir = tempfile::tempdir()?;
    let path = virtual_display_ledger_path(dir.path());
    let pre_res_backend = Arc::new(ReconcilerMockBackend::with_physical(
        1920,
        1080,
        vec![(1920, 1080)],
    ));
    let setup_port = SystemVirtualDisplayPort::with_backend_and_ledger_file(
        pre_res_backend.clone(),
        path.clone(),
    );
    setup_port.set_resident_config(ResidentDisplayConfig {
        enabled: true,
        count: 1,
        width: 1920,
        height: 1080,
        refresh_hz: 60,
    })?;
    drop(setup_port);

    // 重启后 OS 自带 1 块既有的 MttVDD 虚拟屏 \\.\DISPLAY8：startup_self_heal 应直接收编而非重复新建第 2 块
    let boot_backend = Arc::new(ReconcilerMockBackend::with_physical(
        1920,
        1080,
        vec![(1920, 1080)],
    ));
    boot_backend.seed_external_virtual(
        r"\\.\DISPLAY8",
        1920,
        1080,
        60,
        VirtualDisplayDriverKind::IddSampleOrMttVdd,
    );
    let boot_port =
        SystemVirtualDisplayPort::with_backend_and_ledger_file(boot_backend.clone(), path);
    boot_port.startup_self_heal()?;
    let list = boot_port.managed_displays()?;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].device_name, r"\\.\DISPLAY8");
    assert_eq!(list[0].lifetime, VirtualDisplayLifetime::Resident);
    Ok(())
}

/// 3. 验证 `ensure_headless_display()` 对正常物理屏、无头主机及低分哑显示器（<=1024x1024）的兜底逻辑，
///    以及 `promote_ephemeral_to_resident()` 晋升临时屏并回收 `PrivacyOverlay`。
#[test]
fn headless_dummy_fallback_and_promote_ephemeral_to_resident() -> TestResult {
    // 正常 1080p 物理屏 -> 返回 Ok(None)
    let normal = SystemVirtualDisplayPort::with_backend(Arc::new(
        ReconcilerMockBackend::with_physical(1920, 1080, vec![(1920, 1080)]),
    ));
    assert!(normal.ensure_headless_display(1920, 1080, 60)?.is_none());

    // 仅存在 800x600 哑显示器 -> 触发兜底创建高清虚拟屏
    let dummy = SystemVirtualDisplayPort::with_backend(Arc::new(
        ReconcilerMockBackend::with_physical(800, 600, vec![(800, 600), (1024, 768)]),
    ));
    let created = dummy.ensure_headless_display(2560, 1440, 60)?;
    assert!(created.is_some());
    assert!(dummy.ensure_headless_display(2560, 1440, 60)?.is_none());

    // promote_ephemeral_to_resident 晋升 SessionEphemeral 并回收 PrivacyOverlay
    let mix_backend = Arc::new(ReconcilerMockBackend::with_physical(
        1920,
        1080,
        vec![(1920, 1080)],
    ));
    let mix = SystemVirtualDisplayPort::with_backend(mix_backend.clone());
    let eph = mix.create_display(
        VirtualDisplaySpec::extend(0, 1920, 1080, 60),
        VirtualDisplayLifetime::SessionEphemeral,
    )?;
    let priv_h = mix.acquire_privacy_takeover(1920, 1080, 60)?;
    assert_eq!(mix.promote_ephemeral_to_resident()?, 1);
    assert!(*mix_backend.physical_on.lock().unwrap());
    let list = mix.managed_displays()?;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].token, eph.token);
    assert_eq!(list[0].lifetime, VirtualDisplayLifetime::Resident);
    assert!(!mix_backend.destroyed_devices.lock().unwrap().is_empty());
    assert!(
        mix_backend
            .destroyed_devices
            .lock()
            .unwrap()
            .contains(&priv_h.device_name().unwrap().to_owned())
    );
    Ok(())
}

/// 4. 验证 MttVDD OS 真值计数、`active_modes` XML 保留、单次 `RELOAD_DRIVER` 修复、Amyuni 4 字节报文与 macOS `cg_display_id` 销毁。
#[test]
fn driver_root_fixes_os_truth_mtt_count_xml_reload_amyuni_and_macos_cg_id() -> TestResult {
    struct CaptureTransport {
        mtt_calls: Mutex<Vec<MttCallRecord>>,
    }
    impl IddDriverTransport for CaptureTransport {
        fn probe_encode_gpu(&self) -> Option<HardwareEncodeGpuBinding> {
            None
        }
        fn mtt_set_display_count(
            &self,
            count: u8,
            _gpu: Option<&HardwareEncodeGpuBinding>,
            requested_mode: Option<(u32, u32, u16)>,
            active_modes: &[(u32, u32, u16)],
        ) -> Result<(), MttVddOpError> {
            self.mtt_calls
                .lock()
                .unwrap()
                .push((count, requested_mode, active_modes.to_vec()));
            Ok(())
        }
        fn parsec_add_display(&self) -> Result<u16, VirtualDisplayDiagnostic> {
            Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverNotInstalled,
                message: String::new(),
                user_action_hint: String::new(),
            })
        }
        fn parsec_remove_display(&self, _: u16) -> Result<(), VirtualDisplayDiagnostic> {
            Ok(())
        }
        fn parsec_ping_keepalive(&self) -> Result<(), VirtualDisplayDiagnostic> {
            Ok(())
        }
        fn amyuni_set_slot(&self, _: u8, _: bool) -> Result<(), VirtualDisplayDiagnostic> {
            Ok(())
        }
    }

    // MttVDD XML 永久将 1920×1080@60 置顶为首项，同时去重追加已有活跃屏模式与新请求模式（附 60Hz 兜底）
    let xml = render_mtt_vdd_settings_xml(2, None, Some((3440, 1440, 144)), &[(2880, 1800, 90)]);
    assert!(xml.contains(
        "<width>2880</width>\n      <height>1800</height>\n      <refresh_rate>90</refresh_rate>"
    ));
    let p_1080 = xml.find("<width>1920</width>").unwrap();
    let p_active = xml.find("<width>2880</width>").unwrap();
    let p_req = xml.find("<width>3440</width>").unwrap();
    assert!(p_1080 < p_active && p_1080 < p_req);

    // 3x reload 修复：xml_written=true 仅发 ["RELOAD_DRIVER"]
    assert_eq!(
        build_mtt_pipe_commands(2, None, true),
        vec!["RELOAD_DRIVER".to_owned()]
    );
    assert_eq!(
        build_mtt_pipe_commands(2, None, false),
        vec!["SETDISPLAYCOUNT 2".to_owned()]
    );

    // MttVDD 计数严格基于 OS 真值 observed_mtt_count（绝不依赖空内存槽位计数）
    let transport = Arc::new(CaptureTransport {
        mtt_calls: Mutex::new(Vec::new()),
    });
    let ctrl = IddDriverController::with_transport(transport.clone());
    ctrl.plug_in_slot(
        1,
        2560,
        1440,
        120,
        VirtualDisplayMountMode::Extended,
        MttObservedState {
            active_count: 1, // OS 已有 1 块常驻 MttVDD 屏，即使进程内 active_slots 为空也必须算出 2
            active_modes: &[(1920, 1080, 60)],
        },
    )
    .map_err(|d| d.message)?;
    ctrl.unplug_slot(1, 2, &[(1920, 1080, 60)])?;
    let calls = transport.mtt_calls.lock().unwrap().clone();
    assert_eq!(
        calls[0],
        (2, Some((2560, 1440, 120)), vec![(1920, 1080, 60)])
    );
    assert_eq!(calls[1], (1, None, vec![(1920, 1080, 60)]));

    // Amyuni 4 字节数据包
    assert_eq!(encode_amyuni_plug_packet(0, true), [0x10, 0x00, 0x00, 0x00]);
    assert_eq!(
        encode_amyuni_plug_packet(3, false),
        [0x00, 0x00, 0x00, 0x00]
    );

    // 控制模型映射
    ctrl.set_preferred_driver(Some("parsec_vdd".to_owned()));
    assert_eq!(
        ctrl.control_model(),
        VirtualDisplayControlModel::IndexedPerMonitor
    );
    ctrl.set_preferred_driver(Some("mtt_vdd".to_owned()));
    assert_eq!(
        ctrl.control_model(),
        VirtualDisplayControlModel::CountBasedPool
    );

    // macOS cg_display_id 解析与 IndexedPerMonitor 校验
    assert_eq!(
        MacVirtualDisplayBackend::new().control_model(),
        VirtualDisplayControlModel::IndexedPerMonitor
    );
    assert_eq!(parse_cg_display_id("cgdisplay:65537"), Some(65537));
    assert_eq!(parse_cg_display_id("cgdisplay:virtual:70001"), Some(70001));
    assert_eq!(
        parse_cg_display_id("slot=0;device=cgdisplay:80001"),
        Some(80001)
    );
    assert_eq!(parse_cg_display_id("cgdisplay:0"), None);
    assert_eq!(parse_cg_display_id("cgdisplay:0123"), None);
    assert_eq!(parse_cg_display_id("slot=0"), None);

    #[cfg(target_os = "macos")]
    {
        // 缺少 cgdisplay:<id> 的令牌在 macOS 上绝不能回退按 u16 display_id 误删
        let mac = MacVirtualDisplayBackend::new();
        let bad = VirtualDisplayHandle::new(1, "slot=0");
        assert!(mac.destroy_virtual_display(&bad).is_err());
        let valid_missing = VirtualDisplayHandle::new(1, "slot=0;device=cgdisplay:999999");
        assert!(mac.destroy_virtual_display(&valid_missing).is_ok());
    }
    Ok(())
}

/// 5. 验证 MttVDD 计数池 PnP 重启导致 `\\.\DISPLAY#` 编号漂移及跨进程账本同步时，受管虚拟屏绝不误标为 `External`。
#[test]
fn mtt_pnp_renumbering_and_cross_process_sync_preserve_managed_ownership() -> TestResult {
    use nndesk_infrastructure::{IddDriverProtocol, PluggedIddSlot};

    struct MttRenumberMockBackend {
        live: Mutex<Vec<(String, u32, u32, u16)>>,
        rebound_log: Mutex<Vec<(u8, String)>>,
    }

    impl MttRenumberMockBackend {
        fn new() -> Self {
            Self {
                live: Mutex::new(Vec::new()),
                rebound_log: Mutex::new(Vec::new()),
            }
        }
    }

    impl VirtualDisplayDriverBackend for MttRenumberMockBackend {
        fn control_model(&self) -> VirtualDisplayControlModel {
            VirtualDisplayControlModel::CountBasedPool
        }

        fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
            let mut out = vec![DisplayAdapterInfo {
                device_name: r"\\.\DISPLAY1".to_owned(),
                device_string: "Physical Monitor".to_owned(),
                device_id: "PCI\\PHYS".to_owned(),
                active: true,
                primary: true,
                mirroring_driver: false,
                detected_virtual_driver: None,
            }];
            for (dev, _, _, _) in self.live.lock().unwrap().iter() {
                out.push(DisplayAdapterInfo {
                    device_name: dev.clone(),
                    device_string: "Virtual Display Driver".to_owned(),
                    device_id: r"ROOT\MTTVDD".to_owned(),
                    active: true,
                    primary: false,
                    mirroring_driver: false,
                    detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
                });
            }
            Ok(out)
        }

        fn create_virtual_display(
            &self,
            spec: VirtualDisplaySpec,
        ) -> Result<VirtualDisplayHandle, InfraError> {
            let mut g = self.live.lock().unwrap();
            let next_count = g.len() + 1;
            let assigned = if next_count == 1 {
                g.push((
                    r"\\.\DISPLAY2".to_owned(),
                    spec.width,
                    spec.height,
                    spec.refresh_hz,
                ));
                r"\\.\DISPLAY2".to_owned()
            } else {
                // 模拟 MttVDD PnP 重启 1 -> 2：原有 \\.\DISPLAY2 重排成 \\.\DISPLAY3，新建屏为 \\.\DISPLAY4
                g[0].0 = r"\\.\DISPLAY3".to_owned();
                g.push((
                    r"\\.\DISPLAY4".to_owned(),
                    spec.width,
                    spec.height,
                    spec.refresh_hz,
                ));
                r"\\.\DISPLAY4".to_owned()
            };
            let id = u16::try_from(next_count).unwrap_or(1);
            Ok(VirtualDisplayHandle::with_slot_mode(
                id,
                spec.slot,
                spec.mode,
                format!("slot={};device={assigned}", spec.slot),
            ))
        }

        fn create_virtual_display_in_slot(
            &self,
            slot: u8,
            spec: VirtualDisplaySpec,
            mode: VirtualDisplayMountMode,
            _claimed_devices: &[String],
        ) -> Result<(VirtualDisplayHandle, Option<PluggedIddSlot>), InfraError> {
            let handle = self.create_virtual_display(spec)?;
            let dev = handle.device_name().unwrap_or_default().to_owned();
            Ok((
                handle,
                Some(PluggedIddSlot {
                    slot,
                    protocol: IddDriverProtocol::MttVdd,
                    driver_index: u16::from(slot),
                    device_name: dev,
                    mode,
                }),
            ))
        }

        fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
            let mut g = self.live.lock().unwrap();
            if let Some(dev) = handle.device_name() {
                g.retain(|(d, _, _, _)| !d.eq_ignore_ascii_case(dev));
            }
            // 模拟 MttVDD 2 -> 1 减屏重启：存活屏编号重排为 \\.\DISPLAY5
            if let Some(survivor) = g.first_mut() {
                survivor.0 = r"\\.\DISPLAY5".to_owned();
            }
            Ok(())
        }

        fn rebind_virtual_slot_device(&self, slot: u8, device_name: &str) {
            self.rebound_log
                .lock()
                .unwrap()
                .push((slot, device_name.to_owned()));
        }
    }

    let dir = tempfile::tempdir()?;
    let ledger_path = virtual_display_ledger_path(dir.path());
    let backend = Arc::new(MttRenumberMockBackend::new());
    let port_a = SystemVirtualDisplayPort::with_backend_and_ledger_file(
        backend.clone(),
        ledger_path.clone(),
    );

    // 1. 先初始化常驻屏 \\.\DISPLAY2（Resident），再模拟第二个观测实例加载初始账本
    let _res = port_a.create_display(
        VirtualDisplaySpec::extend(0, 1920, 1080, 60),
        VirtualDisplayLifetime::Resident,
    )?;
    let port_b = SystemVirtualDisplayPort::with_backend_and_ledger_file(
        backend.clone(),
        ledger_path.clone(),
    );
    let mut init_descs = vec![DisplayDescriptor {
        id: 1,
        name: r"\\.\DISPLAY2".to_owned(),
        is_virtual: true,
        ..Default::default()
    }];
    port_b.annotate_displays(&mut init_descs);
    assert_eq!(
        init_descs[0].virtual_lifetime,
        Some(VirtualDisplayLifetime::Resident)
    );

    // 2. 手动新建第二块扩展屏：驱动重启后旧常驻屏移位为 DISPLAY3，新建屏为 DISPLAY4
    let _eph = port_a.create_display(
        VirtualDisplaySpec::extend(0, 1920, 1080, 60),
        VirtualDisplayLifetime::SessionEphemeral,
    )?;
    assert_eq!(
        backend.rebound_log.lock().unwrap().as_slice(),
        &[(0, r"\\.\DISPLAY3".to_owned())]
    );

    let mut two_descs = vec![
        DisplayDescriptor {
            id: 1,
            name: r"\\.\DISPLAY3".to_owned(),
            is_virtual: true,
            ..Default::default()
        },
        DisplayDescriptor {
            id: 2,
            name: r"\\.\DISPLAY4".to_owned(),
            is_virtual: true,
            ..Default::default()
        },
    ];
    port_a.annotate_displays(&mut two_descs);
    assert_eq!(
        two_descs[0].virtual_lifetime,
        Some(VirtualDisplayLifetime::Resident)
    );
    assert_eq!(
        two_descs[1].virtual_lifetime,
        Some(VirtualDisplayLifetime::SessionEphemeral)
    );
    assert!(two_descs[0].removable && two_descs[1].removable);

    // 3. 另一进程共享同一账本文件调用 annotate_displays 时也能立即识别新建临时屏而非 External
    let mut cross_proc_descs = two_descs.clone();
    for d in &mut cross_proc_descs {
        d.virtual_lifetime = None;
        d.removable = false;
    }
    port_b.annotate_displays(&mut cross_proc_descs);
    assert_eq!(
        cross_proc_descs[0].virtual_lifetime,
        Some(VirtualDisplayLifetime::Resident)
    );
    assert_eq!(
        cross_proc_descs[1].virtual_lifetime,
        Some(VirtualDisplayLifetime::SessionEphemeral)
    );

    // 4. 移除临时屏（2 -> 1），存活常驻屏编号移位为 \\.\DISPLAY5：重绑后仍为 Resident 而非 External
    port_a.remove_display(
        &VirtualDisplayTarget::by_id_and_device(2, Some(r"\\.\DISPLAY4".to_owned())),
        false,
    )?;
    let mut after_remove = vec![DisplayDescriptor {
        id: 1,
        name: r"\\.\DISPLAY5".to_owned(),
        is_virtual: true,
        ..Default::default()
    }];
    port_a.annotate_displays(&mut after_remove);
    assert_eq!(
        after_remove[0].virtual_lifetime,
        Some(VirtualDisplayLifetime::Resident)
    );
    assert!(!after_remove[0].removable); // 唯一可见虚拟屏保护关闭
    Ok(())
}

/// 6. 验证 MttVDD 计数池 PnP 重排后按数值序号挑选最大编号新屏，且按数值序排 `DISPLAY2 < DISPLAY10`。
#[test]
fn mtt_pick_prefers_highest_numeric_ordinal_after_pnp_renumber() -> TestResult {
    let mk_mtt = |dev: &str| DisplayAdapterInfo {
        device_name: dev.to_owned(),
        device_string: "Virtual Display Driver".to_owned(),
        device_id: r"ROOT\MTTVDD".to_owned(),
        active: true,
        primary: false,
        mirroring_driver: false,
        detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
    };
    let renumbered = vec![mk_mtt(r"\\.\DISPLAY3"), mk_mtt(r"\\.\DISPLAY4")];
    let picked = pick_plugged_virtual_adapter(
        &renumbered,
        |_| true,
        &[r"\\.\DISPLAY2".to_owned()],
        Some("mtt_vdd"),
        false,
    )
    .expect("应选出刚追加的最大序号新虚拟屏");
    assert_eq!(picked.device_name, r"\\.\DISPLAY4");

    // 验证 DISPLAY10 不会被字典序错排到 DISPLAY2 之前
    let many = vec![mk_mtt(r"\\.\DISPLAY10"), mk_mtt(r"\\.\DISPLAY2")];
    let ranked = rank_usable_virtual_adapters_with_preference(&many, |_| true, Some("mtt_vdd"));
    assert_eq!(ranked[0].1.device_name, r"\\.\DISPLAY2");
    assert_eq!(ranked[1].1.device_name, r"\\.\DISPLAY10");
    let picked_latest = pick_plugged_virtual_adapter(
        &many,
        |_| true,
        &[r"\\.\DISPLAY1".to_owned()],
        Some("mtt_vdd"),
        false,
    )
    .unwrap();
    assert_eq!(picked_latest.device_name, r"\\.\DISPLAY10");

    // 当宿主机有预存在 External MttVDD 屏 (DISPLAY2) 且手动新建第 2 块屏触发重排为 DISPLAY3/DISPLAY4 时：
    // External 锚定留在老屏 DISPLAY3，新建屏为 SessionEphemeral 落在 DISPLAY4，绝不互换归属
    let mixed_backend = Arc::new(MttRenumberMockBackendForExternal::new());
    let mixed_port = SystemVirtualDisplayPort::with_backend(mixed_backend.clone());
    mixed_port.observe_and_sync()?;
    let mut pre = vec![DisplayDescriptor {
        id: 1,
        name: r"\\.\DISPLAY2".to_owned(),
        is_virtual: true,
        ..Default::default()
    }];
    mixed_port.annotate_displays(&mut pre);
    assert_eq!(
        pre[0].virtual_lifetime,
        Some(VirtualDisplayLifetime::External)
    );

    let created = mixed_port.create_display(
        VirtualDisplaySpec::extend(0, 1920, 1080, 60),
        VirtualDisplayLifetime::SessionEphemeral,
    )?;
    assert_eq!(created.device_name(), Some(r"\\.\DISPLAY4"));
    let mut post = vec![
        DisplayDescriptor {
            id: 1,
            name: r"\\.\DISPLAY3".to_owned(),
            is_virtual: true,
            ..Default::default()
        },
        DisplayDescriptor {
            id: 2,
            name: r"\\.\DISPLAY4".to_owned(),
            is_virtual: true,
            ..Default::default()
        },
    ];
    mixed_port.annotate_displays(&mut post);
    assert_eq!(
        post[0].virtual_lifetime,
        Some(VirtualDisplayLifetime::External)
    );
    assert_eq!(
        post[1].virtual_lifetime,
        Some(VirtualDisplayLifetime::SessionEphemeral)
    );
    Ok(())
}

struct MttRenumberMockBackendForExternal {
    live: Mutex<Vec<String>>,
}

impl MttRenumberMockBackendForExternal {
    fn new() -> Self {
        Self {
            live: Mutex::new(vec![r"\\.\DISPLAY2".to_owned()]),
        }
    }
}

impl VirtualDisplayDriverBackend for MttRenumberMockBackendForExternal {
    fn control_model(&self) -> VirtualDisplayControlModel {
        VirtualDisplayControlModel::CountBasedPool
    }

    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        let mut out = vec![DisplayAdapterInfo {
            device_name: r"\\.\DISPLAY1".to_owned(),
            device_string: "Physical Monitor".to_owned(),
            device_id: "PCI\\PHYS".to_owned(),
            active: true,
            primary: true,
            mirroring_driver: false,
            detected_virtual_driver: None,
        }];
        for dev in self.live.lock().unwrap().iter() {
            out.push(DisplayAdapterInfo {
                device_name: dev.clone(),
                device_string: "Virtual Display Driver".to_owned(),
                device_id: r"ROOT\MTTVDD".to_owned(),
                active: true,
                primary: false,
                mirroring_driver: false,
                detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
            });
        }
        Ok(out)
    }

    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        let mut g = self.live.lock().unwrap();
        g[0] = r"\\.\DISPLAY3".to_owned();
        g.push(r"\\.\DISPLAY4".to_owned());
        Ok(VirtualDisplayHandle::with_slot_mode(
            2,
            spec.slot,
            spec.mode,
            format!("slot={};device=\\\\.\\DISPLAY4", spec.slot),
        ))
    }

    fn create_virtual_display_in_slot(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        _claimed_devices: &[String],
    ) -> Result<
        (
            VirtualDisplayHandle,
            Option<nndesk_infrastructure::PluggedIddSlot>,
        ),
        InfraError,
    > {
        let handle = self.create_virtual_display(spec)?;
        Ok((
            handle,
            Some(nndesk_infrastructure::PluggedIddSlot {
                slot,
                protocol: nndesk_infrastructure::IddDriverProtocol::MttVdd,
                driver_index: u16::from(slot),
                device_name: r"\\.\DISPLAY4".to_owned(),
                mode,
            }),
        ))
    }

    fn destroy_virtual_display(&self, _handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        Ok(())
    }
}
