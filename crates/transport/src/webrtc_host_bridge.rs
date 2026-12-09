//! 桌面被控端可选（`feature = "webrtc-host"`）纯 Rust Sans-IO `str0m` WebRTC P2P 升级桥。
//!
//! 方案 B 架构与自愈保障：
//! 1. 零安装浏览器主控端先经同源 `iroh-relay` WebSocket 完成 Ed25519 + 密码/PIN 标准 Plane 0 握手，
//!    随后在已鉴权通道内下发 `ControlMessage::WebRtcSignal { kind: Offer, .. }`；
//! 2. 桌面被控端调用 `WebRtcHostBridge::accept_offer` 绑定物理网卡 IPv4、原生公网 IPv6 与同端口 STUN `srflx`，
//!    立即回传 `Answer`；
//! 3. **1.8 秒初始憋帧（`WEBRTC_INITIAL_VIDEO_HOLD`）**：收到 `Offer` 后的前 `1.8s` 内若 P2P 仍在连通中，
//!    `should_hold_relay_video()` 返回 `true` 暂缓向中继灌入巨型首帧 IDR，一旦 `nndesk-media` 就绪即 0 中继流量直出；
//! 4. **2.5 秒软回退（`WEBRTC_SOFT_FALLBACK_TIMEOUT`）**：`2.5s` 仍未完成 P2P 建道或运行期 ICE 断开时，
//!    自动发出 `FallbackRelay` 无感热回退至 `iroh-relay` QUIC 四平面，绝不断会话；
//! 5. **RFC 3758 PR-SCTP + 15KiB 分片与按屏丢片锁死自愈**：控制/批量走有序可靠通道，视频走
//!    `ordered = false, maxRetransmits = 0`，任一分片丢失或背压丢弃即按 `display_id` 锁死 P 帧并请求全新 IDR。
//!
//! @author kongweiguang

use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::transport::{IncomingVideoFrame, PeerConnectionStats},
};
use nndesk_protocol::{
    BulkChannelKind, BulkFrame, ControlMessage, DatagramPacket, FrameFlags,
    VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader, WebRtcSignalKind, encode_control_frame,
    encode_webrtc_bulk_mux,
};
use str0m::change::SdpOffer;
use tokio::sync::mpsc;

use crate::{
    video_display_hub::DisplayIdrNeededCallback,
    webrtc_host_ice::{bind_host_ice_sockets, new_str0m_rtc},
    webrtc_host_loop::{BridgeCmd, LoopSharedState, run_webrtc_host_loop},
    webrtc_media_gate::{DisplayPframeLockTable, SharedIceStats},
};

pub use crate::{
    webrtc_host_ice::{
        WEBRTC_SCTP_MAX_BUFFERED_BYTES, add_standard_offer_channels, media_pr_sctp_channel_config,
        ordered_reliable_channel_config,
    },
    webrtc_media_gate::{VideoChunkFeedOutcome, WebRtcVideoRxGate},
};

/// 收到浏览器 WebRTC `Offer` 后的初始视频憋帧窗口（1.8 秒），避免 P2P 即将打通前向中继重复灌入大体积首帧 IDR。
pub const WEBRTC_INITIAL_VIDEO_HOLD: Duration = Duration::from_millis(1_800);
/// WebRTC P2P 升级软回退阈值（2.5 秒）：超时未就绪自动发出 `FallbackRelay` 保持 `iroh-relay` 流畅出画。
pub const WEBRTC_SOFT_FALLBACK_TIMEOUT: Duration = Duration::from_millis(2_500);
/// `nndesk-media` 部分可靠通道开始主动丢弃增量 P 帧的 SCTP 缓冲水位（1 MiB，允许 2K/4K 完整 IDR 通过）。
pub const WEBRTC_MEDIA_BACKPRESSURE_BYTES: usize = 1024 * 1024;
/// 后台 ICE 协商硬清理超时（15 秒），到期释放本地候选 UDP 套接字防止泄漏。
pub const WEBRTC_HARD_NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(15);

/// `WebRtcHostBridge` 启动参数。
#[derive(Clone, Debug)]
pub struct WebRtcHostBridgeConfig {
    /// 是否在主物理 IPv4 候选套接字上执行快速同端口 STUN `srflx` 探测（离线环回单测可设为 `false`）。
    pub enable_stun: bool,
    pub initial_hold_duration: Duration,
    pub soft_fallback_timeout: Duration,
    pub hard_negotiation_timeout: Duration,
    pub command_queue_capacity: usize,
}

