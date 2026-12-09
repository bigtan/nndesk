//! 桌面内嵌被控端 Plane 1 Datagram 接收泵、250ms 双向剪贴板轮询泵与静止感知 ABR 循环（`host_pumps` 辅助子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crossbeam_channel::Receiver;
use nndesk_application::{
    AppError, ControlMessage, SystemControlKind,
    ports::{
        media::{AudioFrame, AudioPlayer, CursorInfo, EncodedFrame, EncoderConfig, InputInjector},
        system::ClipboardPort,
        transport::PeerTransport,
    },
};
use nndesk_domain::AccessMode;
use nndesk_media::{
    AudioCapturerFactory, HostMediaRunner, STREAM_AUDIO_SAMPLE_RATE, has_audio_capture_endpoint,
};
use nndesk_protocol::DatagramPacket;
use nndesk_transport::{AbrController, IrohPeerTransport};
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{host_ext_handlers::WebRtcSessionSlot, shared_peer::now_unix_us};

/// Plane 1（及 WebRTC `nndesk-media`）Datagram 接收泵装配参数包。
pub(crate) struct DatagramRxArgs {
    pub peer_dgram: Arc<IrohPeerTransport>,
    pub webrtc_slot: WebRtcSessionSlot,
    pub webrtc_dgram_rx: mpsc::Receiver<DatagramPacket>,
    pub injector_dgram: Arc<Mutex<Box<dyn InputInjector>>>,
    pub runner_dgram: Arc<Mutex<Option<HostMediaRunner>>>,
    pub mic_enabled_dgram: Arc<AtomicBool>,
    pub intercom_enabled_dgram: Arc<AtomicBool>,
    pub mic_player_dgram: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub input_uipi_blocked: Arc<AtomicBool>,
    pub granted_mode: AccessMode,
    pub cancel_dgram: CancellationToken,
}

/// 生成桌面被控端主屏 Plane 2 零拷贝视频入队泵与 Plane 0 光标形状增量同步泵。
pub(crate) fn spawn_primary_video_and_cursor_bridges(
    peer: &Arc<IrohPeerTransport>,
    subordinate_runners: &super::SubordinateDisplayMap,
    encoded_rx_slot: &Arc<Mutex<Receiver<EncodedFrame>>>,
    cursor_rx_slot: &Arc<Mutex<Receiver<CursorInfo>>>,
    session_cancel: &CancellationToken,
    tasks: &mut Vec<JoinHandle<()>>,
) {
    let video_bridge_cancel = session_cancel.clone();
    let encoded_slot_bridge = Arc::clone(encoded_rx_slot);
    let peer_video = Arc::clone(peer);
    let seq_video = subordinate_runners.clone();
    tasks.push(tokio::task::spawn_blocking(move || {
        while !video_bridge_cancel.is_cancelled() {
            let rx = encoded_slot_bridge
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(frame) => {
                    if let Err(err) = seq_video.send_sequenced_video_frame_owned(
                        &peer_video,
                        frame.header,
                        frame.payload,
                    ) {
                        debug!("被控端发送视频帧结束：{err}");
                        break;
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }));

    let peer_cursor = Arc::clone(peer);
    let cancel_cursor = session_cancel.clone();
    let cursor_slot_tx = Arc::clone(cursor_rx_slot);
    tasks.push(tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(20));
        loop {
            tokio::select! {
                _ = cancel_cursor.cancelled() => break,
                _ = interval.tick() => {
                    let rx = cursor_slot_tx
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clone();
                    while let Ok(cursor) = rx.try_recv() {
                        if let Some(shape) = cursor.shape_update
                            && peer_cursor.send_control(&ControlMessage::CursorShape(shape)).await.is_err()
                        {
                            return;
                        }
                    }
                }
            }
        }
    }));
}

