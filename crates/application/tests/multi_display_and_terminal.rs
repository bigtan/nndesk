//! v2 宿主机权威虚拟显示器生命周期、多屏订阅、拓扑对账与流协商回归测试。
//!
//! @author kongweiguang

#[path = "support/reconnect_harness.rs"]
pub mod reconnect_harness;
#[path = "support/mod.rs"]
mod support;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, AtomicUsize, Ordering},
    },
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, CodecCapabilities, ControlMessage, DefaultHostAuthVerifier,
    DisplayDescriptor, HostSessionConfig, HostSessionOrchestrator, MAX_EXTEND_VIRTUAL_DISPLAYS,
    ReliableInputEvent, ResidentDisplayConfig, ShutdownDeadline, ViewerConnectRequest,
    ViewerSessionOrchestrator, VirtualDisplayControlModel, VirtualDisplayLifetime,
    VirtualDisplayMode, negotiate_stream_for_display,
    ports::{
        media::{
            InputInjector, VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec,
            VirtualDisplayTarget,
        },
        transport::{PeerAddress, TransportEndpoint},
    },
};
use nndesk_domain::{
    AccessMode, AccessPolicy, ChromaSubsampling, ColorDepth, DeviceOs, EndpointIdentity,
    QualityPreset, StreamProfile, VideoCodecKind,
};
use support::MemoryEndpoint;

fn endpoint(name: &str) -> EndpointIdentity {
    EndpointIdentity::parse(format!("nndesk_v3_{name}_0123456789")).expect("valid endpoint")
}

#[derive(Default)]
struct NoopInjector;

impl InputInjector for NoopInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_move(&mut self, _d: u16, _x: u16, _y: u16) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct ManagedVirtualEntry {
    handle: VirtualDisplayHandle,
    device_name: String,
    lifetime: VirtualDisplayLifetime,
}

struct HostAuthorityVirtualDisplaySpy {
    next_id: AtomicU16,
    active: Mutex<Vec<ManagedVirtualEntry>>,
    resident_cfg: Mutex<ResidentDisplayConfig>,
    fail_once: Mutex<bool>,
    reclaim_calls: AtomicUsize,
    purge_calls: AtomicUsize,
    promote_calls: AtomicUsize,
}

impl Default for HostAuthorityVirtualDisplaySpy {
    fn default() -> Self {
        Self {
            next_id: AtomicU16::new(100),
            active: Mutex::new(Vec::new()),
            resident_cfg: Mutex::new(ResidentDisplayConfig::default()),
            fail_once: Mutex::new(false),
            reclaim_calls: AtomicUsize::new(0),
            purge_calls: AtomicUsize::new(0),
            promote_calls: AtomicUsize::new(0),
        }
    }
}

impl HostAuthorityVirtualDisplaySpy {
    fn seed_external(&self, id: u16, device_name: &str) {
        self.active.lock().expect("lock").push(ManagedVirtualEntry {
            handle: VirtualDisplayHandle::with_slot_mode(
                id,
                0,
                VirtualDisplayMode::Extend,
                format!("device={device_name}"),
            ),
            device_name: device_name.to_owned(),
            lifetime: VirtualDisplayLifetime::External,
        });
    }

    fn take_fail_once(&self) -> Result<(), AppError> {
        let mut guard = self.fail_once.lock().expect("lock");
        if *guard {
            *guard = false;
            return Err(AppError::Internal(
                "simulated transient vdd error".to_owned(),
            ));
        }
        Ok(())
    }
}

impl VirtualDisplayPort for HostAuthorityVirtualDisplaySpy {
    fn control_model(&self) -> VirtualDisplayControlModel {
        VirtualDisplayControlModel::IndexedPerMonitor
    }

