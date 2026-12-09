//! 桌面内嵌被控端可热切换系统环回声卡的 Opus 音频采集与 Plane 1 Datagram 发送泵（`host_pumps_aux` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::ports::media::AudioFrame;
use nndesk_media::{AudioCapturerFactory, has_audio_capture_endpoint};
use nndesk_protocol::DatagramPacket;
use nndesk_transport::IrohPeerTransport;
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::host_ext_handlers::WebRtcSessionSlot;

/// 生成可热切换系统环回声卡的 Opus 音频采集与 Plane 1 Datagram 发送泵（优先走活跃 WebRTC P2P `nndesk-media`）。
pub(crate) fn spawn_audio_tx_task(
    peer_audio: Arc<IrohPeerTransport>,
    webrtc_slot: WebRtcSessionSlot,
    audio_enabled: Arc<AtomicBool>,
    selected_output_device: Arc<Mutex<Option<String>>>,
    rebind_notify: Arc<Notify>,
    session_cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if !has_audio_capture_endpoint() {
            debug!("当前平台无可用系统环回音频采集端点，跳过音频发送泵");
            return;
        }
        let mut idle_tick = tokio::time::interval(Duration::from_millis(200));
        loop {
            if session_cancel.is_cancelled() {
                break;
            }
            if !audio_enabled.load(Ordering::Relaxed) {
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = rebind_notify.notified() => continue,
                    _ = idle_tick.tick() => continue,
                }
            }

            let Ok(mut capturer) = AudioCapturerFactory::create_system_loopback() else {
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            };
            if let Some(ref dev) = *selected_output_device
                .lock()
                .unwrap_or_else(|p| p.into_inner())
            {
                let _ = capturer.select_device(Some(dev.as_str()));
            }
            let audio_stop = session_cancel.child_token();
            let (tx, mut rx) = tokio::sync::mpsc::channel::<AudioFrame>(8);
            let c_audio = audio_stop.clone();
            let enabled_cap = Arc::clone(&audio_enabled);
            let cap_handle = tokio::task::spawn_blocking(move || {
                while !c_audio.is_cancelled() && enabled_cap.load(Ordering::Relaxed) {
                    match capturer.capture_next(20) {
                        Ok(Some(f)) => {
                            if tx.blocking_send(f).is_err() {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
            });
            let mut fatal_send = false;
            while audio_enabled.load(Ordering::Relaxed) {
                tokio::select! {
                    _ = audio_stop.cancelled() => break,
                    _ = rebind_notify.notified() => break,
                    maybe = rx.recv() => match maybe {
                        Some(frame) => {
                            let pkt = DatagramPacket::OpusAudio {
                                seq: frame.seq,
                                timestamp_us: frame.timestamp_us,
                                channels: frame.channels,
                                frame_ms: frame.frame_ms,
                                payload: frame.payload,
                            };
                            if webrtc_slot
                                .send_datagram_prefer_p2p(&peer_audio, &pkt)
                                .await
                                .is_err()
                            {
                                fatal_send = true;
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
            audio_stop.cancel();
            drop(rx);
            let _ = tokio::time::timeout(Duration::from_millis(500), cap_handle).await;
            if fatal_send {
                return;
            }
        }
    })
}