impl Default for WebRtcHostBridgeConfig {
    fn default() -> Self {
        Self {
            enable_stun: true,
            initial_hold_duration: WEBRTC_INITIAL_VIDEO_HOLD,
            soft_fallback_timeout: WEBRTC_SOFT_FALLBACK_TIMEOUT,
            hard_negotiation_timeout: WEBRTC_HARD_NEGOTIATION_TIMEOUT,
            command_queue_capacity: 96,
        }
    }
}

/// 从 WebRTC DataChannels 解码上送给被控端业务层的入站强类型事件。
#[derive(Debug)]
pub enum WebRtcInboundEvent {
    /// `nndesk-ctrl` 收到一条已知 Plane 0 控制消息（`Ping`/`Pong` 已在底层自动快路处理）。
    Control(ControlMessage),
    /// `nndesk-media` 收到一条 Plane 1 音频或输入 Datagram。
    Datagram(DatagramPacket),
    /// `nndesk-media` 重组并校验通过的一帧完整视频包。
    Video(IncomingVideoFrame),
    /// `nndesk-bulk` 收到一条带子流 ID 的 Plane 3 批量帧（文件传输/终端/端口转发）。
    Bulk {
        kind: BulkChannelKind,
        stream_id: u32,
        frame: BulkFrame,
    },
    /// P2P 达到 2.5s 软超时或运行期 ICE 断开，通知上层无缝切回 `iroh-relay` QUIC 四平面。
    FallbackToRelay { reason: String },
}

/// 桌面被控端持有的 WebRTC P2P 数据面桥接句柄（轻量 `Clone`，线程安全）。
#[derive(Clone)]
pub struct WebRtcHostBridge {
    cmd_tx: mpsc::Sender<BridgeCmd>,
    started_at: Instant,
    initial_hold_duration: Duration,
    srflx_candidate: Option<SocketAddr>,
    alive: Arc<AtomicBool>,
    ctrl_ready: Arc<AtomicBool>,
    media_ready: Arc<AtomicBool>,
    bulk_ready: Arc<AtomicBool>,
    soft_fallback: Arc<AtomicBool>,
    rtt_ms: Arc<AtomicU32>,
    next_even_bulk_stream_id: Arc<AtomicU32>,
    pframe_locks: Arc<StdMutex<DisplayPframeLockTable>>,
    ice_stats: Arc<StdMutex<SharedIceStats>>,
    on_idr_needed: DisplayIdrNeededCallback,
}

impl WebRtcHostBridge {
    /// 接受浏览器主控端通过已鉴权 Plane 0 发来的 SDP `Offer`：
    /// 绑定物理网卡 IPv4 + 公网 IPv6 + 同端口 STUN `srflx`，立即向 `signal_out_tx` 投递 `WebRtcSignalKind::Answer`
    /// 并拉起后台 `str0m` Sans-IO 事件循环。
    pub async fn accept_offer(
        offer_sdp: &str,
        signal_out_tx: mpsc::Sender<ControlMessage>,
        inbound_tx: mpsc::Sender<WebRtcInboundEvent>,
        on_display_idr_needed: DisplayIdrNeededCallback,
        config: WebRtcHostBridgeConfig,
    ) -> Result<(Self, String), AppError> {
        let offer = SdpOffer::from_sdp_string(offer_sdp).map_err(|err| {
            AppError::Transport(format!("解析浏览器 WebRTC SDP Offer 失败：{err}"))
        })?;

        let started_at = Instant::now();
        let mut rtc = new_str0m_rtc(started_at);
        let (sockets, srflx_candidate) =
            bind_host_ice_sockets(&mut rtc, config.enable_stun).await?;
        let answer = rtc.sdp_api().accept_offer(offer).map_err(|err| {
            AppError::Transport(format!("str0m 生成 WebRTC SDP Answer 失败：{err}"))
        })?;
        let answer_sdp = answer.to_sdp_string();

        let _ = signal_out_tx
            .send(ControlMessage::WebRtcSignal {
                kind: WebRtcSignalKind::Answer,
                payload: answer_sdp.clone(),
                mid: None,
                mline_index: None,
            })
            .await;

        let (cmd_tx, cmd_rx) = mpsc::channel(config.command_queue_capacity.max(8));
        let alive = Arc::new(AtomicBool::new(true));
        let ctrl_ready = Arc::new(AtomicBool::new(false));
        let media_ready = Arc::new(AtomicBool::new(false));
        let bulk_ready = Arc::new(AtomicBool::new(false));
        let soft_fallback = Arc::new(AtomicBool::new(false));
        let rtt_ms = Arc::new(AtomicU32::new(0));
        let pframe_locks = Arc::new(StdMutex::new(DisplayPframeLockTable::default()));
        let ice_stats = Arc::new(StdMutex::new(SharedIceStats::default()));

        let loop_shared = LoopSharedState {
            alive: Arc::clone(&alive),
            ctrl_ready: Arc::clone(&ctrl_ready),
            media_ready: Arc::clone(&media_ready),
            bulk_ready: Arc::clone(&bulk_ready),
            soft_fallback: Arc::clone(&soft_fallback),
            rtt_ms: Arc::clone(&rtt_ms),
            pframe_locks: Arc::clone(&pframe_locks),
            ice_stats: Arc::clone(&ice_stats),
            on_idr_needed: Arc::clone(&on_display_idr_needed),
            soft_fallback_timeout: config.soft_fallback_timeout,
            hard_timeout: config.hard_negotiation_timeout,
        };
        tokio::spawn(run_webrtc_host_loop(
            rtc,
            sockets,
            cmd_rx,
            signal_out_tx,
            inbound_tx,
            loop_shared,
        ));

        let bridge = Self {
            cmd_tx,
            started_at,
            initial_hold_duration: config.initial_hold_duration,
            srflx_candidate,
            alive,
            ctrl_ready,
            media_ready,
            bulk_ready,
            soft_fallback,
            rtt_ms,
            next_even_bulk_stream_id: Arc::new(AtomicU32::new(2)),
            pframe_locks,
            ice_stats,
            on_idr_needed: on_display_idr_needed,
        };
        Ok((bridge, answer_sdp))
    }

