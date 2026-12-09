//! 主控端副屏独立解码器懒启动路由、精确编码耗时提取、`800ms` 交互无帧看门狗与 `500ms` 遥测采样循环子模块。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, IdrReason,
    ports::{media::EncodedFrame, transport::IncomingVideoFrame},
};
use nndesk_domain::{TelemetrySnapshot, VideoCodecKind};
use nndesk_media::{
    DEFAULT_FRAME_POOL_MAX_BYTES, DecoderFactory, FrameBufferPool, ViewerMediaRunner,
};
use nndesk_protocol::{DatagramPacket, FrameFlags};
use nndesk_transport::{VideoRecvEvent, select_local_display_ip};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::VIEWER_DECODE_QUEUE_DEPTH;
use crate::{shared_peer::now_unix_us, viewer_session::LiveViewerSession};

/// 主控端参考链断链保护门控输出决策。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameRecoveryDecision {
    pub submit_to_decoder: bool,
    pub request_idr: bool,
}

/// 主控端 `awaiting_idr` 参考链守卫状态机：遇到序号跳变、流重置或解码丢帧时冻结上一张清晰画面并按 RTT 冷却请求 IDR。
#[derive(Debug, Default)]
pub struct ViewerFrameRecoveryGate {
    last_seq: Option<u64>,
    awaiting_idr: bool,
    last_idr_req_at: Option<Instant>,
}

impl ViewerFrameRecoveryGate {
    /// 创建初始就绪态的参考链守卫。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前是否正在等待干净 IDR 关键帧恢复参考链。
    pub fn is_awaiting_idr(&self) -> bool {
        self.awaiting_idr
    }

    /// 评估即将进入解码器的帧（序号、是否关键帧、当前 RTT 毫秒、采样时间）。
    pub fn on_incoming_frame(
        &mut self,
        frame_seq: u64,
        is_keyframe: bool,
        rtt_ms: u64,
        now: Instant,
    ) -> FrameRecoveryDecision {
        let seq_gap = self
            .last_seq
            .is_some_and(|prev| frame_seq > prev.saturating_add(1));
        self.last_seq = Some(frame_seq);

        if is_keyframe {
            self.awaiting_idr = false;
            return FrameRecoveryDecision {
                submit_to_decoder: true,
                request_idr: false,
            };
        }
        if self.awaiting_idr || seq_gap {
            self.awaiting_idr = true;
            return FrameRecoveryDecision {
                submit_to_decoder: false,
                request_idr: self.should_send_idr_request(rtt_ms, now),
            };
        }
        FrameRecoveryDecision {
            submit_to_decoder: true,
            request_idr: false,
        }
    }

    /// 在单连接多屏复用场景下根据连接级丢包标记与关键帧标志评估解码准入。
    pub fn on_multiplexed_frame(
        &mut self,
        is_keyframe: bool,
        rtt_ms: u64,
        now: Instant,
    ) -> FrameRecoveryDecision {
        if is_keyframe {
            self.awaiting_idr = false;
            return FrameRecoveryDecision {
                submit_to_decoder: true,
                request_idr: false,
            };
        }
        if self.awaiting_idr {
            return FrameRecoveryDecision {
                submit_to_decoder: false,
                request_idr: self.should_send_idr_request(rtt_ms, now),
            };
        }
        FrameRecoveryDecision {
            submit_to_decoder: true,
            request_idr: false,
        }
    }

    /// 标记连接级视频序号发生跳变，使非关键帧进入等待 IDR 保护态。
    pub fn mark_wire_gap(&mut self) {
        self.awaiting_idr = true;
    }

    /// 当入站视频流遭遇 `StreamReset`、解码出错或输入队列满时切入 `awaiting_idr` 并按冷却门控决定是否索要 IDR。
    pub fn on_submit_dropped(&mut self, rtt_ms: u64, now: Instant) -> bool {
        self.awaiting_idr = true;
        self.should_send_idr_request(rtt_ms, now)
    }

    /// 编解码器热重建后重置参考链状态。
    pub fn reset_awaiting_idr(&mut self) {
        self.last_seq = None;
        self.awaiting_idr = true;
        self.last_idr_req_at = None;
    }

    fn should_send_idr_request(&mut self, rtt_ms: u64, now: Instant) -> bool {
        let cooldown = Duration::from_millis((rtt_ms.saturating_mul(3)).clamp(250, 2_500));
        let cooled_down = self
            .last_idr_req_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= cooldown);
        if cooled_down {
            self.last_idr_req_at = Some(now);
            true
        } else {
            false
        }
    }
}

