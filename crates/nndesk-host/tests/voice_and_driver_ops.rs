//! 无头被控端虚拟麦克风同家族配对与防静默公放外置集成测试。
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
use nndesk_domain::AudioDeviceBrief;
use nndesk_host::open_paired_virtual_mic_with;
use nndesk_media::{PairedVirtualMicRoute, VirtualAudioFamily};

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
            name: "CABLE Output (VB-Audio Virtual Cable)".to_owned(),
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
fn missing_paired_virtual_mic_rejects_without_opening_speaker() {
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

/// 验证存在成对虚拟声卡时打开同家族渲染端，并精确传递配对的 `capture_device_id` 切换默认麦。
#[test]
fn paired_virtual_mic_opens_matched_render_and_switches_paired_capture_id() {
    let ep = Arc::new(RecordingAudioEndpoint::default());
    let ep_port: Arc<dyn AudioEndpointPort> = ep.clone();
    let route = PairedVirtualMicRoute {
        family: VirtualAudioFamily::VbCable,
        render_device_id: "wasapi-render-vb".to_owned(),
        render_device_name: "CABLE Input (VB-Audio Virtual Cable)".to_owned(),
        capture_device_id: "wasapi-capture-vb".to_owned(),
        capture_device_name: "CABLE Output (VB-Audio Virtual Cable)".to_owned(),
    };
    let res = open_paired_virtual_mic_with(
        Some("VB-Audio"),
        Some(&ep_port),
        |pref| {
            assert_eq!(pref, Some("VB-Audio"));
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

    assert_eq!(res.0.opened_render, "CABLE Input (VB-Audio Virtual Cable)");
    assert!(res.1.contains("VB-Cable"));
    let selectors = ep.activated_selectors.lock().unwrap().clone();
    assert_eq!(selectors, vec![Some("wasapi-capture-vb".to_owned())]);
}