    fn create_display(
        &self,
        spec: VirtualDisplaySpec,
        lifetime: VirtualDisplayLifetime,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let mut active = self.active.lock().expect("lock");
        if spec.mode == VirtualDisplayMode::SuperScreenExclusive
            || lifetime == VirtualDisplayLifetime::PrivacyOverlay
        {
            active.retain(|entry| entry.lifetime != VirtualDisplayLifetime::PrivacyOverlay);
        } else {
            let managed_extend = active
                .iter()
                .filter(|entry| {
                    entry.handle.mode == VirtualDisplayMode::Extend
                        && entry.lifetime != VirtualDisplayLifetime::External
                })
                .count();
            if managed_extend >= MAX_EXTEND_VIRTUAL_DISPLAYS {
                return Err(AppError::InvalidState(format!(
                    "扩展虚拟显示器数量已达上限（最多 {MAX_EXTEND_VIRTUAL_DISPLAYS} 块）"
                )));
            }
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let device_name = format!("\\\\.\\DISPLAY{id}");
        let handle = VirtualDisplayHandle::with_slot_mode(
            id,
            spec.slot,
            spec.mode,
            format!("device={device_name}"),
        );
        active.push(ManagedVirtualEntry {
            handle: handle.clone(),
            device_name,
            lifetime,
        });
        Ok(handle)
    }

    fn remove_display(
        &self,
        target: &VirtualDisplayTarget,
        allow_resident: bool,
    ) -> Result<(), AppError> {
        self.take_fail_once()?;
        let mut active = self.active.lock().expect("lock");
        let idx = active
            .iter()
            .position(|entry| {
                target
                    .device_name
                    .as_deref()
                    .is_some_and(|dev| entry.device_name.eq_ignore_ascii_case(dev))
                    || target.display_id == Some(entry.handle.display_id)
            })
            .ok_or_else(|| AppError::NotFound(format!("未找到虚拟显示器：{target:?}")))?;

        match active[idx].lifetime {
            VirtualDisplayLifetime::External => {
                return Err(AppError::PermissionDenied(
                    "外部自建虚拟显示器不可通过 NNDesk 移除".into(),
                ));
            }
            VirtualDisplayLifetime::Resident if !allow_resident => {
                return Err(AppError::PermissionDenied(
                    "常驻虚拟显示器需要显式 allow_resident 才允许移除".into(),
                ));
            }
            _ => {}
        }
        active.remove(idx);
        Ok(())
    }

    fn set_resident_config(&self, config: ResidentDisplayConfig) -> Result<(), AppError> {
        config.validate()?;
        *self.resident_cfg.lock().expect("lock") = config;
        Ok(())
    }

    fn resident_config(&self) -> ResidentDisplayConfig {
        *self.resident_cfg.lock().expect("lock")
    }

    fn promote_ephemeral_to_resident(&self) -> Result<usize, AppError> {
        self.promote_calls.fetch_add(1, Ordering::Relaxed);
        let mut active = self.active.lock().expect("lock");
        active.retain(|entry| entry.lifetime != VirtualDisplayLifetime::PrivacyOverlay);
        let mut promoted = 0;
        for entry in active.iter_mut() {
            if entry.lifetime == VirtualDisplayLifetime::SessionEphemeral {
                entry.lifetime = VirtualDisplayLifetime::Resident;
                promoted += 1;
            }
        }
        Ok(promoted)
    }

    fn reclaim_ephemeral_and_privacy(&self) -> Result<(), AppError> {
        self.reclaim_calls.fetch_add(1, Ordering::Relaxed);
        self.take_fail_once()?;
        self.active.lock().expect("lock").retain(|entry| {
            matches!(
                entry.lifetime,
                VirtualDisplayLifetime::Resident | VirtualDisplayLifetime::External
            )
        });
        Ok(())
    }

    fn purge_all_including_resident(&self) -> Result<(), AppError> {
        self.purge_calls.fetch_add(1, Ordering::Relaxed);
        self.take_fail_once()?;
        self.active
            .lock()
            .expect("lock")
            .retain(|entry| entry.lifetime == VirtualDisplayLifetime::External);
        Ok(())
    }

    fn annotate_displays(&self, displays: &mut [DisplayDescriptor]) {
        let active = self.active.lock().expect("lock");
        for display in displays.iter_mut().filter(|d| d.is_virtual) {
            if let Some(entry) = active.iter().find(|entry| {
                entry.device_name.eq_ignore_ascii_case(&display.name)
                    || entry.handle.display_id == display.id
            }) {
                display.virtual_lifetime = Some(entry.lifetime);
                display.removable = entry.lifetime != VirtualDisplayLifetime::External;
            }
        }
    }
}

fn physical_display(id: u16, is_primary: bool) -> DisplayDescriptor {
    DisplayDescriptor {
        id,
        name: format!("显示屏 {}", id + 1),
        model_name: Some(format!("MON-{id}")),
        width: 2560,
        height: 1440,
        refresh_hz: 60,
        x: i32::from(id) * 2560,
        y: 0,
        is_primary,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
        virtual_lifetime: None,
        removable: false,
    }
}

fn virtual_display_desc(id: u16, device_name: &str) -> DisplayDescriptor {
    DisplayDescriptor {
        id,
        name: device_name.to_owned(),
        model_name: Some("Virtual Display".to_owned()),
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        x: 1024 + i32::from(id) * 1920,
        y: 0,
        is_primary: false,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
        virtual_lifetime: None,
        removable: false,
    }
}

async fn connect_test_session(
    host: &Arc<HostSessionOrchestrator>,
    host_tag: &str,
    viewer_tag: &str,
    pin_code: &str,
) -> nndesk_application::HostSessionRecord {
    let viewer_id = endpoint(viewer_tag);
    let host_id = endpoint(host_tag);
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let host_clone = Arc::clone(host);
    let now = Utc::now();
    let accept_task = tokio::spawn(async move {
        let incoming = host_ep.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
            .expect("host handshake")
    });

    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer");

    viewer
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin_code.as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: viewer_tag.to_owned(),
                client_os: DeviceOs::MacOs,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("viewer connected");

    accept_task.await.expect("record")
}

#[tokio::test]
async fn host_supports_extend_cap_super_screen_and_multi_subscription() {
    let spy_vdd = Arc::new(HostAuthorityVirtualDisplaySpy::default());
    let mut host_caps = CodecCapabilities::baseline();
    host_caps.supports_virtual_display = true;
    host_caps.max_fps = 144;
    host_caps.max_width = 3840;
    host_caps.max_height = 2160;

    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "win-vdd-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: host_caps,
                displays: vec![physical_display(0, true), physical_display(1, false)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy_vdd.clone()),
        )
        .expect("host"),
    );

    let now = Utc::now();
    let pin = host
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], now, 600, false)
        .expect("pin");
    let record = connect_test_session(&host, "host_multi", "viewer_multi", pin.code()).await;
    let mut injector = NoopInjector;

    // 连续创建 3 块扩展虚拟屏，均应成功且保留前序虚拟屏
    for _ in 0..3 {
        host.handle_control_message(
            record.session_id,
            &ControlMessage::CreateVirtualDisplay {
                width: 1920,
                height: 1080,
                refresh_hz: 120,
                mode: VirtualDisplayMode::Extend,
                persistent: false,
            },
            &mut injector,
        )
        .expect("create extend display");
    }
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 3);

    // 第 4 块扩展虚拟屏被宿主机权威上限拒绝
    let over_err = host
        .handle_control_message(
            record.session_id,
            &ControlMessage::CreateVirtualDisplay {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                mode: VirtualDisplayMode::Extend,
                persistent: false,
            },
            &mut injector,
        )
        .expect_err("4th extend display must fail");
    assert!(matches!(over_err, AppError::InvalidState(_)));

    // 订阅第 2 块扩展虚拟屏，随后单独移除并验证其余 2 块保持存活且对应订阅自动清理
    let middle_vdd_id = spy_vdd.active.lock().expect("lock")[1].handle.display_id;
    host.handle_control_message(
        record.session_id,
        &ControlMessage::SubscribeDisplay {
            display_id: middle_vdd_id,
            profile: StreamProfile::high_refresh_game(),
        },
        &mut injector,
    )
    .expect("subscribe secondary display");
    assert!(
        host.subscribed_displays(record.session_id)
            .contains_key(&middle_vdd_id)
    );

    host.handle_control_message(
        record.session_id,
        &ControlMessage::RemoveVirtualDisplay {
            display_id: middle_vdd_id,
            device_name: None,
            allow_resident: false,
        },
        &mut injector,
    )
    .expect("remove single virtual display");
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 2);
    assert!(
        !host
            .subscribed_displays(record.session_id)
            .contains_key(&middle_vdd_id)
    );

    // 切换独占超级屏并校验断开后全量回收
    host.handle_control_message(
        record.session_id,
        &ControlMessage::CreateVirtualDisplay {
            width: 3840,
            height: 2160,
            refresh_hz: 144,
            mode: VirtualDisplayMode::SuperScreenExclusive,
            persistent: false,
        },
        &mut injector,
    )
    .expect("create super screen");
    assert!(
        spy_vdd
            .active
            .lock()
            .expect("lock")
            .iter()
            .any(|e| e.lifetime == VirtualDisplayLifetime::PrivacyOverlay)
    );

    host.disconnect_session(
        record.session_id,
        "test done",
        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
    )
    .await
    .expect("disconnect cleans up");
    assert!(spy_vdd.active.lock().expect("lock").is_empty());
}