/// 用户发生键鼠交互后若连续 `800ms` 无新帧解码落槽，自动触发一次 `RequestIdr` 自愈。
const INTERACTIVE_NO_FRAME_WATCHDOG_US: u64 = 800_000;

/// 统一读取下一条 Plane 2 视频事件（优先走具象 `IrohPeerTransport` 获取 `StreamReset`）。
pub(super) async fn recv_next_video_event(
    transport: &Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    iroh_peer: Option<&Arc<nndesk_transport::IrohPeerTransport>>,
) -> Option<VideoRecvEvent> {
    if let Some(peer) = iroh_peer {
        peer.recv_video_event().await.ok().flatten()
    } else {
        transport
            .recv_video_frame()
            .await
            .ok()
            .flatten()
            .map(VideoRecvEvent::Frame)
    }
}

/// 提取视频帧头携带的精确硬件编码微秒耗时（兼容 v2 零值时钟偏差回退估算）。
pub(super) fn update_frame_encode_timing(
    incoming: &IncomingVideoFrame,
    enc_us_slot: &AtomicU32,
    rtt_us_slot: &AtomicU64,
    offset_us_slot: &AtomicI64,
    synced_slot: &AtomicBool,
) {
    if incoming.header.encode_time_us > 0 {
        enc_us_slot.store(incoming.header.encode_time_us, Ordering::Relaxed);
        return;
    }
    if incoming.header.capture_timestamp_us > 0 {
        let rx_now = now_unix_us() as i64;
        let offset = if synced_slot.load(Ordering::Relaxed) {
            offset_us_slot.load(Ordering::Relaxed)
        } else {
            0
        };
        let capture_to_rx = rx_now
            .saturating_add(offset)
            .saturating_sub(incoming.header.capture_timestamp_us as i64);
        if (0..=500_000).contains(&capture_to_rx) {
            let half_rtt = (rtt_us_slot.load(Ordering::Relaxed) / 2) as i64;
            enc_us_slot.store(
                capture_to_rx.saturating_sub(half_rtt).max(0) as u32,
                Ordering::Relaxed,
            );
        }
    }
}

/// 主控端会话级有界合并 `RequestIdr` 异步派发器：
/// - 按 `Option<u16>`（主屏/各拆出副屏）原地合并待发 IDR 请求，内存严格有界且零逐次 `tokio::spawn`；
/// - 由单会话唯一后台协程串行调用 `request_idr`，仅在消息间隙响应 `cancel`，
///   绝不在 `SendStream::write_all` 途中取消破坏 Plane 0 帧边界，彻底消除跨平面死锁与断连半帧。
#[derive(Clone, Default)]
pub(super) struct IdrRequestDispatcher {
    pending: Arc<Mutex<HashMap<Option<u16>, IdrReason>>>,
    notify: Arc<Notify>,
}

impl IdrRequestDispatcher {
    /// 创建空白合并 IDR 派发器。
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// 非阻塞登记一次主屏或指定副屏的 IDR 请求（同屏重复请求原地合并）。
    pub(super) fn request(&self, display_id: Option<u16>, reason: IdrReason) {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(display_id, reason);
        self.notify.notify_one();
    }

    /// 启动本会话唯一顺序 IDR 发送协程，由调用方纳入 `ActiveViewerPipelines::tasks` 统一回收。
    pub(super) fn spawn_worker(
        &self,
        session: Arc<LiveViewerSession>,
        cancel: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        let pending = Arc::clone(&self.pending);
        let notify = Arc::clone(&self.notify);
        tokio::spawn(async move {
            loop {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                let batch: Vec<(Option<u16>, IdrReason)> = {
                    let mut guard = pending.lock().unwrap_or_else(|p| p.into_inner());
                    guard.drain().collect()
                };
                if batch.is_empty() {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        _ = notified => continue,
                    }
                }
                for (display_id, reason) in batch {
                    if cancel.is_cancelled() {
                        return;
                    }
                    let res = match display_id {
                        Some(did) => {
                            session
                                .orchestrator
                                .request_idr_for_display(did, reason)
                                .await
                        }
                        None => session.orchestrator.request_idr(reason).await,
                    };
                    if res.is_err() && cancel.is_cancelled() {
                        return;
                    }
                }
            }
        })
    }
}

