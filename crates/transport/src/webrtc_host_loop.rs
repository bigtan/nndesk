//! `webrtc-host` `str0m` Sans-IO 事件主循环：严格遵循 `poll_output -> Timeout` 单步不变量，
//! 驱动多网卡 UDP 收发、DataChannel 生命周期、2.5s 软回退与真实 ICE RTT 采样。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_protocol::{
    ControlMessage, WEBRTC_DC_BULK, WEBRTC_DC_CTRL, WEBRTC_DC_MEDIA, WebRtcReassembler,
    WebRtcSignalKind,
};
use str0m::{
    Event, IceConnectionState, Input, Output, Rtc,
    channel::ChannelId,
    net::{Protocol, Receive},
};
use tokio::{net::UdpSocket, sync::mpsc};
use tracing::{debug, info};

use crate::{
    video_display_hub::DisplayIdrNeededCallback,
    webrtc_host_bridge::WebRtcInboundEvent,
    webrtc_host_channel_io::{
        emit_soft_fallback, handle_bridge_cmd, handle_bulk_chunk, handle_ctrl_chunk,
        handle_media_chunk, send_dc_ping,
    },
    webrtc_host_ice::BoundIceSocket,
    webrtc_media_gate::{DisplayPframeLockTable, SharedIceStats, WebRtcVideoRxGate},
};

const PING_SAMPLE_INTERVAL: Duration = Duration::from_millis(900);

pub(crate) enum BridgeCmd {
    RemoteIceCandidate(String),
    SendControl(Vec<u8>),
    SendVideo {
        display_id: u16,
        is_keyframe: bool,
        wire: Vec<u8>,
    },
    SendAudioDatagram(Vec<u8>),
    SendBulk(Vec<u8>),
    FallbackRelay(String),
    Shutdown,
}

pub(crate) struct LoopSharedState {
    pub(crate) alive: Arc<AtomicBool>,
    pub(crate) ctrl_ready: Arc<AtomicBool>,
    pub(crate) media_ready: Arc<AtomicBool>,
    pub(crate) bulk_ready: Arc<AtomicBool>,
    pub(crate) soft_fallback: Arc<AtomicBool>,
    pub(crate) rtt_ms: Arc<AtomicU32>,
    pub(crate) pframe_locks: Arc<StdMutex<DisplayPframeLockTable>>,
    pub(crate) ice_stats: Arc<StdMutex<SharedIceStats>>,
    pub(crate) on_idr_needed: DisplayIdrNeededCallback,
    pub(crate) soft_fallback_timeout: Duration,
    pub(crate) hard_timeout: Duration,
}

struct UdpDatagram {
    destination: SocketAddr,
    source: SocketAddr,
    data: Vec<u8>,
}