#[test]
fn stream_negotiation_unlocks_144hz_for_virtual_display_and_arbitrates_444_hdr_exclusivity() {
    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![VideoCodecKind::Hevc, VideoCodecKind::H264];
    caps.supports_yuv444 = true;
    caps.supports_hdr10 = true;
    caps.yuv444_hdr_mutually_exclusive = true;
    caps.supports_virtual_display = true;
    caps.max_fps = 144;
    caps.max_width = 3840;
    caps.max_height = 2160;

    let game_req = StreamProfile::high_refresh_game();
    let neg_high_fps = negotiate_stream_for_display(
        &game_req,
        None,
        &caps,
        &caps,
        &[physical_display(0, true)],
        Some(0),
    );
    assert_eq!(neg_high_fps.target_fps, 144);
    assert!(neg_high_fps.true_opus_enabled);

    let prev_true_color = StreamProfile::office_true_color();
    let mut both_req = prev_true_color.clone();
    both_req.quality_preset = QualityPreset::Custom;
    both_req.color_depth = ColorDepth::Bit10;
    let neg_prefer_hdr = negotiate_stream_for_display(
        &both_req,
        Some(&prev_true_color),
        &caps,
        &caps,
        &[physical_display(0, true)],
        Some(0),
    );
    assert_eq!(neg_prefer_hdr.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(neg_prefer_hdr.color_depth, ColorDepth::Bit10);
    assert!(
        neg_prefer_hdr
            .adjustment_reasons
            .iter()
            .any(|r| r.contains("HDR"))
    );

    let prev_hdr = StreamProfile::ultra_hdr();
    let mut toggle_444 = prev_hdr.clone();
    toggle_444.quality_preset = QualityPreset::Custom;
    toggle_444.chroma = ChromaSubsampling::Yuv444;
    let neg_prefer_444 = negotiate_stream_for_display(
        &toggle_444,
        Some(&prev_hdr),
        &caps,
        &caps,
        &[physical_display(0, true)],
        Some(0),
    );
    assert_eq!(neg_prefer_444.chroma, ChromaSubsampling::Yuv444);
    assert_eq!(neg_prefer_444.color_depth, ColorDepth::Bit8);
    assert!(
        neg_prefer_444
            .adjustment_reasons
            .iter()
            .any(|r| r.contains("真彩"))
    );
}

/// 验证重绑定与拓扑重编号对账：移除前序虚拟屏导致后续虚拟屏 `display_id` 顺移（2 -> 1）时，
/// 活跃屏与分窗订阅同步迁移并可继续按新 ID 精确移除。
#[tokio::test]
async fn rebind_and_reconcile_virtual_display_ids_allow_clean_remove() {
    let spy_vdd = Arc::new(HostAuthorityVirtualDisplaySpy::default());
    let mut host_caps = CodecCapabilities::baseline();
    host_caps.supports_virtual_display = true;
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "win-server-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: host_caps,
                displays: vec![physical_display(0, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy_vdd.clone()),
        )
        .expect("create host"),
    );

    let pin = host
        .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], Utc::now(), 600, false)
        .expect("pin");
    let record = connect_test_session(&host, "host_win_srv", "viewer_win_srv", pin.code()).await;
    let mut injector = NoopInjector;

    host.handle_control_message(
        record.session_id,
        &ControlMessage::CreateVirtualDisplay {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
            persistent: false,
        },
        &mut injector,
    )
    .expect("create vdd #1");
    let first_handle_id = host
        .active_display_id(record.session_id)
        .expect("active id");
    assert_eq!(first_handle_id, 100);
    assert!(host.rebind_virtual_display_id(record.session_id, first_handle_id, 1));
    assert_eq!(host.active_display_id(record.session_id), Some(1));

    host.handle_control_message(
        record.session_id,
        &ControlMessage::CreateVirtualDisplay {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
            persistent: false,
        },
        &mut injector,
    )
    .expect("create vdd #2");
    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(1, "\\\\.\\DISPLAY100"),
        virtual_display_desc(2, "\\\\.\\DISPLAY101"),
    ]);
    assert_eq!(host.active_display_id(record.session_id), Some(2));
    // update_displays 自动通过 annotate_displays 写入生命周期与可移除标记
    assert_eq!(
        host.displays()[1].virtual_lifetime,
        Some(VirtualDisplayLifetime::SessionEphemeral)
    );
    assert!(host.displays()[1].removable);

    // 关闭虚拟屏 #1（DISPLAY100）
    host.handle_control_message(
        record.session_id,
        &ControlMessage::RemoveVirtualDisplay {
            display_id: 1,
            device_name: None,
            allow_resident: false,
        },
        &mut injector,
    )
    .expect("remove rebound vdd #1");
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 1);

    // DXGI 刷新拓扑：剩余的 DISPLAY101 从 ID=2 顺移为 ID=1
    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(1, "\\\\.\\DISPLAY101"),
    ]);
    assert_eq!(host.active_display_id(record.session_id), Some(1));
    assert!(host.subscribed_displays(record.session_id).contains_key(&1));

    // 再次关闭虚拟屏 #1（原 DISPLAY101）
    host.handle_control_message(
        record.session_id,
        &ControlMessage::RemoveVirtualDisplay {
            display_id: 1,
            device_name: None,
            allow_resident: false,
        },
        &mut injector,
    )
    .expect("remove shifted vdd #2 at id 1");
    assert!(spy_vdd.active.lock().expect("lock").is_empty());
    assert_eq!(host.active_display_id(record.session_id), Some(0));
}