/// 为解码线程挂载即时 `on_idr_needed` 回调，在解码报错瞬间经统一合并派发器 `0ms` 索要 IDR 关键帧。
pub(super) fn bind_decoder_idr_callback(
    runner: &ViewerMediaRunner,
    idr_dispatcher: &IdrRequestDispatcher,
    secondary_display_id: Option<u16>,
) {
    let dispatcher = idr_dispatcher.clone();
    runner.set_on_idr_needed(Arc::new(move || {
        dispatcher.request(secondary_display_id, IdrReason::DecoderReset);
    }));
}

/// 在阻塞池创建单个 `ViewerMediaRunner` 解码线程。
pub(super) async fn spawn_decoder_runner_blocking(
    codec: VideoCodecKind,
    prefer_hw: bool,
) -> Result<(bool, ViewerMediaRunner), AppError> {
    tokio::task::spawn_blocking(move || {
        let (backend, decoder) = DecoderFactory::create(codec, prefer_hw)?;
        let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
        let runner = ViewerMediaRunner::spawn(decoder, VIEWER_DECODE_QUEUE_DEPTH, Some(pool))?;
        Ok::<_, AppError>((backend.is_hardware(), runner))
    })
    .await
    .map_err(|err| AppError::Media(format!("后台初始化视频解码器线程异常：{err}")))?
}

/// 单帧投递至独立副屏从属解码器的参数包。
pub(super) struct SecondaryFrameDispatch {
    pub display_id: u16,
    pub incoming: IncomingVideoFrame,
    pub rtt_ms: u64,
    pub now: Instant,
}

/// 将归属独立副屏 `display_id` 的编码包送入对应的从属解码器（首次收到时懒启动独立解码器）。
pub(super) async fn dispatch_to_secondary_decoder(
    session: &Arc<LiveViewerSession>,
    secondary_decoders: &Arc<Mutex<HashMap<u16, ViewerMediaRunner>>>,
    secondary_gates: &mut HashMap<u16, ViewerFrameRecoveryGate>,
    active_negotiated: &Arc<Mutex<nndesk_application::StreamNegotiation>>,
    dispatch: SecondaryFrameDispatch,
    idr_dispatcher: &IdrRequestDispatcher,
) {
    let SecondaryFrameDispatch {
        display_id,
        incoming,
        rtt_ms,
        now,
    } = dispatch;
    let missing = !secondary_decoders
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains_key(&display_id);
    if missing {
        let codec = active_negotiated
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .selected_codec;
        let prefer_hw = session.prefer_hardware_decoder();
        if let Ok((_, runner)) = spawn_decoder_runner_blocking(codec, prefer_hw).await {
            bind_decoder_idr_callback(&runner, idr_dispatcher, Some(display_id));
            session.bind_display_slot(display_id, runner.latest_frame_slot());
            secondary_decoders
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(display_id, runner);
            let mut init_gate = ViewerFrameRecoveryGate::new();
            init_gate.reset_awaiting_idr();
            secondary_gates.insert(display_id, init_gate);
        } else {
            return;
        }
    }

    let is_keyframe = (incoming.header.flags & FrameFlags::KEY_FRAME) != 0;
    let gate = secondary_gates.entry(display_id).or_default();
    let decoder_errored = secondary_decoders
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&display_id)
        .is_some_and(ViewerMediaRunner::take_decoder_idr_request);
    let mut req_idr = if decoder_errored && !is_keyframe {
        gate.on_submit_dropped(rtt_ms, now)
    } else {
        false
    };
    let decision = gate.on_multiplexed_frame(is_keyframe, rtt_ms, now);
    req_idr |= decision.request_idr;
    if decision.submit_to_decoder {
        let submitted = secondary_decoders
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .is_some_and(|runner| {
                runner.try_submit_encoded(EncodedFrame {
                    header: incoming.header,
                    payload: incoming.payload,
                })
            });
        if !submitted {
            req_idr |= gate.on_submit_dropped(rtt_ms, now);
        }
    }
    if req_idr {
        idr_dispatcher.request(Some(display_id), IdrReason::PacketLoss);
    }
}

pub(super) struct TelemetryTaskArgs {
    pub(super) session: Arc<LiveViewerSession>,
    pub(super) transport: Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    pub(super) runner_arc: Arc<Mutex<Option<ViewerMediaRunner>>>,
    pub(super) active_negotiated: Arc<Mutex<nndesk_application::StreamNegotiation>>,
    pub(super) hw_decoder: Arc<AtomicBool>,
    pub(super) rx_bytes_counter: Arc<AtomicU64>,
    pub(super) last_rtt_us: Arc<AtomicU64>,
    pub(super) last_encode_us: Arc<AtomicU32>,
    pub(super) last_decoded_activity_us: Arc<AtomicU64>,
    pub(super) idr_dispatcher: IdrRequestDispatcher,
    pub(super) generation: nndesk_domain::SessionGeneration,
    pub(super) cancel: CancellationToken,
}