    /// 处理后续经 Plane 0 到达的 Trickle ICE 候选或对端主动发起的 `FallbackRelay` 信令。
    pub fn handle_signal(&self, kind: WebRtcSignalKind, payload: &str) {
        match kind {
            WebRtcSignalKind::IceCandidate => {
                let _ = self
                    .cmd_tx
                    .try_send(BridgeCmd::RemoteIceCandidate(payload.to_owned()));
            }
            WebRtcSignalKind::FallbackRelay => {
                self.soft_fallback.store(true, Ordering::Release);
                let _ = self
                    .cmd_tx
                    .try_send(BridgeCmd::FallbackRelay(payload.to_owned()));
            }
            _ => {}
        }
    }

    /// 判断当前时刻被控端是否应处于 `1.8s` 初始憋帧窗口（暂缓向 `iroh-relay` 写入首帧视频，等待 P2P 就绪）。
    pub fn should_hold_relay_video_at(&self, now: Instant) -> bool {
        self.is_alive()
            && !self.is_media_ready()
            && !self.is_soft_fallback_active()
            && now.saturating_duration_since(self.started_at) < self.initial_hold_duration
    }

    /// 以当前单调时钟判定是否处于 `1.8s` 初始憋帧期。
    pub fn should_hold_relay_video(&self) -> bool {
        self.should_hold_relay_video_at(Instant::now())
    }

    /// 返回是否已触发 2.5s 软回退或运行期 ICE 断开回退。
    pub fn is_soft_fallback_active(&self) -> bool {
        self.soft_fallback.load(Ordering::Acquire)
    }

    /// 返回底层 `str0m` 会话循环是否仍在运行。
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// 返回 `nndesk-ctrl` DataChannel 是否已就绪可收发控制帧。
    pub fn is_control_ready(&self) -> bool {
        self.is_alive()
            && self.ctrl_ready.load(Ordering::Acquire)
            && !self.is_soft_fallback_active()
    }

    /// 返回 `nndesk-media`（PR-SCTP `ordered=false, maxRetransmits=0`）是否已就绪可直发音视频。
    pub fn is_media_ready(&self) -> bool {
        self.is_alive()
            && self.media_ready.load(Ordering::Acquire)
            && !self.is_soft_fallback_active()
    }

    /// 返回 `nndesk-bulk` DataChannel 是否已就绪可承载 64KiB 流式文件与终端批量帧。
    pub fn is_bulk_ready(&self) -> bool {
        self.is_alive()
            && self.bulk_ready.load(Ordering::Acquire)
            && !self.is_soft_fallback_active()
    }

    /// 返回控制与媒体双核心通道是否均已升级至 WebRTC P2P 直连。
    pub fn is_p2p_upgraded(&self) -> bool {
        self.is_control_ready() && self.is_media_ready()
    }

    /// 返回启动阶段同端口原位探测到的 STUN `srflx` 公网候选（若启用且探测命中）。
    pub fn gathered_srflx_candidate(&self) -> Option<SocketAddr> {
        self.srflx_candidate
    }

    /// 返回指定屏幕当前是否因分片丢弃/队列背压处于“锁死 P 帧等待 IDR”状态。
    pub fn is_display_pframe_locked(&self, display_id: u16) -> bool {
        self.pframe_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_locked(display_id)
    }

    /// 返回最近采样到的真实 ICE P2P 往返延迟（毫秒）。
    pub fn rtt_ms(&self) -> u32 {
        self.rtt_ms.load(Ordering::Relaxed)
    }

