//! `webrtc-host` DataChannel 15KiB 分片收发、控制面 `Ping`/`Pong` 测距与出站命令执行辅助模块。
//!
//! @author kongweiguang

use std::{
    net::SocketAddr,
    sync::atomic::Ordering,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use nndesk_protocol::{
    ControlMessage, IdrReason, WebRtcChannelKind, WebRtcReassembler, WebRtcSignalKind,
    decode_webrtc_bulk_mux, encode_control_frame, split_webrtc_message,
};
use str0m::{Rtc, channel::ChannelId};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::{
    control_decode::{ControlFrameDecode, decode_control_frame_tolerant},
    webrtc_host_bridge::{WEBRTC_MEDIA_BACKPRESSURE_BYTES, WebRtcInboundEvent},
    webrtc_host_ice::WEBRTC_SCTP_MAX_BUFFERED_BYTES,
    webrtc_host_loop::{BridgeCmd, LoopSharedState},
    webrtc_media_gate::{VideoChunkFeedOutcome, WebRtcVideoRxGate},
};

/// 触发 2.5s 无感软回退或 ICE 断链热降级：向既有 `iroh-relay` Plane 0 投递 `FallbackRelay` 信令并通知宿主恢复中继推流。
pub(crate) fn emit_soft_fallback(
    shared: &LoopSharedState,
    signal_out_tx: &mpsc::Sender<ControlMessage>,
    inbound_tx: &mpsc::Sender<WebRtcInboundEvent>,
    reason: &str,
) {
    shared.soft_fallback.store(true, Ordering::Release);
    let _ = signal_out_tx.try_send(ControlMessage::WebRtcSignal {
        kind: WebRtcSignalKind::FallbackRelay,
        payload: reason.to_owned(),
        mid: None,
        mline_index: None,
    });
    let _ = inbound_tx.try_send(WebRtcInboundEvent::FallbackToRelay {
        reason: reason.to_owned(),
    });
}

/// 将 `split_webrtc_message` 产出的 15KiB 二进制分片序列原子写入目标 `str0m` DataChannel；
/// 任一分片遭 SCTP 缓冲区拒绝时立即返回 `false` 供视频通道触发按屏 P 帧锁死自愈。
pub(crate) fn write_chunks_to_channel(rtc: &mut Rtc, cid: ChannelId, chunks: &[Vec<u8>]) -> bool {
    let Some(mut ch) = rtc.channel(cid) else {
        return false;
    };
    for chunk in chunks {
        if !matches!(ch.write(true, chunk), Ok(true)) {
            return false;
        }
    }
    true
}

/// 在 `nndesk-ctrl` DataChannel 上主动发送微秒级 `ControlMessage::Ping`，作为 `Event::PeerStats` STUN RTT 的双保险补充采样。
pub(crate) fn send_dc_ping(
    rtc: &mut Rtc,
    ctrl_cid: Option<ChannelId>,
    ping_seq: &mut u64,
    next_msg_id: &mut u32,
) {
    let Some(cid) = ctrl_cid else {
        return;
    };
    let ping = ControlMessage::Ping {
        seq: *ping_seq,
        client_ts_us: now_unix_us(),
    };
    *ping_seq = ping_seq.wrapping_add(1);
    if let Ok(framed) = encode_control_frame(&ping)
        && let Ok(chunks) = split_webrtc_message(WebRtcChannelKind::Control, *next_msg_id, &framed)
    {
        *next_msg_id = next_msg_id.wrapping_add(1);
        let _ = write_chunks_to_channel(rtc, cid, &chunks);
    }
}

/// 重组并处理 `nndesk-ctrl` 入站分片：内建 `Ping`/`Pong` 往返 RTT 测距，并对未知新版 `ControlMessage` 变体执行容错跳过。
pub(crate) fn handle_ctrl_chunk(
    rtc: &mut Rtc,
    cid: ChannelId,
    data: &[u8],
    reasm: &mut WebRtcReassembler,
    next_msg_id: &mut u32,
    (inbound_tx, shared, remote_addr): (
        &mpsc::Sender<WebRtcInboundEvent>,
        &LoopSharedState,
        Option<SocketAddr>,
    ),
) {
    let Ok(Some((WebRtcChannelKind::Control, framed))) = reasm.push(data) else {
        return;
    };
    match decode_control_frame_tolerant(&framed) {
        Ok(ControlFrameDecode::Known(ControlMessage::Ping { seq, client_ts_us })) => {
            let pong = ControlMessage::Pong {
                seq,
                client_ts_us,
                host_rx_us: now_unix_us(),
            };
            if let Ok(resp) = encode_control_frame(&pong)
                && let Ok(chunks) =
                    split_webrtc_message(WebRtcChannelKind::Control, *next_msg_id, &resp)
            {
                *next_msg_id = next_msg_id.wrapping_add(1);
                let _ = write_chunks_to_channel(rtc, cid, &chunks);
            }
        }
        Ok(ControlFrameDecode::Known(ControlMessage::Pong { client_ts_us, .. })) => {
            let now_us = now_unix_us();
            if now_us >= client_ts_us {
                let rtt_us = (now_us - client_ts_us).max(1);
                let mut guard = shared
                    .ice_stats
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.observe_ping_rtt(rtt_us, remote_addr);
                shared.rtt_ms.store(guard.stats.rtt_ms, Ordering::Relaxed);
            }
        }
        Ok(ControlFrameDecode::Known(msg)) => {
            let _ = inbound_tx.try_send(WebRtcInboundEvent::Control(msg));
        }
        Ok(ControlFrameDecode::UnknownVariant(tag)) => {
            warn!(
                variant_tag = tag,
                "WebRTC nndesk-ctrl 收到未知新版控制消息变体，已安全跳过"
            );
        }
        Err(err) => warn!(error = %err, "WebRTC nndesk-ctrl 解码控制帧失败"),
    }
}

/// 处理 `nndesk-media` PR-SCTP 入站分片：一旦检测到缺片立即按 `display_id` 锁死 P 帧并通过信令通道请求精确屏幕 IDR。
pub(crate) fn handle_media_chunk(
    data: &[u8],
    gate: &mut WebRtcVideoRxGate,
    signal_out_tx: &mpsc::Sender<ControlMessage>,
    inbound_tx: &mpsc::Sender<WebRtcInboundEvent>,
) {
    match gate.feed_chunk(data) {
        Ok(VideoChunkFeedOutcome::BufferedOrLocked { request_idr_for }) => {
            if let Some(display_id) = request_idr_for {
                let _ = signal_out_tx.try_send(ControlMessage::RequestIdr {
                    display_id,
                    reason: IdrReason::PacketLoss,
                });
            }
        }
        Ok(VideoChunkFeedOutcome::Frame {
            frame,
            request_idr_for,
        }) => {
            if let Some(display_id) = request_idr_for {
                let _ = signal_out_tx.try_send(ControlMessage::RequestIdr {
                    display_id,
                    reason: IdrReason::PacketLoss,
                });
            }
            let _ = inbound_tx.try_send(WebRtcInboundEvent::Video(frame));
        }
        Ok(VideoChunkFeedOutcome::Datagram(pkt)) => {
            let _ = inbound_tx.try_send(WebRtcInboundEvent::Datagram(pkt));
        }
        Err(err) => debug!(error = %err, "WebRTC nndesk-media 丢弃损坏媒体分片"),
    }
}

/// 重组 `nndesk-bulk` 有序可靠 DataChannel 分片并解复用出带 `(BulkChannelKind, stream_id)` 的 `BulkFrame`。
pub(crate) fn handle_bulk_chunk(
    data: &[u8],
    reasm: &mut WebRtcReassembler,
    inbound_tx: &mpsc::Sender<WebRtcInboundEvent>,
) {
    if let Ok(Some((WebRtcChannelKind::Bulk, mux_bytes))) = reasm.push(data)
        && let Ok((kind, stream_id, frame)) = decode_webrtc_bulk_mux(&mux_bytes)
    {
        let _ = inbound_tx.try_send(WebRtcInboundEvent::Bulk {
            kind,
            stream_id,
            frame,
        });
    }
}

/// 执行宿主调用方发往 `str0m` 主循环的控制/媒体/大块发送或远端 Trickle ICE 注入命令；返回 `false` 表示应优雅退出主循环。
pub(crate) fn handle_bridge_cmd(
    cmd: BridgeCmd,
    rtc: &mut Rtc,
    (ctrl_cid, media_cid, bulk_cid): (Option<ChannelId>, Option<ChannelId>, Option<ChannelId>),
    next_msg_id: &mut u32,
    shared: &LoopSharedState,
    (signal_out_tx, inbound_tx): (
        &mpsc::Sender<ControlMessage>,
        &mpsc::Sender<WebRtcInboundEvent>,
    ),
) -> bool {
    match cmd {
        BridgeCmd::Shutdown => {
            rtc.disconnect();
            false
        }
        BridgeCmd::FallbackRelay(reason) => {
            emit_soft_fallback(shared, signal_out_tx, inbound_tx, &reason);
            rtc.disconnect();
            false
        }
        BridgeCmd::RemoteIceCandidate(raw) => {
            let cleaned = raw.trim().trim_start_matches("a=");
            if !cleaned.is_empty()
                && let Ok(cand) = str0m::Candidate::from_sdp_string(cleaned)
            {
                rtc.add_remote_candidate(cand);
            }
            true
        }
        BridgeCmd::SendControl(framed) => {
            if let Some(cid) = ctrl_cid
                && let Ok(chunks) =
                    split_webrtc_message(WebRtcChannelKind::Control, *next_msg_id, &framed)
            {
                *next_msg_id = next_msg_id.wrapping_add(1);
                let _ = write_chunks_to_channel(rtc, cid, &chunks);
            }
            true
        }
        BridgeCmd::SendBulk(mux_bytes) => {
            if let Some(cid) = bulk_cid
                && let Ok(chunks) =
                    split_webrtc_message(WebRtcChannelKind::Bulk, *next_msg_id, &mux_bytes)
            {
                *next_msg_id = next_msg_id.wrapping_add(1);
                let _ = write_chunks_to_channel(rtc, cid, &chunks);
            }
            true
        }
        BridgeCmd::SendAudioDatagram(raw) => {
            if let Some(cid) = media_cid
                && let Some(mut ch) = rtc.channel(cid)
                && ch.buffered_amount() <= WEBRTC_MEDIA_BACKPRESSURE_BYTES
                && let Ok(chunks) =
                    split_webrtc_message(WebRtcChannelKind::AudioDatagram, *next_msg_id, &raw)
            {
                *next_msg_id = next_msg_id.wrapping_add(1);
                let _ = write_chunks_to_channel(rtc, cid, &chunks);
            }
            true
        }
        BridgeCmd::SendVideo {
            display_id,
            is_keyframe,
            wire,
        } => {
            send_video_over_media_channel(
                rtc,
                media_cid,
                display_id,
                is_keyframe,
                &wire,
                next_msg_id,
                shared,
            );
            true
        }
    }
}

/// 将单帧视频按 15KiB 分片投递至 `nndesk-media` PR-SCTP 通道；若 SCTP 缓冲超阈值或分片写入失败，
/// 仅锁死当前 `display_id` 的后续 P 帧并触发按屏 IDR 回调，绝不波及其它屏幕。
fn send_video_over_media_channel(
    rtc: &mut Rtc,
    media_cid: Option<ChannelId>,
    display_id: u16,
    is_keyframe: bool,
    wire: &[u8],
    next_msg_id: &mut u32,
    shared: &LoopSharedState,
) {
    let Some(cid) = media_cid else {
        return;
    };
    let buffered = rtc
        .channel(cid)
        .map_or(usize::MAX, |mut ch| ch.buffered_amount());
    let over_budget = (!is_keyframe && buffered > WEBRTC_MEDIA_BACKPRESSURE_BYTES)
        || buffered.saturating_add(wire.len()) > WEBRTC_SCTP_MAX_BUFFERED_BYTES;
    if over_budget {
        lock_display_and_notify_idr(display_id, shared);
        return;
    }
    let Ok(chunks) = split_webrtc_message(WebRtcChannelKind::Video, *next_msg_id, wire) else {
        return;
    };
    *next_msg_id = next_msg_id.wrapping_add(1);
    if write_chunks_to_channel(rtc, cid, &chunks) {
        if is_keyframe {
            shared
                .pframe_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .unlock(display_id);
        }
    } else {
        lock_display_and_notify_idr(display_id, shared);
    }
}

/// 标记指定 `display_id` 进入出站 P 帧丢弃锁死态，并在节流允许时回调宿主编码器立刻生成新 IDR。
fn lock_display_and_notify_idr(display_id: u16, shared: &LoopSharedState) {
    let fire = shared
        .pframe_locks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .lock_and_should_request_idr(display_id, Instant::now());
    if fire {
        (shared.on_idr_needed)(display_id);
    }
}

/// 读取当前 UNIX 单调墙钟微秒时间戳，供 `ControlMessage::Ping`/`Pong` 携带往返时戳。
fn now_unix_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}
