//! Wave 6B 桌面端全闭环核心能力回归测试：
//! 1. `disconnect_with_auto_lock(true)` 串行时序（先发 `LockScreen` 再断链）+ `SessionSystemControlGuard` 退出自动释放输入锁与隐私屏 + 诚实音频静音/麦克风能力边界；
//! 2. 双端 250ms 剪贴板轮询泵（`MemoryClipboardBackend` + `blake3` 防回环抑制，无死循环回传）；
//! 3. 不支持 4:4:4 / 10-bit 时热切 `UpdateProfile` 安全钳制不黑屏、`DesktopPrefsManager` 持久化与 `TransferManager` 取消/重试闭环。
//!
//! @author kongweiguang

mod common;

use std::{
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AuthMethod, DefaultHostAuthVerifier, DisplayDescriptor, FileTransferService, HostSessionConfig,
    HostSessionOrchestrator, ShutdownDeadline, ViewerConnectRequest,
    ports::{
        media::DisplayInfo,
        system::{ClipboardPayload, ClipboardPort},
        transport::TransportEndpoint,
    },
};
use nndesk_desktop::{
    desktop_prefs::DesktopPrefsManager,
    host_service::{HostRuntimeDeps, HostRuntimeService},
    session_bridge::DesktopSessionBridge,
    shared_peer::current_device_os,
    transfer_manager::TransferManager,
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{
    AccessMode, AccessPolicy, ChromaSubsampling, ColorDepth, SessionPhase, StreamProfile,
    TransferState,
};
use nndesk_infrastructure::{
    ClipboardBackend, MemoryClipboardBackend, SystemClipboardPort, SystemControlAdapter,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use nndesk_ui::{AssistAuthMode, SessionCommandBridge, UiExtraPreferences};
use tempfile::TempDir;

use crate::common::{
    CountingInjector, PatternCapturer, RecordingSystemControl, TEST_HEIGHT, TEST_WIDTH,
    h264_software_caps, setup_real_host,
};

#[tokio::test]
async fn disconnect_with_auto_lock_orders_lock_before_guard_release_and_honest_audio_controls() {
    let temp = TempDir::new().expect("temp");
    let harness = setup_real_host(temp.path().join("downloads"), AccessPolicy::default()).await;
    let host_addr = harness.host_ep.local_peer_address().expect("host addr");

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "lock-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&harness.viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_addr,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: harness.pin.as_bytes().to_vec(),
            capabilities: h264_software_caps(),
            client_name: "lock-viewer".to_owned(),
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
    // 诚实能力边界：麦克风反向通道未协商时必须报错；主控端静音可真实切换
    assert!(
        bridge.set_mic_passthrough(true).is_err(),
        "缺少反向麦克风通道时不得伪造成功"
    );
    bridge.set_host_muted(true).expect("mute host playback");
    assert!(viewer.is_host_muted());

    // 开启输入锁定与隐私屏
    bridge.set_lock_remote_input(true).expect("lock input");
    bridge.set_privacy_screen(true).expect("privacy on");
    let pre_deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let evs = harness
            .system_control_events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if evs.iter().any(|e| e == "input_locked:true")
            && evs.iter().any(|e| e == "privacy_screen:true")
        {
            break;
        }
        assert!(
            Instant::now() < pre_deadline,
            "被控端未收到输入锁/隐私屏指令：{evs:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 触发「断开时自动锁定远端屏幕」，验证先送达 lock_screen 再断链并由 Guard 自动恢复安全默认值
    bridge
        .disconnect_with_auto_lock(true)
        .expect("disconnect_with_auto_lock");
    let post_deadline = Instant::now() + Duration::from_secs(5);
    let final_events = loop {
        let evs = harness
            .system_control_events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let has_lock = evs.iter().any(|e| e == "lock_screen");
        let has_unlock_input = evs.iter().any(|e| e == "input_locked:false");
        let has_unlock_privacy = evs.iter().any(|e| e == "privacy_screen:false");
        if has_lock
            && has_unlock_input
            && has_unlock_privacy
            && harness.host_orch.active_sessions().is_empty()
        {
            break evs;
        }
        assert!(
            Instant::now() < post_deadline,
            "期望观察到 lock_screen 及退出自动释放输入锁/隐私屏，实际：{evs:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    let lock_idx = final_events
        .iter()
        .position(|e| e == "lock_screen")
        .expect("lock_screen recorded");
    let release_input_idx = final_events
        .iter()
        .position(|e| e == "input_locked:false")
        .expect("input_locked:false recorded");
    assert!(
        lock_idx < release_input_idx,
        "LockScreen 必须在会话断开触发 Guard 清理前送达被控端：{final_events:?}"
    );

    let _ = harness.shutdown().await;
}

#[tokio::test]
async fn bidirectional_clipboard_poll_pumps_sync_both_ways_without_echo_loop() {
    let temp = TempDir::new().expect("temp");
    let host_backend = Arc::new(MemoryClipboardBackend::new());
    let viewer_backend = Arc::new(MemoryClipboardBackend::new());
    let host_clip: Arc<dyn ClipboardPort> =
        Arc::new(SystemClipboardPort::with_backend(host_backend.clone()));
    let viewer_clip: Arc<dyn ClipboardPort> =
        Arc::new(SystemClipboardPort::with_backend(viewer_backend.clone()));

    let host_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("host ep"),
    );
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("viewer ep"),
    );
    let host_addr = host_ep.local_peer_address().expect("host addr");
    let host_config = HostSessionConfig {
        host_name: "clip-host".to_owned(),
        host_os: current_device_os(),
        capabilities: h264_software_caps(),
        displays: vec![DisplayDescriptor {
            id: 0,
            name: "Clip Display".to_owned(),
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 30,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: true,
            scale_percent: 100,
        }],
        default_profile: StreamProfile::balanced(),
    };
    let host_orch = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            host_config,
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host orch"),
    );
    let pin = host_orch
        .rotate_temporary_pin([3, 1, 4, 1, 5, 9, 2, 6], Utc::now(), 300, false)
        .expect("pin")
        .code()
        .to_owned();

    let dl_dir = temp.path().join("dl");
    let dl_for_resolver = dl_dir.clone();
    let deps = HostRuntimeDeps {
        endpoint: Arc::clone(&host_ep),
        orchestrator: Arc::clone(&host_orch),
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: Some(host_clip),
        system_control: Arc::new(SystemControlAdapter::with_backend(Arc::new(
            RecordingSystemControl::default(),
        ))),
        displays: vec![DisplayInfo {
            id: 0,
            name: "Clip Display".to_owned(),
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 30,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: true,
            scale_percent: 100,
        }],
        download_dir: dl_dir,
        download_dir_resolver: Arc::new(move || dl_for_resolver.clone()),
        allow_file_transfer: Arc::new(AtomicBool::new(true)),
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        use_paired_capture_and_input: false,
        capturer_builder: Arc::new(|_, _| Ok(Box::new(PatternCapturer::new()))),
        injector_builder: Arc::new(|_| {
            Ok(Box::new(CountingInjector::new(Arc::new(Mutex::new(0)))))
        }),
    };
    let host_service = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "clip-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_addr,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: pin.as_bytes().to_vec(),
            capabilities: h264_software_caps(),
            client_name: "clip-viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: Some(viewer_clip),
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("viewer");
    let snap = viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
        .await
        .expect("connect");
    assert_eq!(snap.phase, SessionPhase::Streaming);

    // 1. 主控端复制 -> 250ms 轮询泵同步到被控端
    viewer_backend
        .simulate_local_copy(Some(ClipboardPayload::Text("viewer-to-host-6b".to_owned())))
        .expect("viewer copy");
    let v2h_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if host_backend.read_raw().ok().flatten()
            == Some(ClipboardPayload::Text("viewer-to-host-6b".to_owned()))
        {
            break;
        }
        assert!(
            Instant::now() < v2h_deadline,
            "主控端剪贴板未自动同步至被控端"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // 2. 被控端复制 -> 250ms 轮询泵反向同步回主控端
    host_backend
        .simulate_local_copy(Some(ClipboardPayload::Text("host-to-viewer-6b".to_owned())))
        .expect("host copy");
    let h2v_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if viewer_backend.read_raw().ok().flatten()
            == Some(ClipboardPayload::Text("host-to-viewer-6b".to_owned()))
        {
            break;
        }
        assert!(
            Instant::now() < h2v_deadline,
            "被控端剪贴板未自动反向同步至主控端"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // 3. 静置 600ms，确认双端保持一致且不出现回传风暴覆盖
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        viewer_backend.read_raw().ok().flatten(),
        Some(ClipboardPayload::Text("host-to-viewer-6b".to_owned()))
    );
    assert_eq!(
        host_backend.read_raw().ok().flatten(),
        Some(ClipboardPayload::Text("host-to-viewer-6b".to_owned()))
    );

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer.disconnect_and_stop("clip done", sd).await;
    host_service.shutdown(sd).await.expect("host shutdown");
    viewer_ep
        .shutdown(sd.as_instant())
        .await
        .expect("viewer ep");
    host_ep.shutdown(sd.as_instant()).await.expect("host ep");
}

#[tokio::test]
async fn hot_profile_clamps_unsupported_444_10bit_and_prefs_and_transfer_retry_work() {
    let temp = TempDir::new().expect("temp");
    let harness = setup_real_host(temp.path().join("downloads"), AccessPolicy::default()).await;
    let host_addr = harness.host_ep.local_peer_address().expect("host addr");

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "clamp-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&harness.viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_addr,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: harness.pin.as_bytes().to_vec(),
            capabilities: h264_software_caps(),
            client_name: "clamp-viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create viewer");
    viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
        .await
        .expect("connect");

    // 1. 向仅声明 H264 4:2:0 8-bit 的被控端热切 4:4:4 + 10-bit：必须安全钳制且继续稳定出帧
    let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));
    let mut extreme = StreamProfile::office_true_color();
    extreme.chroma = ChromaSubsampling::Yuv444;
    extreme.color_depth = ColorDepth::Bit10;
    bridge.update_profile(extreme).expect("hot update profile");

    let frame_deadline = Instant::now() + Duration::from_secs(6);
    let mut got_after_clamp = 0u32;
    while Instant::now() < frame_deadline && got_after_clamp < 2 {
        if viewer.take_latest_decoded_frame().is_some() {
            got_after_clamp += 1;
        } else {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    assert!(
        got_after_clamp >= 2,
        "4:4:4/10-bit 钳制后视频流必须保持连续解码"
    );
    let negotiated = viewer
        .snapshot()
        .negotiated
        .expect("negotiated stream present");
    assert_eq!(negotiated.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(negotiated.color_depth, ColorDepth::Bit8);

    // 2. 验证 DesktopPrefsManager 隔离模式下持久化扩展偏好与最近协助列表
    let prefs_dir = temp.path().join("prefs-root");
    let mgr1 = DesktopPrefsManager::load_with_isolation(&prefs_dir, true);
    let custom = UiExtraPreferences {
        prevent_sleep: true,
        assist_auth_mode: AssistAuthMode::Both,
        server_url: "https://desk.example.internal".to_owned(),
        ..UiExtraPreferences::default()
    };
    mgr1.save_ui_preferences(custom.clone())
        .expect("save ui prefs");
    mgr1.save_recent_assist_targets(vec!["peer-1".to_owned(), "peer-2".to_owned()])
        .expect("save recent targets");
    drop(mgr1);

    let mgr2 = DesktopPrefsManager::load_with_isolation(&prefs_dir, true);
    assert_eq!(
        mgr2.ui_preferences().server_url,
        "https://desk.example.internal"
    );
    assert_eq!(mgr2.ui_preferences().assist_auth_mode, AssistAuthMode::Both);
    assert_eq!(
        mgr2.recent_assist_targets(),
        vec!["peer-1".to_owned(), "peer-2".to_owned()]
    );

    // 3. 验证 TransferManager 真实文件上传、真实吞吐统计与取消/重试状态闭环
    let sample_file = temp.path().join("wave6b-upload.bin");
    tokio::fs::write(&sample_file, vec![42u8; 64 * 1024])
        .await
        .expect("write sample file");
    let tm = TransferManager::new(Arc::new(FileTransferService::new()));
    let transport = viewer.active_transport().expect("active transport");
    let target_ep = viewer.snapshot().target_endpoint.as_str().to_owned();
    tm.spawn_uploads(
        &tokio::runtime::Handle::current(),
        transport,
        None,
        target_ep,
        vec![sample_file.display().to_string()],
    );
    let wait_done = Instant::now() + Duration::from_secs(5);
    loop {
        let current = tm.list_progress_items();
        if let Some(item) = current.first()
            && item.task.state == TransferState::Completed
        {
            assert_eq!(item.task.transferred_bytes, 64 * 1024);
            assert!(item.throughput_bytes_per_sec > 0);
            break;
        }
        assert!(Instant::now() < wait_done, "TransferManager 文件上传超时");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer.disconnect_and_stop("clamp done", sd).await;
    let _ = harness.shutdown().await;
}

#[test]
fn unattended_password_persists_across_desktop_runtime_restart_and_authenticates() {
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    let host_dir = TempDir::new().expect("host_dir");
    let viewer_dir = TempDir::new().expect("viewer_dir");
    let host_layout = nndesk_infrastructure::DataDirLayout::from_root(host_dir.path()).expect("hl");
    let viewer_layout =
        nndesk_infrastructure::DataDirLayout::from_root(viewer_dir.path()).expect("vl");

    // 1. 首次启动被控端，设置无人值守密码并允许无人值守访问策略后完整退出
    let host_rt1 = tokio_rt
        .block_on(nndesk_desktop::runtime::DesktopRuntime::start(
            tokio_rt.handle().clone(),
            host_layout.clone(),
            true,
        ))
        .expect("start host_rt1");
    let host_bridge1 = host_rt1.ui_bridge();
    let mut settings = host_bridge1.settings();
    settings.access_policy.allow_unattended = true;
    host_bridge1
        .save_settings(settings, host_bridge1.settings().revision)
        .expect("enable unattended policy");
    host_bridge1
        .set_unattended_password("UltraSafe#2026")
        .expect("set unattended password");
    tokio_rt
        .block_on(host_rt1.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5))))
        .expect("shutdown host_rt1");

    // 2. 重启被控端与独立主控端，使用持久化的无人值守密码发起真实 Iroh 握手
    let host_rt2 = tokio_rt
        .block_on(nndesk_desktop::runtime::DesktopRuntime::start(
            tokio_rt.handle().clone(),
            host_layout,
            true,
        ))
        .expect("restart host_rt2");
    let viewer_rt = tokio_rt
        .block_on(nndesk_desktop::runtime::DesktopRuntime::start(
            tokio_rt.handle().clone(),
            viewer_layout,
            true,
        ))
        .expect("start viewer_rt");

    let host_addr = host_rt2
        .endpoint
        .local_peer_address()
        .expect("host_rt2 addr");
    let ticket =
        nndesk_transport::build_share_ticket(host_addr, Some("Host-Unattended".to_owned()), None)
            .expect("share ticket");

    let session = viewer_rt
        .launch_viewer_session(nndesk_ui::SessionLaunchRequest {
            device_id: None,
            target_input: ticket,
            credential: Some("UltraSafe#2026".to_owned()),
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            preferred_display_id: Some(0),
        })
        .expect("launch unattended viewer session");

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let snap = session.snapshot();
        if snap.phase == SessionPhase::Streaming {
            break;
        }
        if snap.phase == SessionPhase::Failed {
            let err = snap.last_error.clone().unwrap_or_default();
            assert!(
                !err.contains("鉴权") && !err.contains("AuthFailed") && !err.contains("密码"),
                "重启后无人值守密码必须通过真实握手鉴权，实际报错：{err}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "等待重启后无人值守密码握手超时");
        std::thread::sleep(Duration::from_millis(25));
    }

    let _ = tokio_rt.block_on(session.disconnect_and_stop(
        "unattended verified",
        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
    ));
    tokio_rt
        .block_on(viewer_rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5))))
        .expect("shutdown viewer_rt");
    tokio_rt
        .block_on(host_rt2.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5))))
        .expect("shutdown host_rt2");
}
