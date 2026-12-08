//! 主控端零积压鼠标移动最新值合并器（`MouseMoveCoalescer`）、物理屏超上限自动回退超级屏与远程服务提权回归测试。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, CodecCapabilities, DefaultHostAuthVerifier, DisplayDescriptor,
    FileTransferService, HostPlatformCapabilities, HostSessionConfig, HostSessionOrchestrator,
    ReliableInputEvent, RemotePowerAction, ShutdownDeadline, SystemControlKind,
    ViewerConnectRequest,
    ports::{
        media::{InputInjector, VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
        system::{DisplayModeDescriptor, HostPowerControlPort, InstalledAppDescriptor},
        transport::TransportEndpoint,
    },
};
use nndesk_desktop::{
    acceptance_capturer::AcceptanceDesktopCapturer,
    host_control_os::{
        PHYSICAL_DISPLAY_FALLBACK_USER_HINT, execute_input_elevation_with,
        is_physical_display_mode_mismatch,
    },
    host_service::{HostRuntimeDeps, HostRuntimeService},
    session_bridge::{CoalescedMouseEvent, DesktopSessionBridge, MouseMoveCoalescer},
    shared_peer::current_device_os,
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{
    AccessMode, AccessPolicy, PrivacyScreenMode, SessionPhase, StreamProfile, VideoCodecKind,
    VirtualDisplayMode,
};
use nndesk_infrastructure::{
    HostServiceRuntimeState, InfraError, PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use nndesk_ui::{SessionCommandBridge, SystemControlAck};
use tempfile::TempDir;

/// 构造仅启用 H.264 软编解码的轻量测试能力集合。
fn h264_software_caps() -> CodecCapabilities {
    CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264],
        supports_opus_audio: false,
        prefers_constrained_baseline: true,
        ..CodecCapabilities::default()
    }
}

/// 零桌面副作用的测试输入注入器。
struct TinyInjector;

