//! 桌面端虚拟麦克风配对拒公放、主控端双模式采集防误停与外设驱动桥接映射外置集成测试。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use nndesk_application::{
    AppError, AudioEndpointPort,
    ports::media::{AudioFrame, AudioPlayer},
};
use nndesk_desktop::{
    host_control::open_paired_virtual_mic_with,
    ui_bridge::{
        map_driver_health_to_snapshot, sync_host_capabilities_from_driver_report,
        validate_external_driver_url,
    },
    viewer_session::should_keep_local_mic_capture,
};
use nndesk_domain::AudioDeviceBrief;
use nndesk_infrastructure::{
    DriverHealthReport, VB_CABLE_OFFICIAL_URL, VirtualAudioDriverHealth,
    VirtualDisplayDriverHealth,
};
use nndesk_media::{PairedVirtualMicRoute, VirtualAudioFamily};
use nndesk_protocol::HostPlatformCapabilities;
use nndesk_ui::DriverReadiness;

struct StubPlayer {
    opened_render: String,
}

impl AudioPlayer for StubPlayer {
    fn play(&mut self, _frame: &AudioFrame) -> Result<(), AppError> {
        Ok(())
    }

    fn set_muted(&mut self, _muted: bool) {}

    fn set_volume(&mut self, _volume: f32) {}
}

#[derive(Default)]
struct RecordingAudioEndpoint {
    activated_selectors: Mutex<Vec<Option<String>>>,
    restore_calls: AtomicUsize,
}

impl AudioEndpointPort for RecordingAudioEndpoint {
    fn list_output_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    fn list_input_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    fn activate_virtual_mic_as_default(
        &self,
        preferred_device_id: Option<&str>,
    ) -> Result<Option<AudioDeviceBrief>, AppError> {
        self.activated_selectors
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(preferred_device_id.map(str::to_owned));
        Ok(Some(AudioDeviceBrief {
            id: preferred_device_id.unwrap_or_default().to_owned(),
            name: "Steam Streaming Microphone".to_owned(),
            is_default: true,
            is_virtual: true,
        }))
    }

    fn restore_original_default_mic(&self) -> Result<bool, AppError> {
        self.restore_calls.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }

    fn recover_stale_endpoint_on_startup(&self) -> Result<bool, AppError> {
        Ok(false)
    }
}

/// 验证缺失成对虚拟声卡时严格返回 `Ok(None)`，绝不触发播放器打开（杜绝静默物理扬声器公放）。
#[test]
fn desktop_missing_paired_virtual_mic_rejects_without_opening_speaker() {
    let ep = Arc::new(RecordingAudioEndpoint::default());
    let ep_port: Arc<dyn AudioEndpointPort> = ep.clone();
    let opened = AtomicUsize::new(0);
    let res = open_paired_virtual_mic_with(
        None,
        Some(&ep_port),
        |_| None,
        |name| {
            opened.fetch_add(1, Ordering::SeqCst);
            Ok(StubPlayer {
                opened_render: name.to_owned(),
            })
        },
    );
    assert!(matches!(res, Ok(None)));
    assert_eq!(opened.load(Ordering::SeqCst), 0);
    assert!(ep.activated_selectors.lock().unwrap().is_empty());
}