/// 解析用于 HUD 与端到端延迟估算的权威网络 RTT（毫秒）：
/// - QUIC 传输层内核 SRTT（`peer_rtt_ms > 0`）直接反映当前活跃路径真实往返延迟，优先采用，
///   避免应用层 `TelemetryPing` 排队、丢包或旧中继路径历史残值把局域网 1~3ms 拉高到数十毫秒；
/// - 仅在传输层尚未采样到有效 SRTT（`peer_rtt_ms == 0`）时回退应用层 `ping_rtt_ms`。
pub const fn resolve_measured_rtt_ms(peer_rtt_ms: u32, ping_rtt_ms: u32) -> u32 {
    if peer_rtt_ms > 0 {
        peer_rtt_ms
    } else {
        ping_rtt_ms
    }
}

/// 遥测 `encode_ms` / `decode_ms` 指数加权移动平均（EWMA）平滑系数：
/// 避免偶发单帧 IDR 尖峰在随后静屏期将 HUD `frm.` 长时间钉红，同时保持对真实负载上升的快速响应。
pub const TELEMETRY_EWMA_ALPHA: f32 = 0.25;

/// 使用 EWMA（`alpha = 0.25`）平滑单帧编码/解码耗时（毫秒）：
/// - 仅在采样窗口内确实出现新帧（`has_new_frame == true`）或尚未初始化且样本有效（`> 0`）时吸纳新样本，
///   彻底杜绝静屏期反复用同一帧旧 IDR 尖峰迭代导致 EWMA 反向收敛到尖峰值的失真；
/// - 非有限或负样本自动忽略并维持当前平滑值。
pub fn update_telemetry_ewma_ms(
    smoothed: &mut Option<f32>,
    sample_ms: f32,
    has_new_frame: bool,
) -> f32 {
    if !sample_ms.is_finite() || sample_ms < 0.0 {
        return smoothed.unwrap_or(0.0);
    }
    match *smoothed {
        None => {
            if has_new_frame || sample_ms > 0.0 {
                *smoothed = Some(sample_ms);
                sample_ms
            } else {
                0.0
            }
        }
        Some(prev) => {
            if !has_new_frame {
                return prev;
            }
            let next = TELEMETRY_EWMA_ALPHA * sample_ms + (1.0 - TELEMETRY_EWMA_ALPHA) * prev;
            *smoothed = Some(next);
            next
        }
    }
}