/// 生成单会话 Plane 1 Datagram 接收泵（回传真实 `host_encode_us`，兼容 WebRTC `nndesk-media` 升级后入站包）。
pub(crate) fn spawn_datagram_rx_task(mut args: DatagramRxArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let pkt = tokio::select! {
                _ = args.cancel_dgram.cancelled() => break,
                maybe_p2p = args.webrtc_dgram_rx.recv() => match maybe_p2p {
                    Some(pkt) => pkt,
                    None => match args.peer_dgram.recv_datagram().await {
                        Ok(Some(pkt)) => pkt,
                        Ok(None) | Err(_) => break,
                    },
                },
                received = args.peer_dgram.recv_datagram() => match received {
                    Ok(Some(pkt)) => pkt,
                    Ok(None) | Err(_) => break,
                }
            };
            match pkt {
                DatagramPacket::MouseMove {
                    display_id,
                    x_norm,
                    y_norm,
                    ..
                } if args.granted_mode == AccessMode::FullControl => {
                    let res = {
                        let mut inj = args
                            .injector_dgram
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        inj.inject_mouse_move(display_id, x_norm, y_norm)
                    };
                    sync_uipi_blocked_edge(&args.peer_dgram, &args.input_uipi_blocked, res);
                }
                DatagramPacket::MouseRelative { dx, dy, .. }
                    if args.granted_mode == AccessMode::FullControl =>
                {
                    let res = {
                        let mut inj = args
                            .injector_dgram
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        inj.inject_mouse_relative(dx, dy)
                    };
                    sync_uipi_blocked_edge(&args.peer_dgram, &args.input_uipi_blocked, res);
                }
                DatagramPacket::MicAudio {
                    seq,
                    timestamp_us,
                    channels,
                    frame_ms,
                    payload,
                } if args.granted_mode == AccessMode::FullControl
                    && (args.mic_enabled_dgram.load(Ordering::Relaxed)
                        || args.intercom_enabled_dgram.load(Ordering::Relaxed)) =>
                {
                    let frame = AudioFrame {
                        seq,
                        timestamp_us,
                        sample_rate: STREAM_AUDIO_SAMPLE_RATE,
                        channels,
                        frame_ms,
                        payload,
                    };
                    let mut guard = args
                        .mic_player_dgram
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if let Some(player) = guard.as_mut() {
                        let _ = player.play(&frame);
                    }
                }
                DatagramPacket::TelemetryPing { seq, client_ts_us } => {
                    let host_encode_us = args
                        .runner_dgram
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .map_or(0, |r| r.stats().last_encode_time_us);
                    let pong = DatagramPacket::TelemetryPong {
                        seq,
                        client_ts_us,
                        host_rx_us: now_unix_us(),
                        host_encode_us,
                    };
                    let _ = args
                        .webrtc_slot
                        .send_datagram_prefer_p2p(&args.peer_dgram, &pong)
                        .await;
                }
                _ => {}
            }
        }
    })
}

/// 非阻塞保序同步被控端输入注入的 UIPI 提权拦截态：通过连接级 FIFO 控制队列在状态边沿上报一次通知，
/// 杜绝 Plane 1 Datagram 接收循环阻塞、边沿乱序与无界任务堆积。
fn sync_uipi_blocked_edge(
    peer: &IrohPeerTransport,
    uipi_blocked: &AtomicBool,
    result: Result<(), AppError>,
) {
    match result {
        Ok(()) => {
            if uipi_blocked.swap(false, Ordering::AcqRel) {
                let _ = peer.try_enqueue_control(ControlMessage::SystemControlAck {
                    action: SystemControlKind::InputElevationRequired,
                    accepted: true,
                    detail: None,
                });
            }
        }
        Err(AppError::PermissionDenied(reason)) => {
            if !uipi_blocked.swap(true, Ordering::AcqRel) {
                let _ = peer.try_enqueue_control(ControlMessage::SystemControlAck {
                    action: SystemControlKind::InputElevationRequired,
                    accepted: false,
                    detail: Some(reason),
                });
            }
        }
        Err(_) => {}
    }
}

/// 被控端剪贴板变化轮询发送泵参数包。
pub(crate) struct ClipboardTxArgs {
    pub clipboard: Arc<dyn ClipboardPort>,
    pub system_clipboard: Option<Arc<nndesk_infrastructure::SystemClipboardPort>>,
    pub orchestrator: Arc<nndesk_application::HostSessionOrchestrator>,
    pub session_id: nndesk_domain::SessionId,
    pub allow_file_transfer: Arc<AtomicBool>,
    pub peer_clip: Arc<IrohPeerTransport>,
    pub webrtc_slot: WebRtcSessionSlot,
    pub clip_enabled: Arc<AtomicBool>,
    pub cancel_clip: CancellationToken,
}