/// 验证成对虚拟声卡严格按同家族渲染端打开播放器，并传递配对的 `capture_device_id` 切换默认麦。
#[test]
fn desktop_paired_virtual_mic_opens_matched_render_and_switches_capture_id() {
    let ep = Arc::new(RecordingAudioEndpoint::default());
    let ep_port: Arc<dyn AudioEndpointPort> = ep.clone();
    let route = PairedVirtualMicRoute {
        family: VirtualAudioFamily::SteamStreaming,
        render_device_id: "wasapi-render-steam".to_owned(),
        render_device_name: "Steam Streaming Microphone (Render)".to_owned(),
        capture_device_id: "wasapi-capture-steam".to_owned(),
        capture_device_name: "Steam Streaming Microphone".to_owned(),
    };
    let res = open_paired_virtual_mic_with(
        Some("Steam"),
        Some(&ep_port),
        |pref| {
            assert_eq!(pref, Some("Steam"));
            Some(route.clone())
        },
        |render_name| {
            Ok(StubPlayer {
                opened_render: render_name.to_owned(),
            })
        },
    )
    .expect("paired open should succeed")
    .expect("route should be present");

    assert_eq!(res.0.opened_render, "Steam Streaming Microphone (Render)");
    assert!(res.1.contains("Steam 虚拟声卡"));
    let selectors = ep.activated_selectors.lock().unwrap().clone();
    assert_eq!(selectors, vec![Some("wasapi-capture-steam".to_owned())]);
}

/// 验证任一路语音模式处于请求或活跃态时必须保持本地麦克风采集，仅在两路均关闭时才允许停流。
#[test]
fn local_mic_capture_stays_alive_until_both_voice_modes_are_off() {
    assert!(!should_keep_local_mic_capture(false, false, false, false));
    assert!(should_keep_local_mic_capture(true, false, false, false));
    assert!(should_keep_local_mic_capture(false, true, false, false));
    assert!(should_keep_local_mic_capture(false, false, true, false));
    assert!(should_keep_local_mic_capture(false, false, false, true));
    // 互斥切换：虚拟麦关闭但语音对讲已请求/开启时，绝不能停流
    assert!(should_keep_local_mic_capture(false, false, true, true));
    // 互斥切换：语音对讲关闭但虚拟麦仍活跃时，绝不能停流
    assert!(should_keep_local_mic_capture(true, true, false, false));
}

/// 验证 `DriverHealthReport` 全部虚拟屏与虚拟音频状态分支映射准确无误。
#[test]
fn maps_driver_health_variants_to_ui_snapshot_accurately() {
    let ready_report = DriverHealthReport {
        virtual_display: VirtualDisplayDriverHealth::Ready {
            driver_name: "MttVDD".to_owned(),
        },
        virtual_audio: VirtualAudioDriverHealth::Ready {
            family_name: "Steam 虚拟声卡".to_owned(),
            render_device_name: "Steam Streaming Microphone".to_owned(),
            capture_device_name: "Steam Streaming Microphone".to_owned(),
        },
        bundled_vdd_available: true,
        bundled_vdd_dir: Some("C:\\Program Files\\nnDesk\\drivers\\vdd".to_owned()),
        managed_vdd_installed: true,
    };
    let ready_snap = map_driver_health_to_snapshot(&ready_report);
    assert_eq!(ready_snap.virtual_display.readiness, DriverReadiness::Ready);
    assert_eq!(ready_snap.virtual_display.driver_label, "MttVDD");
    assert!(ready_snap.virtual_display.can_install_bundled);
    assert_eq!(ready_snap.virtual_audio.readiness, DriverReadiness::Ready);
    assert_eq!(ready_snap.virtual_audio.driver_label, "Steam 虚拟声卡");
    assert!(!ready_snap.virtual_audio.can_enable_steam_audio);
    assert_eq!(ready_snap.virtual_audio.vb_cable_url, None);

    let actionable_report = DriverHealthReport {
        virtual_display: VirtualDisplayDriverHealth::PermissionRestricted {
            driver_name: "MttVDD".to_owned(),
            detail: "目录不可写".to_owned(),
        },
        virtual_audio: VirtualAudioDriverHealth::SteamDriverAvailable {
            inf_paths: vec!["C:\\Steam\\SteamStreamingSpeakers.inf".to_owned()],
        },
        bundled_vdd_available: true,
        bundled_vdd_dir: Some("C:\\Program Files\\nnDesk\\drivers\\vdd".to_owned()),
        managed_vdd_installed: false,
    };
    let actionable_snap = map_driver_health_to_snapshot(&actionable_report);
    assert_eq!(
        actionable_snap.virtual_display.readiness,
        DriverReadiness::ActionAvailable
    );
    assert_eq!(actionable_snap.virtual_display.detail, "目录不可写");
    assert_eq!(
        actionable_snap.virtual_audio.readiness,
        DriverReadiness::ActionAvailable
    );
    assert!(actionable_snap.virtual_audio.can_enable_steam_audio);
    assert_eq!(
        actionable_snap.virtual_audio.vb_cable_url.as_deref(),
        Some(VB_CABLE_OFFICIAL_URL)
    );

    let missing_report = DriverHealthReport {
        virtual_display: VirtualDisplayDriverHealth::NotInstalled,
        virtual_audio: VirtualAudioDriverHealth::NotConfigured {
            download_url: VB_CABLE_OFFICIAL_URL.to_owned(),
        },
        bundled_vdd_available: false,
        bundled_vdd_dir: None,
        managed_vdd_installed: false,
    };
    let missing_snap = map_driver_health_to_snapshot(&missing_report);
    assert_eq!(
        missing_snap.virtual_display.readiness,
        DriverReadiness::NeedsInstall
    );
    assert!(!missing_snap.virtual_display.can_install_bundled);
    assert_eq!(
        missing_snap.virtual_audio.readiness,
        DriverReadiness::NeedsInstall
    );
    assert!(!missing_snap.virtual_audio.can_enable_steam_audio);
    assert_eq!(
        missing_snap.virtual_audio.vb_cable_url.as_deref(),
        Some(VB_CABLE_OFFICIAL_URL)
    );
}