/// 运行 `str0m` Sans-IO 宿主事件循环：排空全部 `Output` 直至 `Output::Timeout`，再以 `tokio::select!`
/// 并发等待多网卡 UDP 收包、上层发送命令与精确协议定时器。
pub(crate) async fn run_webrtc_host_loop(
    mut rtc: Rtc,
    sockets: Vec<BoundIceSocket>,
    mut cmd_rx: mpsc::Receiver<BridgeCmd>,
    signal_out_tx: mpsc::Sender<ControlMessage>,
    inbound_tx: mpsc::Sender<WebRtcInboundEvent>,
    shared: LoopSharedState,
) {
    let (udp_tx, mut udp_rx) = mpsc::channel::<UdpDatagram>(256);
    let mut readers = Vec::with_capacity(sockets.len());
    let mut sock_map: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::with_capacity(sockets.len());
    let mut fallback_v4: Option<Arc<UdpSocket>> = None;
    let mut fallback_v6: Option<Arc<UdpSocket>> = None;

    for item in &sockets {
        sock_map.insert(item.local_addr, Arc::clone(&item.socket));
        if item.is_primary_v4
            || (item.local_addr.is_ipv4()
                && !item.local_addr.ip().is_loopback()
                && fallback_v4.is_none())
        {
            fallback_v4 = Some(Arc::clone(&item.socket));
        } else if item.local_addr.is_ipv6() && fallback_v6.is_none() {
            fallback_v6 = Some(Arc::clone(&item.socket));
        }
        let sock = Arc::clone(&item.socket);
        let dest = item.local_addr;
        let tx = udp_tx.clone();
        readers.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            while let Ok((n, source)) = sock.recv_from(&mut buf).await {
                if n > 0
                    && tx
                        .send(UdpDatagram {
                            destination: dest,
                            source,
                            data: buf[..n].to_vec(),
                        })
                        .await
                        .is_err()
                {
                    break;
                }
            }
        }));
    }
    drop(udp_tx);

    let started_at = Instant::now();
    let soft_deadline = started_at + shared.soft_fallback_timeout;
    let mut soft_fallback_emitted = false;
    let mut upgrade_announced = false;
    let mut last_remote_addr: Option<SocketAddr> = None;
    let mut last_ping_at = started_at;
    let mut ping_seq: u64 = 1;

    let mut ctrl_cid: Option<ChannelId> = None;
    let mut media_cid: Option<ChannelId> = None;
    let mut bulk_cid: Option<ChannelId> = None;
    let mut ctrl_reasm = WebRtcReassembler::default();
    let mut bulk_reasm = WebRtcReassembler::default();
    let mut media_gate = WebRtcVideoRxGate::new();
    let mut next_msg_id: u32 = 1;

    let send_udp = |source: SocketAddr, dest: SocketAddr, bytes: &[u8]| {
        let sock = sock_map.get(&source).or_else(|| {
            if dest.is_ipv4() {
                fallback_v4
                    .as_ref()
                    .or_else(|| sockets.first().map(|s| &s.socket))
            } else {
                fallback_v6
                    .as_ref()
                    .or_else(|| sockets.first().map(|s| &s.socket))
            }
        });
        if let Some(s) = sock {
            let _ = s.try_send_to(bytes, dest);
        }
    };

    'outer: loop {
        let next_timeout = loop {
            match rtc.poll_output() {
                Ok(Output::Timeout(t)) => break t,
                Ok(Output::Transmit(tx)) => send_udp(tx.source, tx.destination, &tx.contents),
                Ok(Output::Event(evt)) => match evt {
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        info!("WebRTC 被控端 ICE 连接断开，无感热回退至 iroh-relay");
                        emit_soft_fallback(
                            &shared,
                            &signal_out_tx,
                            &inbound_tx,
                            "ice_disconnected",
                        );
                        break 'outer;
                    }
                    Event::ChannelOpen(cid, label) => {
                        info!(%label, ?cid, "WebRTC 被控端 DataChannel 已打开");
                        match label.as_str() {
                            WEBRTC_DC_CTRL => {
                                ctrl_cid = Some(cid);
                                shared.ctrl_ready.store(true, Ordering::Release);
                            }
                            WEBRTC_DC_MEDIA => {
                                media_cid = Some(cid);
                                shared.media_ready.store(true, Ordering::Release);
                            }
                            WEBRTC_DC_BULK => {
                                bulk_cid = Some(cid);
                                shared.bulk_ready.store(true, Ordering::Release);
                            }
                            _ => {}
                        }
                        if !upgrade_announced && ctrl_cid.is_some() && media_cid.is_some() {
                            upgrade_announced = true;
                            shared.soft_fallback.store(false, Ordering::Release);
                            let _ = signal_out_tx.try_send(ControlMessage::WebRtcSignal {
                                kind: WebRtcSignalKind::UpgradeReady,
                                payload: "p2p_ready".to_owned(),
                                mid: None,
                                mline_index: None,
                            });
                            send_dc_ping(&mut rtc, ctrl_cid, &mut ping_seq, &mut next_msg_id);
                            last_ping_at = Instant::now();
                        }
                    }
                    Event::ChannelClose(cid) => {
                        if ctrl_cid == Some(cid) {
                            ctrl_cid = None;
                            shared.ctrl_ready.store(false, Ordering::Release);
                        }
                        if media_cid == Some(cid) {
                            media_cid = None;
                            shared.media_ready.store(false, Ordering::Release);
                        }
                        if bulk_cid == Some(cid) {
                            bulk_cid = None;
                            shared.bulk_ready.store(false, Ordering::Release);
                        }
                        if ctrl_cid.is_none() && media_cid.is_none() {
                            emit_soft_fallback(
                                &shared,
                                &signal_out_tx,
                                &inbound_tx,
                                "datachannel_closed",
                            );
                            break 'outer;
                        }
                    }
                    Event::ChannelData(cd) => {
                        if Some(cd.id) == ctrl_cid {
                            handle_ctrl_chunk(
                                &mut rtc,
                                cd.id,
                                &cd.data,
                                &mut ctrl_reasm,
                                &mut next_msg_id,
                                (&inbound_tx, &shared, last_remote_addr),
                            );
                        } else if Some(cd.id) == media_cid {
                            handle_media_chunk(
                                &cd.data,
                                &mut media_gate,
                                &signal_out_tx,
                                &inbound_tx,
                            );
                        } else if Some(cd.id) == bulk_cid {
                            handle_bulk_chunk(&cd.data, &mut bulk_reasm, &inbound_tx);
                        }
                    }
                    Event::PeerStats(ps) => {
                        let mut guard = shared
                            .ice_stats
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard.observe_peer_stats(&ps, last_remote_addr);
                        if guard.stats.rtt_ms > 0 {
                            shared.rtt_ms.store(guard.stats.rtt_ms, Ordering::Relaxed);
                        }
                    }
                    _ => {}
                },
                Err(err) => {
                    debug!(error = %err, "str0m poll_output 错误，回退至 iroh-relay");
                    emit_soft_fallback(&shared, &signal_out_tx, &inbound_tx, "rtc_error");
                    break 'outer;
                }
            }
        };

        if !rtc.is_alive() {
            break 'outer;
        }
        let now = Instant::now();
        if !upgrade_announced && !soft_fallback_emitted && now >= soft_deadline {
            soft_fallback_emitted = true;
            emit_soft_fallback(&shared, &signal_out_tx, &inbound_tx, "soft_fallback_2500ms");
        }
        if !upgrade_announced && now.saturating_duration_since(started_at) >= shared.hard_timeout {
            break 'outer;
        }
        if upgrade_announced && now.saturating_duration_since(last_ping_at) >= PING_SAMPLE_INTERVAL
        {
            send_dc_ping(&mut rtc, ctrl_cid, &mut ping_seq, &mut next_msg_id);
            last_ping_at = now;
        }

        let mut wait_dur = next_timeout
            .saturating_duration_since(now)
            .clamp(Duration::from_millis(1), Duration::from_millis(250));
        if !upgrade_announced && !soft_fallback_emitted {
            wait_dur = wait_dur.min(
                soft_deadline
                    .saturating_duration_since(now)
                    .max(Duration::from_millis(1)),
            );
        }

        tokio::select! {
            biased;
            pkt = udp_rx.recv() => {
                let Some(pkt) = pkt else { break 'outer; };
                if let Ok(recv) = Receive::new(Protocol::Udp, pkt.source, pkt.destination, &pkt.data) {
                    let input = Input::Receive(Instant::now(), recv);
                    if rtc.accepts(&input) {
                        last_remote_addr = Some(pkt.source);
                        if rtc.handle_input(input).is_err() {
                            break 'outer;
                        }
                    }
                }
            }
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break 'outer; };
                if !handle_bridge_cmd(
                    cmd,
                    &mut rtc,
                    (ctrl_cid, media_cid, bulk_cid),
                    &mut next_msg_id,
                    &shared,
                    (&signal_out_tx, &inbound_tx),
                ) {
                    break 'outer;
                }
            }
            _ = tokio::time::sleep(wait_dur) => {
                if rtc.handle_input(Input::Timeout(Instant::now())).is_err() {
                    break 'outer;
                }
            }
        }
    }

    shared.alive.store(false, Ordering::Release);
    shared.ctrl_ready.store(false, Ordering::Release);
    shared.media_ready.store(false, Ordering::Release);
    shared.bulk_ready.store(false, Ordering::Release);
    for task in readers {
        task.abort();
    }
}