impl InputInjector for TinyInjector {
    fn inject_reliable(&mut self, _: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_move(&mut self, _: u16, _: u16, _: u16) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_relative(&mut self, _: i16, _: i16) -> Result<(), AppError> {
        Ok(())
    }
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 验证 `MouseMoveCoalescer` 在 1000Hz 突发绝对移动下零排队积压、100% 保留最终落点，且点击前清除陈旧待发绝对坐标。
#[test]
fn mouse_coalescer_overwrites_absolute_preserves_final_stop_point_and_clears_before_click() {
    let coalescer = MouseMoveCoalescer::new();
    assert_eq!(coalescer.try_pop(), None);
    for step in 1..=500u16 {
        coalescer.push_absolute(0, step * 100, step * 80);
    }
    let expected = CoalescedMouseEvent::Absolute {
        display_id: 0,
        x_norm: 50_000,
        y_norm: 40_000,
    };
    assert_eq!(coalescer.try_pop(), Some(expected));
    assert_eq!(coalescer.try_pop(), None);

    coalescer.push_absolute(1, 12_345, 54_321);
    coalescer.clear_pending_absolute();
    assert_eq!(coalescer.try_pop(), None);
}

/// 验证高速甩鼠大增量在 `i32` 累加器中零丢失聚合，消费端按 `i16::MIN..=i16::MAX` 精确分块且不受 `clear_pending_absolute` 影响。
#[tokio::test]
async fn mouse_coalescer_accumulates_high_speed_relative_deltas_into_i16_chunks_without_loss() {
    let coalescer = Arc::new(MouseMoveCoalescer::new());
    coalescer.push_relative(0, 0);
    assert_eq!(coalescer.try_pop(), None);

    coalescer.push_relative(30_000, -25_000);
    coalescer.push_relative(30_000, -25_000);
    coalescer.push_relative(20_000, 0);
    coalescer.push_absolute(0, 9_999, 8_888);
    coalescer.clear_pending_absolute();

    let (mut sum_dx, mut sum_dy, mut chunks) = (0i32, 0i32, 0usize);
    while let Some(ev) = coalescer.try_pop() {
        match ev {
            CoalescedMouseEvent::Relative { dx, dy } => {
                sum_dx += i32::from(dx);
                sum_dy += i32::from(dy);
                chunks += 1;
            }
            CoalescedMouseEvent::Absolute { .. } => panic!("已清理的绝对位置不得弹出"),
        }
    }
    assert_eq!((chunks, sum_dx, sum_dy), (3, 80_000, -50_000));

    let c_bg = Arc::clone(&coalescer);
    let waiter = tokio::spawn(async move { (c_bg.recv().await, c_bg.recv().await) });
    tokio::task::yield_now().await;
    coalescer.push_relative(-420, 315);
    tokio::time::sleep(Duration::from_millis(20)).await;
    coalescer.close();

    let (first, after_close) = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("coalescer finish")
        .expect("join waiter");
    assert_eq!(
        first,
        Some(CoalescedMouseEvent::Relative { dx: -420, dy: 315 })
    );
    assert_eq!(after_close, None);
}

/// 验证远程请求启用高权限系统服务的全分支状态机（非 Windows、已运行免 UAC、安装成功、用户取消 UAC）。
#[test]
fn execute_input_elevation_covers_non_windows_already_running_install_and_uac_cancel() {
    assert!(is_physical_display_mode_mismatch(
        "暂不支持所需能力：physical_display_mode_mismatch (物理屏仅支持 2240x1400)"
    ));
    assert!(!PHYSICAL_DISPLAY_FALLBACK_USER_HINT.contains(PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE));

    // 1. 非 Windows 平台诚实拒绝；2. 服务已运行则免弹 UAC 直接成功
    assert!(
        execute_input_elevation_with(
            false,
            || Ok(HostServiceRuntimeState::NotInstalled),
            || panic!("非 Windows 严禁触发 UAC"),
        )
        .is_err()
    );
    let already = execute_input_elevation_with(
        true,
        || Ok(HostServiceRuntimeState::Running),
        || panic!("服务已运行时严禁重复弹 UAC"),
    )
    .expect("already running");
    assert!(already.contains("系统服务已在运行"));

    // 3. 服务未安装 -> 受控拉起安装成功 -> 回读 Running
    let installed_flag = AtomicBool::new(false);
    let install_calls = AtomicUsize::new(0);
    let installed_ok = execute_input_elevation_with(
        true,
        || {
            Ok(if installed_flag.load(Ordering::Acquire) {
                HostServiceRuntimeState::Running
            } else {
                HostServiceRuntimeState::NotInstalled
            })
        },
        || {
            install_calls.fetch_add(1, Ordering::SeqCst);
            installed_flag.store(true, Ordering::Release);
            Ok(())
        },
    )
    .expect("install ok");
    assert_eq!(install_calls.load(Ordering::SeqCst), 1);
    assert!(installed_ok.contains("已安装并启动"));

    // 4. 被控端用户取消 UAC 时返回清晰中文说明
    let err_msg = execute_input_elevation_with(
        true,
        || Ok(HostServiceRuntimeState::NotInstalled),
        || {
            Err(InfraError::PermissionDenied {
                action: "launch_elevated_host_driver_setup",
                reason: "用户取消了管理员权限确认（UAC）".to_owned(),
            })
        },
    )
    .expect_err("uac cancelled should fail");
    assert!(err_msg.contains("UAC"));
}

/// 模拟物理屏上限为 `2240x1400` 的系统控制端口：超限或任意窗口分辨率均返回 `physical_display_mode_mismatch`。
struct PhysicalLimitPowerControl;

impl HostPowerControlPort for PhysicalLimitPowerControl {
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities {
            supports_display_mode_switch: true,
            supports_virtual_display: true,
            ..HostPlatformCapabilities::default()
        }
    }
    fn execute_power_action(&self, _: RemotePowerAction) -> Result<(), AppError> {
        Ok(())
    }
    fn set_privacy_screen(&self, _: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn set_privacy_mode(&self, _: PrivacyScreenMode) -> Result<(), AppError> {
        Ok(())
    }
    fn set_input_locked(&self, _: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn set_host_audio_muted(&self, _: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        Ok(())
    }
    fn list_display_modes(&self, _: u16) -> Result<Vec<DisplayModeDescriptor>, AppError> {
        Ok(vec![DisplayModeDescriptor {
            width: 2240,
            height: 1400,
            refresh_hz: 60,
        }])
    }
    fn set_display_mode(&self, _: u16, w: u32, h: u32, _: u16) -> Result<(), AppError> {
        if w == 2240 && h == 1400 {
            return Ok(());
        }
        Err(AppError::from(InfraError::Unsupported {
            feature: PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE,
            reason: format!("物理屏不支持 {w}x{h}"),
        }))
    }
    fn set_display_scale(&self, _: u16, _: u16) -> Result<(), AppError> {
        Ok(())
    }
    fn restore_display_settings(&self) -> Result<(), AppError> {
        Ok(())
    }
    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        Ok(Vec::new())
    }
    fn launch_remote_app(&self, _: &str, _: &str, _: &[String]) -> Result<(), AppError> {
        Ok(())
    }
}

/// 观测型超级屏虚拟显示器端口：记录自动回退挂载的 `VirtualDisplaySpec` 与还原次数。
#[derive(Default)]
struct RecordingVirtualDisplayPort {
    specs: Mutex<Vec<VirtualDisplaySpec>>,
    restores: AtomicUsize,
}

impl VirtualDisplayPort for RecordingVirtualDisplayPort {
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        self.specs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(spec);
        Ok(VirtualDisplayHandle {
            display_id: 100,
            slot: spec.slot,
            mode: spec.mode,
            token: "super-screen-100".to_owned(),
        })
    }

    fn restore_physical_topology(&self, _handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.restores.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        self.restores.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// 桌面端环回集成测试夹具（持有双端 Iroh 节点、被控服务与主控桥接器）。
struct DesktopLoopbackHarness {
    _temp: TempDir,
    host_ep: Arc<IrohTransportEndpoint>,
    viewer_ep: Arc<IrohTransportEndpoint>,
    host_svc: Arc<HostRuntimeService>,
    viewer: Arc<LiveViewerSession>,
    bridge: Arc<DesktopSessionBridge>,
}

impl DesktopLoopbackHarness {
    /// 启动带可选虚拟屏端口的环回被控端并建立指定权限模式的主控会话。
    async fn start(vdd_port: Option<Arc<dyn VirtualDisplayPort>>, access_mode: AccessMode) -> Self {
        let temp = TempDir::new().expect("tempdir");
        let host_ep = Arc::new(
            IrohTransportEndpoint::bind(EndpointConfig::loopback())
                .await
                .expect("bind host"),
        );
        let viewer_ep = Arc::new(
            IrohTransportEndpoint::bind(EndpointConfig::loopback())
                .await
                .expect("bind viewer"),
        );
        let host_config = HostSessionConfig {
            host_name: "fallback-desktop-host".to_owned(),
            host_os: current_device_os(),
            capabilities: h264_software_caps(),
            displays: vec![DisplayDescriptor {
                width: 2240,
                height: 1400,
                ..DisplayDescriptor::default()
            }],
            default_profile: StreamProfile::balanced(),
        };
        let policy = AccessPolicy {
            default_access_mode: access_mode,
            ..AccessPolicy::default()
        };
        let host_orch = Arc::new(
            HostSessionOrchestrator::new(
                policy,
                host_config,
                Arc::new(DefaultHostAuthVerifier),
                vdd_port,
            )
            .expect("host orch"),
        );
        let pin = host_orch
            .rotate_temporary_pin([2, 4, 6, 8, 1, 3, 5, 7], Utc::now(), 300, false)
            .expect("pin")
            .code()
            .to_owned();

        let mut deps = HostRuntimeDeps::production(
            Arc::clone(&host_ep),
            Arc::clone(&host_orch),
            Arc::new(FileTransferService::new()),
            None,
            vec![AcceptanceDesktopCapturer::display_info(320, 240)],
            temp.path().join("dl"),
        );
        deps.system_control = Arc::new(PhysicalLimitPowerControl);
        deps.prefer_hardware_encoder = false;
        deps.prefer_vram_zero_copy = false;
        deps.enable_audio_capture = false;
        deps.use_paired_capture_and_input = false;
        deps.capturer_builder =
            Arc::new(|_, _| Ok(Box::new(AcceptanceDesktopCapturer::new(320, 240))));
        deps.injector_builder = Arc::new(|_| Ok(Box::new(TinyInjector)));
        let host_svc = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);

        let viewer = LiveViewerSession::create(ViewerSessionInit {
            device_name: "fallback-desktop-host".to_owned(),
            runtime: tokio::runtime::Handle::current(),
            endpoint: Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
            request: ViewerConnectRequest {
                target: host_ep.local_peer_address().expect("host addr"),
                device_id: None,
                access_mode,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities: h264_software_caps(),
                client_name: "fallback-viewer".to_owned(),
                client_os: current_device_os(),
            },
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: None,
            diagnostics_dir: temp.path().to_path_buf(),
            prefer_hardware_decoder: false,
            enable_audio_playback: false,
        })
        .expect("create viewer");
        let snap = viewer
            .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
            .await
            .expect("connect");
        assert_eq!(snap.phase, SessionPhase::Streaming);
        let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));
        Self {
            _temp: temp,
            host_ep,
            viewer_ep,
            host_svc,
            viewer,
            bridge,
        }
    }