/// 多桌面会话并发时，单会话断开不得撕毁宿主机虚拟屏；仅当最后一条桌面视频会话退出时才回收。
#[tokio::test]
async fn multi_session_disconnect_preserves_host_virtual_displays_until_last_session_exits() {
    let spy_vdd = Arc::new(HostAuthorityVirtualDisplaySpy::default());
    let mut host_caps = CodecCapabilities::baseline();
    host_caps.supports_virtual_display = true;
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "host-multi-sess".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: host_caps,
                displays: vec![physical_display(0, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy_vdd.clone()),
        )
        .expect("create host"),
    );

    let pin = host
        .rotate_temporary_pin([2, 3, 4, 5, 6, 7, 8, 9], Utc::now(), 600, false)
        .expect("pin");
    let sess_a = connect_test_session(&host, "host_ms_a", "viewer_ms_a", pin.code()).await;
    let sess_b = connect_test_session(&host, "host_ms_b", "viewer_ms_b", pin.code()).await;
    let mut injector = NoopInjector;

    host.handle_control_message(
        sess_a.session_id,
        &ControlMessage::CreateVirtualDisplay {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
            persistent: false,
        },
        &mut injector,
    )
    .expect("session A creates vdd");
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 1);

    // 会话 A 断开时仍有会话 B 在线 -> 绝不调用回收，虚拟屏必须存活
    host.disconnect_session(
        sess_a.session_id,
        "session A closed",
        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
    )
    .await
    .expect("disconnect A");
    assert_eq!(spy_vdd.reclaim_calls.load(Ordering::Relaxed), 0);
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 1);

    // 会话 B（最后一个桌面视频会话）断开 -> 触发 reclaim_ephemeral_and_privacy
    host.disconnect_session(
        sess_b.session_id,
        "session B closed",
        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
    )
    .await
    .expect("disconnect B");
    assert_eq!(spy_vdd.reclaim_calls.load(Ordering::Relaxed), 1);
    assert!(spy_vdd.active.lock().expect("lock").is_empty());
}