/// 验证驱动状态刷新能免重启即时更新宿主机能力位，且物理音箱不会伪造虚拟麦克风能力。
#[test]
fn syncs_host_capabilities_live_from_driver_report() {
    let mut caps = HostPlatformCapabilities::default();
    let missing_report = DriverHealthReport {
        virtual_display: VirtualDisplayDriverHealth::NotInstalled,
        virtual_audio: VirtualAudioDriverHealth::NotConfigured {
            download_url: VB_CABLE_OFFICIAL_URL.to_owned(),
        },
        bundled_vdd_available: true,
        bundled_vdd_dir: None,
        managed_vdd_installed: false,
    };
    sync_host_capabilities_from_driver_report(&mut caps, &missing_report, false, true);
    assert!(!caps.supports_virtual_display);
    assert!(!caps.supports_mic_passthrough);
    assert!(caps.supports_voice_intercom);

    let ready_report = DriverHealthReport {
        virtual_display: VirtualDisplayDriverHealth::Ready {
            driver_name: "MttVDD".to_owned(),
        },
        virtual_audio: VirtualAudioDriverHealth::Ready {
            family_name: "VB-Cable 虚拟声卡".to_owned(),
            render_device_name: "CABLE Input".to_owned(),
            capture_device_name: "CABLE Output".to_owned(),
        },
        bundled_vdd_available: true,
        bundled_vdd_dir: None,
        managed_vdd_installed: true,
    };
    sync_host_capabilities_from_driver_report(&mut caps, &ready_report, false, true);
    assert!(caps.supports_virtual_display);
    assert!(caps.supports_mic_passthrough);
    assert!(caps.supports_voice_intercom);
}

/// 验证外部驱动下载 URL 严格拦截非 HTTPS 与含空白/控制字符的非法链接。
#[test]
fn validates_external_driver_urls_strictly_https() {
    assert!(validate_external_driver_url("https://vb-audio.com/Cable/").is_ok());
    assert!(validate_external_driver_url("http://vb-audio.com/Cable/").is_err());
    assert!(validate_external_driver_url("file:///C:/Windows/cmd.exe").is_err());
    assert!(validate_external_driver_url("https://").is_err());
    assert!(validate_external_driver_url("https://vb-audio.com/Cable/ && calc").is_err());
    assert!(validate_external_driver_url("").is_err());
}