/// 生成 `200ms` 交互无帧 `800ms` 看门狗检查与 `500ms` 遥测汇总协程。
pub(super) fn spawn_telemetry_and_watchdog_task(
    args: TelemetryTaskArgs,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut watchdog_tick = tokio::time::interval(Duration::from_millis(200));
        let mut telemetry_tick = tokio::time::interval(Duration::from_millis(500));
        let mut last_tick = Instant::now();
        let mut last_decoded_frames = 0u64;
        let mut last_decode_errors = 0u64;
        let mut last_dec_err_idr_at: Option<Instant> = None;
        let mut last_handled_interaction_us = 0u64;
        let mut last_watchdog_idr_at: Option<Instant> = None;
        let mut last_path_kind: Option<nndesk_domain::TransportPathKind> = None;
        let mut smoothed_encode_ms: Option<f32> = None;
        let mut smoothed_decode_ms: Option<f32> = None;
        let mut ping_seq = 1u64;

        loop {
            tokio::select! {
                _ = args.cancel.cancelled() => break,
                _ = watchdog_tick.tick() => {
                    let interaction_us = args.session.last_interaction_us();
                    let decoded_us = args.last_decoded_activity_us.load(Ordering::Acquire);
                    let now_us = now_unix_us();
                    if interaction_us > 0
                        && interaction_us > decoded_us
                        && interaction_us > last_handled_interaction_us
                        && now_us.saturating_sub(interaction_us) >= INTERACTIVE_NO_FRAME_WATCHDOG_US
                        && last_watchdog_idr_at
                            .is_none_or(|prev| prev.elapsed() >= Duration::from_millis(800))
                    {
                        last_handled_interaction_us = interaction_us;
                        last_watchdog_idr_at = Some(Instant::now());
                        args.idr_dispatcher.request(None, IdrReason::PacketLoss);
                    }
                }
                _ = telemetry_tick.tick() => {
                    let _ = args.transport
                        .send_datagram(&DatagramPacket::TelemetryPing {
                            seq: ping_seq,
                            client_ts_us: now_unix_us(),
                        })
                        .await;
                    ping_seq = ping_seq.saturating_add(1);

                    let dt = last_tick.elapsed().as_secs_f32().max(0.05);
                    last_tick = Instant::now();
                    let rx_bytes = args.rx_bytes_counter.swap(0, Ordering::Relaxed);
                    let bitrate_kbps = ((rx_bytes as f64 * 8.0) / (f64::from(dt) * 1000.0)) as u32;
                    let peer_stats = args.transport.stats();
                    if last_path_kind.is_some_and(|prev| prev != peer_stats.path_kind) {
                        // 活跃路径切换（如 Relay -> DirectLan）时清零旧路径应用层 Ping 残值。
                        args.last_rtt_us.store(0, Ordering::Relaxed);
                    }
                    last_path_kind = Some(peer_stats.path_kind);
                    let (decoded_total, decode_errors_total, decode_ms) = args.runner_arc
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .map_or((last_decoded_frames, last_decode_errors, 0.0), |runner| {
                            let st = runner.stats();
                            (st.decoded_frames, st.decode_errors, st.last_decode_time_us as f32 / 1000.0)
                        });
                    if decode_errors_total > last_decode_errors {
                        last_decode_errors = decode_errors_total;
                        if last_dec_err_idr_at
                            .is_none_or(|prev| prev.elapsed() >= Duration::from_secs(1))
                        {
                            last_dec_err_idr_at = Some(Instant::now());
                            args.idr_dispatcher.request(None, IdrReason::DecoderReset);
                        }
                    }
                    let delta_frames = decoded_total.saturating_sub(last_decoded_frames);
                    if delta_frames > 0 {
                        args.last_decoded_activity_us.store(now_unix_us(), Ordering::Release);
                    }
                    last_decoded_frames = decoded_total;
                    let fps = delta_frames as f32 / dt;
                    let ping_rtt_ms = (args.last_rtt_us.load(Ordering::Relaxed) / 1000) as u32;
                    let measured_rtt = resolve_measured_rtt_ms(peer_stats.rtt_ms, ping_rtt_ms);
                    let raw_encode_ms = args.last_encode_us.load(Ordering::Relaxed) as f32 / 1000.0;
                    let has_new_frame = delta_frames > 0;
                    let encode_ms =
                        update_telemetry_ewma_ms(&mut smoothed_encode_ms, raw_encode_ms, has_new_frame);
                    let decode_ms =
                        update_telemetry_ewma_ms(&mut smoothed_decode_ms, decode_ms, has_new_frame);
                    let e2e_est_ms = (measured_rtt as f32 * 0.5 + encode_ms + decode_ms)
                        .ceil()
                        .max(0.0) as u32;
                    let neg_now = args.active_negotiated.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    let actual_w = args.session.actual_width.load(Ordering::Relaxed);
                    let actual_h = args.session.actual_height.load(Ordering::Relaxed);
                    let (width, height) = if actual_w > 0 && actual_h > 0 {
                        (actual_w, actual_h)
                    } else {
                        (neg_now.width, neg_now.height)
                    };
                    let local_direct_addrs = args.session.orchestrator.local_direct_addrs();
                    let local_addr =
                        select_local_display_ip(peer_stats.path_kind, &local_direct_addrs);
                    let snapshot = TelemetrySnapshot {
                        path_kind: peer_stats.path_kind,
                        rtt_ms: measured_rtt,
                        encode_ms,
                        decode_ms,
                        e2e_est_ms: e2e_est_ms.max(measured_rtt),
                        fps,
                        bitrate_kbps: bitrate_kbps.max(peer_stats.rx_bitrate_kbps),
                        packet_loss_pct: peer_stats.packet_loss_pct,
                        width,
                        height,
                        codec: Some(neg_now.selected_codec),
                        hw_accelerated: args.hw_decoder.load(Ordering::Relaxed),
                        chroma: Some(neg_now.chroma),
                        remote_addr: peer_stats.remote_addr,
                        local_addr,
                    };
                    if let Err(err) = args.session.orchestrator.record_telemetry(args.generation, snapshot) {
                        debug!("遥测写入因会话代次变化终止：{err}");
                        break;
                    }
                }
            }
        }
    })
}