/// 锁死断开保留晋升、`allow_resident` 门禁、`include_resident` 语义、强制撤销与 `shutdown_all` 保留常驻屏。
#[tokio::test]
async fn keep_on_disconnect_promotes_to_resident_while_revoke_and_shutdown_respect_lifetimes() {
    let spy_vdd = Arc::new(HostAuthorityVirtualDisplaySpy::default());
    spy_vdd.seed_external(90, "\\\\.\\DISPLAY_EXT");
    let mut host_caps = CodecCapabilities::baseline();
    host_caps.supports_virtual_display = true;
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "host-lifetime".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: host_caps,
                displays: vec![
                    physical_display(0, true),
                    virtual_display_desc(90, "\\\\.\\DISPLAY_EXT"),
                ],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy_vdd.clone()),
        )
        .expect("create host"),
    );
    host.set_keep_virtual_displays_on_disconnect(true);

    let pin = host
        .rotate_temporary_pin([7, 7, 7, 7, 1, 2, 3, 4], Utc::now(), 600, false)
        .expect("pin");
    let s1 = connect_test_session(&host, "host_lt_1", "viewer_lt_1", pin.code()).await;
    let mut injector = NoopInjector;

    // 创建 1 块会话期扩展虚拟屏（DISPLAY100）和 1 块超级屏（PrivacyOverlay，DISPLAY101）
    host.handle_control_message(
        s1.session_id,
        &ControlMessage::CreateVirtualDisplay {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
            persistent: false,
        },
        &mut injector,
    )
    .expect("create ephemeral extend");
    host.handle_control_message(
        s1.session_id,
        &ControlMessage::CreateVirtualDisplay {
            width: 2560,
            height: 1440,
            refresh_hz: 120,
            mode: VirtualDisplayMode::SuperScreenExclusive,
            persistent: false,
        },
        &mut injector,
    )
    .expect("create privacy overlay");
    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(90, "\\\\.\\DISPLAY_EXT"),
        virtual_display_desc(100, "\\\\.\\DISPLAY100"),
        virtual_display_desc(101, "\\\\.\\DISPLAY101"),
    ]);

    // 1. 开启断开保留时正常断开：promote_ephemeral_to_resident 将 DISPLAY100 晋升为 Resident，同时回收 PrivacyOverlay
    host.handle_control_message(
        s1.session_id,
        &ControlMessage::SessionClosing {
            reason: "viewer closed".to_owned(),
        },
        &mut injector,
    )
    .expect("s1 closing promotes");
    assert_eq!(spy_vdd.promote_calls.load(Ordering::Relaxed), 1);
    {
        let active = spy_vdd.active.lock().expect("lock");
        assert_eq!(active.len(), 2); // External + promoted Resident
        assert!(active.iter().any(|e| {
            e.handle.display_id == 100 && e.lifetime == VirtualDisplayLifetime::Resident
        }));
        assert!(!active.iter().any(|e| e.handle.display_id == 101));
    }

    // 2. 新会话重连：常规 RemoveVirtualDisplay(allow_resident=false) 必须拒绝移除 Resident；
    //    在再建一块新临时屏并执行 RestoreDisplays { include_resident: false } 时保留 Resident 与 External；
    //    执行 shutdown_all 时亦仅回收临时/隐私屏，保留 Resident！
    let s2 = connect_test_session(&host, "host_lt_2", "viewer_lt_2", pin.code()).await;
    let deny_resident = host
        .handle_control_message(
            s2.session_id,
            &ControlMessage::RemoveVirtualDisplay {
                display_id: 100,
                device_name: None,
                allow_resident: false,
            },
            &mut injector,
        )
        .expect_err("must refuse removing resident when allow_resident=false");
    assert!(matches!(deny_resident, AppError::PermissionDenied(_)));

    host.handle_control_message(
        s2.session_id,
        &ControlMessage::CreateVirtualDisplay {
            width: 1280,
            height: 720,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
            persistent: false,
        },
        &mut injector,
    )
    .expect("create second ephemeral");
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 3);

    // revoke_session（force_restore=true）即使在 keep=true 时也强制回收临时屏，同时保留 Resident 与 External
    host.revoke_session(
        s2.session_id,
        "revoked by host",
        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
    )
    .await
    .expect("revoke reclaims ephemeral");
    {
        let active = spy_vdd.active.lock().expect("lock");
        assert_eq!(active.len(), 2);
        assert!(active.iter().any(|e| e.handle.display_id == 100));
        assert!(active.iter().any(|e| e.handle.display_id == 90));
    }

    // shutdown_all 同样调用 reclaim_ephemeral_and_privacy，保留 Resident 与 External
    let s3 = connect_test_session(&host, "host_lt_3", "viewer_lt_3", pin.code()).await;
    host.handle_control_message(
        s3.session_id,
        &ControlMessage::CreateVirtualDisplay {
            width: 1280,
            height: 720,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
            persistent: false,
        },
        &mut injector,
    )
    .expect("create s3 ephemeral");
    host.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await
        .expect("shutdown preserves resident");
    {
        let active = spy_vdd.active.lock().expect("lock");
        assert_eq!(active.len(), 2);
        assert!(active.iter().any(|e| e.handle.display_id == 100));
        assert!(active.iter().any(|e| e.handle.display_id == 90));
    }

    // 显式 RestoreDisplays { include_resident: true } 清理 Resident 但绝不触碰 External
    let s4 = connect_test_session(&host, "host_lt_4", "viewer_lt_4", pin.code()).await;
    host.handle_control_message(
        s4.session_id,
        &ControlMessage::RestoreDisplays {
            include_resident: true,
        },
        &mut injector,
    )
    .expect("purge including resident");
    {
        let active = spy_vdd.active.lock().expect("lock");
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].lifetime, VirtualDisplayLifetime::External);
    }
}