/// 生成 250ms 被控端剪贴板变化轮询发送泵（同时检测普通文件复制并向支持 `FEAT_REMOTE_FILE_OFFER` 的主控端下发 `RemoteFilesOffered`）。
pub(crate) fn spawn_clipboard_tx_task(args: ClipboardTxArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut last_polled_seq: Option<u64> = None;
        let mut last_sent_digest: Option<blake3::Hash> = None;
        let mut next_offer_id = 1_u64;
        loop {
            tokio::select! {
                _ = args.cancel_clip.cancelled() => break,
                _ = interval.tick() => {
                    if !args.clip_enabled.load(Ordering::Relaxed) {
                        continue;
                    }
                    let seq_before = args.clipboard.change_sequence();
                    if seq_before.is_some() && seq_before == last_polled_seq {
                        continue;
                    }
                    if let Some(ref sys_clip) = args.system_clipboard
                        && args.allow_file_transfer.load(Ordering::Relaxed)
                        && args.orchestrator.peer_capabilities_ext(args.session_id)
                            .is_some_and(|ext| ext.supports(nndesk_protocol::FEAT_REMOTE_FILE_OFFER))
                    {
                        let sc = Arc::clone(sys_clip);
                        if let Ok(Some(files)) = tokio::task::spawn_blocking(move || {
                            crate::host_net_diag::collect_offered_clipboard_files(&sc)
                        }).await {
                            let offer_id = next_offer_id;
                            next_offer_id = next_offer_id.saturating_add(1);
                            if args.webrtc_slot
                                .send_control_prefer_p2p(&args.peer_clip, &ControlMessage::RemoteFilesOffered { offer_id, files })
                                .await
                                .is_err()
                            {
                                break;
                            }
                            last_polled_seq = seq_before;
                            continue;
                        }
                    }
                    match args.clipboard.read().await {
                        Ok(Some(payload)) => {
                            let mut hasher = blake3::Hasher::new();
                            match &payload {
                                nndesk_application::ports::system::ClipboardPayload::Text(text) => {
                                    hasher.update(b"T:");
                                    hasher.update(text.as_bytes());
                                }
                                nndesk_application::ports::system::ClipboardPayload::ImagePng(
                                    png,
                                ) => {
                                    hasher.update(b"I:");
                                    hasher.update(png);
                                }
                            }
                            let digest = Some(hasher.finalize());
                            if digest == last_sent_digest {
                                last_polled_seq = seq_before;
                                continue;
                            }
                            if args.webrtc_slot
                                .send_control_prefer_p2p(&args.peer_clip, &ControlMessage::ClipboardUpdate(payload))
                                .await
                                .is_err()
                            {
                                break;
                            }
                            last_sent_digest = digest;
                            last_polled_seq = seq_before;
                        }
                        Ok(None) => {
                            last_polled_seq = seq_before;
                        }
                        Err(_) => {
                            debug!("读取被控端剪贴板失败，等待下一轮重试");
                        }
                    }
                }
            }
        }
    })
}

/// 生成 250ms 静止感知 ABR 自适应码率调节循环。
pub(crate) fn spawn_abr_loop_task(
    peer_abr: Arc<IrohPeerTransport>,
    runner_abr: Arc<Mutex<Option<HostMediaRunner>>>,
    abr: Arc<Mutex<AbrController>>,
    cfg_abr: Arc<Mutex<EncoderConfig>>,
    cancel_abr: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut last_abr_idr_at: Option<Instant> = None;
        loop {
            tokio::select! {
                _ = cancel_abr.cancelled() => break,
                _ = interval.tick() => {
                    let is_keepalive = runner_abr
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .is_some_and(HostMediaRunner::is_in_keepalive);
                    let (sample, activity) = peer_abr.sample_abr_inputs(is_keepalive);
                    let decision = {
                        let mut guard = abr.lock().unwrap_or_else(|p| p.into_inner());
                        guard.observe_with_activity(&sample, activity)
                    };
                    let maybe_new_cfg = {
                        let mut cfg = cfg_abr.lock().unwrap_or_else(|p| p.into_inner());
                        let diff = cfg.bitrate_kbps.abs_diff(decision.recommended_bitrate_kbps);
                        let min_diff = (cfg.bitrate_kbps / 12).clamp(250, 1_500);
                        if diff >= min_diff || cfg.target_fps != decision.recommended_fps {
                            cfg.bitrate_kbps = decision.recommended_bitrate_kbps;
                            cfg.target_fps = decision.recommended_fps;
                            Some(cfg.clone())
                        } else {
                            None
                        }
                    };
                    let trigger_idr = decision.should_request_idr
                        && last_abr_idr_at.is_none_or(|prev| {
                            prev.elapsed() >= Duration::from_millis(1_500)
                        });
                    if (maybe_new_cfg.is_some() || trigger_idr)
                        && let Some(runner) = runner_abr
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_ref()
                    {
                        if let Some(new_cfg) = maybe_new_cfg {
                            let _ = runner.reconfigure(new_cfg);
                        }
                        if trigger_idr {
                            last_abr_idr_at = Some(Instant::now());
                            runner.request_idr();
                        }
                    }
                }
            }
        }
    })
}

/// 生成可热切换系统环回声卡的 Opus 音频采集与 Plane 1 Datagram 发送泵。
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