    /// 返回当前 WebRTC P2P 链路的完整连接统计与平滑抖动 `(PeerConnectionStats, jitter_ms)`。
    pub fn stats_with_jitter(&self) -> Option<(PeerConnectionStats, f32)> {
        if !self.is_control_ready() && !self.is_media_ready() {
            return None;
        }
        let guard = self
            .ice_stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Some((guard.stats.clone(), guard.jitter_ms))
    }

    /// 分配被控端发起的 `nndesk-bulk` 偶数子流 ID（`2, 4, 6...`，与浏览器端奇数子流 ID 严格无碰撞）。
    pub fn allocate_host_bulk_stream_id(&self) -> u32 {
        self.next_even_bulk_stream_id
            .fetch_add(2, Ordering::Relaxed)
    }

    /// 尝试通过 `nndesk-ctrl` 发送控制消息（15KiB 自动分片）；未就绪时返回 `Ok(false)` 交由 QUIC Plane 0 发送。
    pub fn try_send_control(&self, message: &ControlMessage) -> Result<bool, AppError> {
        if !self.is_control_ready() {
            return Ok(false);
        }
        let framed = encode_control_frame(message)?;
        Ok(self.cmd_tx.try_send(BridgeCmd::SendControl(framed)).is_ok())
    }

    /// 尝试通过 `nndesk-media` 发送音频或输入 Datagram（15KiB 自动分片）；未就绪返回 `Ok(false)`。
    pub fn try_send_datagram(&self, packet: &DatagramPacket) -> Result<bool, AppError> {
        if !self.is_media_ready() {
            return Ok(false);
        }
        let encoded = packet.to_bytes()?;
        let _ = self.cmd_tx.try_send(BridgeCmd::SendAudioDatagram(encoded));
        Ok(true)
    }

    /// 尝试通过 `nndesk-bulk` 发送多路复用批量帧（`5B 头 + encode_bulk_frame` + 15KiB 分片）；未就绪返回 `Ok(false)`。
    pub fn try_send_bulk_frame(
        &self,
        kind: BulkChannelKind,
        stream_id: u32,
        frame: &BulkFrame,
    ) -> Result<bool, AppError> {
        if !self.is_bulk_ready() {
            return Ok(false);
        }
        let mux = encode_webrtc_bulk_mux(kind, stream_id, frame)?;
        Ok(self.cmd_tx.try_send(BridgeCmd::SendBulk(mux)).is_ok())
    }

    /// 尝试通过 `nndesk-media`（`ordered=false, maxRetransmits=0`）发送视频帧：
    /// - 未就绪时返回 `Ok(false)`（调用方结合 `should_hold_relay_video()` 决定憋帧或走 QUIC Plane 2）；
    /// - 若该 `display_id` 因先前丢片或队列满载处于锁死态，所有增量 P 帧在入口 0 拷贝直接丢弃并按节流催促新 IDR；
    /// - 新 IDR 完整写出全部 `<= 15KiB` 分片后自动解锁该 `display_id` 的后续 P 帧。
    pub fn try_send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<bool, AppError> {
        if !self.is_media_ready() {
            return Ok(false);
        }
        header.validate()?;
        let display_id = header.display_id;
        let is_keyframe = (header.flags & FrameFlags::KEY_FRAME) != 0;
        let now = Instant::now();

        if !is_keyframe {
            let mut guard = self
                .pframe_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.is_locked(display_id) {
                let remind = guard.should_remind_locked_idr(display_id, now);
                drop(guard);
                if remind {
                    (self.on_idr_needed)(display_id);
                }
                return Ok(true);
            }
        }

        let header_bytes = header.to_bytes()?;
        let mut wire = Vec::with_capacity(VIDEO_FRAME_HEADER_SIZE + payload.len());
        wire.extend_from_slice(&header_bytes);
        wire.extend_from_slice(payload);

        if self
            .cmd_tx
            .try_send(BridgeCmd::SendVideo {
                display_id,
                is_keyframe,
                wire,
            })
            .is_err()
        {
            let fire = self
                .pframe_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .lock_and_should_request_idr(display_id, now);
            if fire {
                (self.on_idr_needed)(display_id);
            }
        }
        Ok(true)
    }

    /// 主动关闭 WebRTC P2P 桥并释放全部本地 ICE UDP 套接字。
    pub fn shutdown(&self) {
        self.alive.store(false, Ordering::Release);
        self.ctrl_ready.store(false, Ordering::Release);
        self.media_ready.store(false, Ordering::Release);
        self.bulk_ready.store(false, Ordering::Release);
        let _ = self.cmd_tx.try_send(BridgeCmd::Shutdown);
    }
}