    /// 在有界超时内轮询桥接队列等待指定类型的 `SystemControlAck`。
    async fn wait_for_ack(&self, expected_kind: SystemControlKind) -> SystemControlAck {
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            if let Some(ack) = self
                .bridge
                .poll_system_control_acks()
                .into_iter()
                .find(|a| a.action == expected_kind)
            {
                return ack;
            }
            assert!(Instant::now() < deadline, "等待 {expected_kind:?} 回执超时");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// 有界优雅回收测试会话与双端 Iroh 传输节点。
    async fn teardown(self) {
        let sd = ShutdownDeadline::from_timeout(Duration::from_secs(4));
        let _ = self.viewer.disconnect_and_stop("test done", sd).await;
        self.host_svc.shutdown(sd).await.expect("shutdown host_svc");
        self.viewer_ep.shutdown(sd.as_instant()).await.expect("vep");
        self.host_ep.shutdown(sd.as_instant()).await.expect("hep");
    }
}

/// 验证桌面被控端收到超物理上限 `SetDisplayMode` 时：
/// 1) 无虚拟屏驱动时返回干净人性化中文说明，绝不裸露 `physical_display_mode_mismatch`；
/// 2) 观看模式调用 `DesktopSessionBridge::request_input_elevation` 诚实回发 `InputElevationRequired(accepted=false)`；
/// 3) 有虚拟屏驱动时自动挂载独占超级屏（`refresh_hz.max(60)`）并返回成功回执，随后 `RestoreDisplays` 完整还原。
#[tokio::test]
async fn desktop_host_set_display_mode_mismatch_falls_back_to_super_screen_or_clean_chinese_hint() {
    // 场景 A：未启用虚拟屏驱动返回人性化引导
    let h_a = DesktopLoopbackHarness::start(None, AccessMode::FullControl).await;
    h_a.bridge
        .set_display_mode(0, 3840, 2160, 60)
        .expect("send set_display_mode");
    let rejected_ack = h_a.wait_for_ack(SystemControlKind::DisplayMode).await;
    assert!(!rejected_ack.accepted);
    let rejected_detail = rejected_ack.detail.unwrap_or_default();
    assert_eq!(rejected_detail, PHYSICAL_DISPLAY_FALLBACK_USER_HINT);
    assert!(!rejected_detail.contains(PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE));
    h_a.teardown().await;

    // 场景 B：观看模式请求远程高权限接管时不弹 UAC、通过 poll_system_control_acks 回传中文拒绝详情且不误置 uac_warning
    let h_vo = DesktopLoopbackHarness::start(None, AccessMode::ViewOnly).await;
    assert!(!h_vo.viewer.uac_warning());
    h_vo.bridge
        .request_input_elevation()
        .expect("send request_input_elevation");
    let elev_ack = h_vo
        .wait_for_ack(SystemControlKind::InputElevationRequired)
        .await;
    assert!(!elev_ack.accepted);
    assert!(elev_ack.detail.unwrap_or_default().contains("观看模式"));
    assert!(!h_vo.viewer.uac_warning());
    h_vo.teardown().await;

    // 场景 C：已挂载虚拟屏驱动 -> 自动无感回退独占超级屏 -> RestoreDisplays 自动还原闭环
    let vdd = Arc::new(RecordingVirtualDisplayPort::default());
    let h_b = DesktopLoopbackHarness::start(
        Some(Arc::clone(&vdd) as Arc<dyn VirtualDisplayPort>),
        AccessMode::FullControl,
    )
    .await;
    h_b.bridge
        .set_display_mode(0, 3840, 2160, 0)
        .expect("send adaptive set_display_mode");
    let fb_ack = h_b.wait_for_ack(SystemControlKind::DisplayMode).await;
    assert!(
        fb_ack.accepted,
        "启用虚拟屏驱动后超级屏回退必须成功：{fb_ack:?}"
    );

    let recorded_specs = vdd.specs.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert_eq!(recorded_specs.len(), 1);
    let spec = &recorded_specs[0];
    assert_eq!((spec.width, spec.height, spec.refresh_hz), (3840, 2160, 60));
    assert!(spec.make_primary);
    assert_eq!(spec.mode, VirtualDisplayMode::SuperScreenExclusive);

    h_b.bridge
        .restore_physical_displays()
        .expect("restore displays");
    assert!(
        h_b.wait_for_ack(SystemControlKind::RestoreDisplays)
            .await
            .accepted
    );
    assert!(vdd.restores.load(Ordering::SeqCst) >= 1);
    h_b.teardown().await;
}