/// 驱动失败时错误必须向上透传且不误删缓存拓扑；重试成功后回退物理主屏并同步协商状态。
#[tokio::test]
async fn restore_error_propagates_and_retry_falls_back_to_physical_primary() {
    let spy_vdd = Arc::new(HostAuthorityVirtualDisplaySpy::default());
    let mut capabilities = CodecCapabilities::baseline();
    capabilities.supports_virtual_display = true;
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "win-restore-retry".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities,
                displays: vec![physical_display(7, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy_vdd.clone()),
        )
        .expect("create host"),
    );

    let pin = host
        .rotate_temporary_pin([5, 3, 4, 5, 6, 7, 8, 9], Utc::now(), 600, false)
        .expect("pin");
    let session = connect_test_session(&host, "host_retry_s", "viewer_retry_s", pin.code()).await;
    let mut injector = NoopInjector;

    host.handle_control_message(
        session.session_id,
        &ControlMessage::CreateVirtualDisplay {
            width: 2560,
            height: 1440,
            refresh_hz: 120,
            mode: VirtualDisplayMode::SuperScreenExclusive,
            persistent: false,
        },
        &mut injector,
    )
    .expect("create super screen");
    let v_id = host
        .active_display_id(session.session_id)
        .expect("active id");
    let mut exclusive = virtual_display_desc(v_id, &format!("\\\\.\\DISPLAY{v_id}"));
    exclusive.is_primary = true;
    host.update_displays(vec![exclusive]);

    *spy_vdd.fail_once.lock().expect("lock") = true;
    let err = host
        .handle_control_message(
            session.session_id,
            &ControlMessage::RestoreDisplays {
                include_resident: false,
            },
            &mut injector,
        )
        .expect_err("driver error must propagate");
    assert!(matches!(err, AppError::Internal(_)));
    assert_eq!(host.active_display_id(session.session_id), Some(v_id));

    host.handle_control_message(
        session.session_id,
        &ControlMessage::RestoreDisplays {
            include_resident: false,
        },
        &mut injector,
    )
    .expect("retry restore succeeds");
    let record = host.active_sessions().pop().expect("active session");
    assert_eq!(record.active_display_id, 7);
    assert_eq!(record.negotiated.display_id, 7);
    assert_eq!(
        record.subscribed_displays.get(&7),
        Some(&session.current_profile)
    );
    assert!(!record.subscribed_displays.contains_key(&v_id));
}

/// 断开后关闭 `keep_virtual_displays_on_disconnect` 时，无活跃桌面会话应立即回收临时屏但保留 `Resident`。
#[tokio::test]
async fn disabling_keep_virtual_displays_reclaims_only_ephemeral_when_idle() {
    let spy_vdd = Arc::new(HostAuthorityVirtualDisplaySpy::default());
    let mut capabilities = CodecCapabilities::baseline();
    capabilities.supports_virtual_display = true;
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "win-idle-cleanup".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities,
                displays: vec![physical_display(0, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy_vdd.clone()),
        )
        .expect("create host"),
    );

    spy_vdd
        .create_display(
            VirtualDisplaySpec::extend(0, 1920, 1080, 60),
            VirtualDisplayLifetime::SessionEphemeral,
        )
        .expect("seed ephemeral");
    spy_vdd
        .create_display(
            VirtualDisplaySpec::extend(1, 1920, 1080, 60),
            VirtualDisplayLifetime::Resident,
        )
        .expect("seed resident");

    host.set_keep_virtual_displays_on_disconnect(true);
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 2);

    host.set_keep_virtual_displays_on_disconnect(false);
    let active = spy_vdd.active.lock().expect("lock");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].lifetime, VirtualDisplayLifetime::Resident);
}
