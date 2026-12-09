//! 主控端专用高优先级解码管线线程（`ViewerMediaRunner`）：
//! 通过有界 `crossbeam-channel` 零阻塞接收编码帧，驱动 `VideoDecoder` 写入深度=1 的 `AtomicLatestFrameSlot`；
//! 解码报错、入站满队丢包、冲刷后孤立 P 帧返回 `Ok(None)` 时立即触发 `on_idr_needed` 回调请求 IDR，
//! 在未真正解出 IDR 关键帧前每 `500ms` 自动周期催促自愈，连续报错 ≥3 次自动原地热重建解码器。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};
use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{DecodedFrame, EncodedFrame, VideoDecoder},
};
use nndesk_domain::VideoCodecKind;
use nndesk_protocol::{FrameFlags, compute_frame_delay_ms};
use tracing::{info, warn};

use crate::{
    codec::{DecoderFactory, annex_b::ParameterSetCache},
    frame_pool::{AtomicLatestFrameSlot, FrameBufferPool},
    pipeline::{
        HighResTimerGuard, elevate_current_thread_priority, join_with_deadline,
        viewer_recovery::{
            DECODER_SILENT_STALL_IDR_THRESHOLD, DECODER_SILENT_STALL_PACKET_THRESHOLD,
            ORPHAN_NONE_STREAK_THRESHOLD, ViewerIdrRecoveryState, prime_rebuilt_decoder,
            publish_decoded_frame, rebuild_hardware_preference_order,
        },
    },
};

/// 连续解码报错触发解码器原地热重建的阈值（≥3 次）。
pub const DECODER_REBUILD_ERROR_THRESHOLD: u32 = 3;

/// 解码线程进入 `awaiting_idr` 等待态后，若迟迟未收到有效 IDR 解出画面，自动周期催促 `on_idr_needed` 的间隔（500ms）。
pub const VIEWER_IDR_STALL_RETRY_INTERVAL: Duration = Duration::from_millis(500);

/// 解码器需要远端立即补发 IDR 关键帧时的无耦合通知回调。
pub type ViewerIdrNeededCallback = Arc<dyn Fn() + Send + Sync>;

/// 解码器原地重建闭包签名：输入 `(codec, prefer_hardware)` 返回全新解码器实例。
pub type DecoderRebuilder =
    Box<dyn FnMut(VideoCodecKind, bool) -> Result<Box<dyn VideoDecoder>, AppError> + Send>;

enum ViewerCommand {
    Packet(EncodedFrame),
    Flush,
    Stop,
}

/// 主控端解码管线运行统计快照（含单帧编码+解码微秒耗时，供 HUD 计算 `ms frm.`）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ViewerMediaStats {
    pub decoded_frames: u64,
    pub decode_errors: u64,
    pub decoder_rebuilds: u64,
    pub dropped_input_packets: u64,
    pub overwritten_decoded_frames: u64,
    pub last_encode_time_us: u32,
    pub last_decode_time_us: u32,
}

impl ViewerMediaStats {
    /// 计算最近一帧端到端编码+解码处理耗时 `ms frm.`（毫秒）。
    pub fn frame_delay_ms(&self) -> f32 {
        compute_frame_delay_ms(self.last_encode_time_us, self.last_decode_time_us)
    }
}

pub(crate) struct SharedViewerCounters {
    pub(crate) decoded_frames: AtomicU64,
    pub(crate) decode_errors: AtomicU64,
    pub(crate) decoder_rebuilds: AtomicU64,
    pub(crate) dropped_input_packets: AtomicU64,
    pub(crate) overwritten_decoded_frames: AtomicU64,
    pub(crate) last_encode_time_us: AtomicU32,
    pub(crate) last_decode_time_us: AtomicU32,
}

impl SharedViewerCounters {
    fn new() -> Self {
        Self {
            decoded_frames: AtomicU64::new(0),
            decode_errors: AtomicU64::new(0),
            decoder_rebuilds: AtomicU64::new(0),
            dropped_input_packets: AtomicU64::new(0),
            overwritten_decoded_frames: AtomicU64::new(0),
            last_encode_time_us: AtomicU32::new(0),
            last_decode_time_us: AtomicU32::new(0),
        }
    }

    fn snapshot(&self) -> ViewerMediaStats {
        ViewerMediaStats {
            decoded_frames: self.decoded_frames.load(Ordering::Relaxed),
            decode_errors: self.decode_errors.load(Ordering::Relaxed),
            decoder_rebuilds: self.decoder_rebuilds.load(Ordering::Relaxed),
            dropped_input_packets: self.dropped_input_packets.load(Ordering::Relaxed),
            overwritten_decoded_frames: self.overwritten_decoded_frames.load(Ordering::Relaxed),
            last_encode_time_us: self.last_encode_time_us.load(Ordering::Relaxed),
            last_decode_time_us: self.last_decode_time_us.load(Ordering::Relaxed),
        }
    }
}

/// 主控端独立解码 OS 线程运行器。
pub struct ViewerMediaRunner {
    input_tx: Sender<ViewerCommand>,
    latest_slot: Arc<AtomicLatestFrameSlot<DecodedFrame>>,
    needs_idr: Arc<AtomicBool>,
    input_drop_flag: Arc<AtomicBool>,
    on_idr_needed: Arc<Mutex<Option<ViewerIdrNeededCallback>>>,
    stop_flag: Arc<AtomicBool>,
    counters: Arc<SharedViewerCounters>,
    join_handle: Option<JoinHandle<()>>,
}

impl ViewerMediaRunner {
    /// 启动高优先级解码 OS 线程；连续解码失败 ≥3 次时默认通过 `DecoderFactory::create` 原地热重建解码器。
    pub fn spawn(
        decoder: Box<dyn VideoDecoder>,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        Self::spawn_with_rebuilder(
            decoder,
            input_queue_depth,
            recycle_pool,
            Box::new(|codec, prefer_hw| DecoderFactory::create(codec, prefer_hw).map(|(_, d)| d)),
        )
    }

    /// 启动带自定义原地重建工厂的高优先级解码线程。
    pub fn spawn_with_rebuilder(
        decoder: Box<dyn VideoDecoder>,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
        rebuilder: DecoderRebuilder,
    ) -> Result<Self, AppError> {
        let (input_tx, input_rx) = bounded::<ViewerCommand>(input_queue_depth.max(2));
        let latest_slot = Arc::new(AtomicLatestFrameSlot::<DecodedFrame>::new());
        let needs_idr = Arc::new(AtomicBool::new(false));
        let input_drop_flag = Arc::new(AtomicBool::new(false));
        let on_idr_needed = Arc::new(Mutex::new(None));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(SharedViewerCounters::new());

        let ctx = ViewerLoopContext {
            decoder,
            rebuilder,
            input_rx,
            latest_slot: Arc::clone(&latest_slot),
            needs_idr: Arc::clone(&needs_idr),
            input_drop_flag: Arc::clone(&input_drop_flag),
            on_idr_needed: Arc::clone(&on_idr_needed),
            recycle_pool,
            stop_flag: Arc::clone(&stop_flag),
            counters: Arc::clone(&counters),
        };
        let join_handle = thread::Builder::new()
            .name("nndesk-viewer-media".to_owned())
            .spawn(move || {
                let _timer_guard = HighResTimerGuard::acquire();
                elevate_current_thread_priority();
                run_viewer_loop(ctx);
            })
            .map_err(|err| AppError::Media(format!("启动主控端解码线程失败：{err}")))?;

        Ok(Self {
            input_tx,
            latest_slot,
            needs_idr,
            input_drop_flag,
            on_idr_needed,
            stop_flag,
            counters,
            join_handle: Some(join_handle),
        })
    }

    /// 注册或更新解码需要 IDR 时的通知回调；若绑定前解码线程已处于等待 IDR 状态则立即触发一次消除竞态。
    pub fn set_on_idr_needed(&self, callback: ViewerIdrNeededCallback) {
        let immediate = Arc::clone(&callback);
        if let Ok(mut guard) = self.on_idr_needed.lock() {
            *guard = Some(callback);
        }
        if self.needs_idr.load(Ordering::Acquire) {
            immediate();
        }
    }

    /// 原子消费一次解码线程上报的“急需 IDR 自愈”信号。
    pub fn take_decoder_idr_request(&self) -> bool {
        self.needs_idr.swap(false, Ordering::AcqRel)
    }

    /// 零阻塞向解码线程投递一帧压缩包；若解码队列已满则返回 `false`、计入丢弃统计并标记解码参考链断裂待恢复。
    pub fn try_submit_encoded(&self, packet: EncodedFrame) -> bool {
        match self.input_tx.try_send(ViewerCommand::Packet(packet)) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.counters
                    .dropped_input_packets
                    .fetch_add(1, Ordering::Relaxed);
                self.input_drop_flag.store(true, Ordering::Release);
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    /// 通知解码器清空内部参考帧缓存与最新帧槽（用于切屏或断线重连后立即接受新 IDR）。
    pub fn request_flush(&self) {
        let _ = self.latest_slot.clear();
        let _ = self.input_tx.try_send(ViewerCommand::Flush);
    }

    /// 返回共享的深度=1 最新解码帧槽引用，供 UI 渲染线程无锁拉取最新画面。
    pub fn latest_frame_slot(&self) -> Arc<AtomicLatestFrameSlot<DecodedFrame>> {
        Arc::clone(&self.latest_slot)
    }

    /// 返回当前解码统计快照。
    pub fn stats(&self) -> ViewerMediaStats {
        self.counters.snapshot()
    }

    /// 返回最新一帧真实端到端编码+解码处理耗时 `ms frm.`（毫秒）。
    pub fn last_frame_delay_ms(&self) -> f32 {
        self.stats().frame_delay_ms()
    }

    /// 在给定 `ShutdownDeadline` 内优雅停止解码线程、唤醒所有渲染等待方并回收硬件解码器。
    pub fn shutdown(&mut self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.stop_runner(deadline)
    }

    fn stop_runner(&mut self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.stop_flag.store(true, Ordering::Release);
        self.latest_slot.close();
        let _ = self.input_tx.try_send(ViewerCommand::Stop);
        join_with_deadline(&mut self.join_handle, deadline, "nndesk-viewer-media")
    }
}

impl Drop for ViewerMediaRunner {
    fn drop(&mut self) {
        let _ = self.stop_runner(ShutdownDeadline::from_timeout(Duration::from_secs(2)));
    }
}

struct ViewerLoopContext {
    decoder: Box<dyn VideoDecoder>,
    rebuilder: DecoderRebuilder,
    input_rx: Receiver<ViewerCommand>,
    latest_slot: Arc<AtomicLatestFrameSlot<DecodedFrame>>,
    needs_idr: Arc<AtomicBool>,
    input_drop_flag: Arc<AtomicBool>,
    on_idr_needed: Arc<Mutex<Option<ViewerIdrNeededCallback>>>,
    recycle_pool: Option<FrameBufferPool>,
    stop_flag: Arc<AtomicBool>,
    counters: Arc<SharedViewerCounters>,
}

/// 合并当前解码线程待处理指令队列，在严格不破坏 P 帧参考链的前提下实现 0ms 追平：
/// - 出现 `Stop` 时立即丢弃前方未解码帧，保证会话关闭瞬间退出；
/// - 出现 `Flush` 时丢弃最后一个 `Flush` 之前的所有旧包，并对 `Flush` 之后的积压包继续执行 IDR 快进；
/// - 存在更新的 IDR 关键帧时跳过其前面注定被覆写的旧 P/I 帧，避免窗口缩放/卡顿后浪费多帧硬解与 BGRA 转色开销；
/// - 无 `Stop`/`Flush`/更新 IDR 时保持严格 FIFO 顺序，绝不误丢在途参考 P 帧。
fn coalesce_pending_viewer_commands(pending: &mut VecDeque<ViewerCommand>) {
    if pending.len() <= 1 {
        return;
    }
    if pending.iter().any(|cmd| matches!(cmd, ViewerCommand::Stop)) {
        pending.clear();
        pending.push_back(ViewerCommand::Stop);
        return;
    }
    let start_offset = if let Some(last_flush) = pending
        .iter()
        .rposition(|cmd| matches!(cmd, ViewerCommand::Flush))
    {
        if last_flush > 0 {
            pending.drain(..last_flush);
        }
        1usize
    } else {
        0usize
    };
    if let Some(last_idr) = pending
        .iter()
        .enumerate()
        .skip(start_offset)
        .rev()
        .find_map(|(idx, cmd)| match cmd {
            ViewerCommand::Packet(pkt) if (pkt.header.flags & FrameFlags::KEY_FRAME) != 0 => {
                Some(idx)
            }
            _ => None,
        })
        && last_idr > start_offset
    {
        pending.drain(start_offset..last_idr);
    }
}

fn run_viewer_loop(ctx: ViewerLoopContext) {
    let ViewerLoopContext {
        mut decoder,
        mut rebuilder,
        input_rx,
        latest_slot,
        needs_idr,
        input_drop_flag,
        on_idr_needed,
        recycle_pool,
        stop_flag,
        counters,
    } = ctx;

    let mut consecutive_errors: u32 = 0;
    let mut consecutive_none_packets: u32 = 0;
    let mut consecutive_none_idrs: u32 = 0;
    let mut consecutive_hw_rebuilds: u32 = 0;
    let mut param_cache = ParameterSetCache::new();
    let mut idr_guard = ViewerIdrRecoveryState::default();
    let mut pending_cmds: VecDeque<ViewerCommand> = VecDeque::with_capacity(16);

    while !stop_flag.load(Ordering::Acquire) {
        if input_drop_flag.swap(false, Ordering::AcqRel) {
            idr_guard.mark_idr_needed(&needs_idr, &on_idr_needed, Instant::now());
        }
        while let Ok(cmd) = input_rx.try_recv() {
            pending_cmds.push_back(cmd);
        }
        if pending_cmds.is_empty() {
            match input_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(cmd) => {
                    pending_cmds.push_back(cmd);
                    while let Ok(more) = input_rx.try_recv() {
                        pending_cmds.push_back(more);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    idr_guard.poll_periodic_retry(&needs_idr, &on_idr_needed, Instant::now());
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        coalesce_pending_viewer_commands(&mut pending_cmds);
        let Some(next_cmd) = pending_cmds.pop_front() else {
            continue;
        };
        match next_cmd {
            ViewerCommand::Stop => break,
            ViewerCommand::Flush => {
                consecutive_errors = 0;
                consecutive_none_packets = 0;
                consecutive_none_idrs = 0;
                idr_guard.on_flush(Instant::now());
                decoder.flush();
                if let Some(old) = latest_slot.clear()
                    && let Some(pool) = &recycle_pool
                {
                    pool.recycle(old.data);
                }
            }
            ViewerCommand::Packet(packet) => {
                let pkt_codec = packet
                    .header
                    .codec_kind()
                    .unwrap_or_else(|_| decoder.kind());
                if pkt_codec != decoder.kind() {
                    param_cache.clear();
                    idr_guard.saw_idr_since_reset = false;
                    idr_guard.orphan_none_streak = 0;
                    consecutive_errors = 0;
                    consecutive_none_packets = 0;
                    consecutive_none_idrs = 0;
                    consecutive_hw_rebuilds = 0;
                    if let Ok(switched) = rebuilder(pkt_codec, decoder.is_hardware()) {
                        decoder = switched;
                        counters.decoder_rebuilds.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let au_summary = param_cache.inspect_and_update(pkt_codec, &packet.payload);
                let pkt_is_idr = au_summary.has_idr
                    || packet
                        .header
                        .frame_flags()
                        .is_ok_and(FrameFlags::is_key_frame);
                if pkt_is_idr {
                    idr_guard.saw_idr_since_reset = true;
                    idr_guard.orphan_none_streak = 0;
                }

                let mut trigger_rebuild_reason: Option<&'static str> = None;
                // 优先从 `recycle_pool` 复用先前在 `AtomicLatestFrameSlot` 被覆写或 `Flush` 冲刷归还的缓冲；
                // 注：稳态已提交至 UI 渲染的帧缓冲由 `gpui::RenderImage` 独占持有（其内部 `SmallVec<[Frame; 1]>` 为私有字段无法抽回），
                // 该池仍有效消除帧突发与窗口最小化后台推帧期间的反复大块分配。
                let decode_result = if let Some(pool) = &recycle_pool {
                    let mut pooled = pool.acquire_reusable_len(0);
                    decoder.decode_into(&packet, pooled.as_vec_mut())
                } else {
                    decoder.decode(&packet)
                };
                match decode_result {
                    Ok(Some(decoded)) => {
                        consecutive_errors = 0;
                        consecutive_none_packets = 0;
                        consecutive_none_idrs = 0;
                        consecutive_hw_rebuilds = 0;
                        idr_guard.orphan_none_streak = 0;
                        idr_guard.post_flush_deadline = None;
                        if pkt_is_idr {
                            idr_guard.on_idr_decoded(&needs_idr);
                        }
                        publish_decoded_frame(
                            decoded,
                            packet.header.encode_time_us,
                            &latest_slot,
                            recycle_pool.as_ref(),
                            &counters,
                        );
                    }
                    Ok(None) => {
                        consecutive_errors = 0;
                        if packet.header.frame_seq > 0 && !packet.payload.is_empty() {
                            if !pkt_is_idr && !idr_guard.saw_idr_since_reset {
                                // 尚未收到首帧 IDR 前的孤立 P 帧属于正常等待（如高 RTT 广域网/中继切屏后），
                                // 仅触发 IDR 催促而绝不计入静默卡死重建，避免误将健康硬解降级为软解。
                                idr_guard.orphan_none_streak =
                                    idr_guard.orphan_none_streak.saturating_add(1);
                                if idr_guard.orphan_none_streak >= ORPHAN_NONE_STREAK_THRESHOLD {
                                    idr_guard.mark_idr_needed(
                                        &needs_idr,
                                        &on_idr_needed,
                                        Instant::now(),
                                    );
                                }
                            } else {
                                consecutive_none_packets =
                                    consecutive_none_packets.saturating_add(1);
                                if pkt_is_idr {
                                    consecutive_none_idrs = consecutive_none_idrs.saturating_add(1);
                                }
                                if consecutive_none_idrs >= DECODER_SILENT_STALL_IDR_THRESHOLD
                                    || consecutive_none_packets
                                        >= DECODER_SILENT_STALL_PACKET_THRESHOLD
                                {
                                    warn!(
                                        consecutive_none_packets,
                                        consecutive_none_idrs,
                                        frame_seq = packet.header.frame_seq,
                                        "主控端解码器连续吞包无输出，判定为静默卡死并触发重建与 IDR 自愈"
                                    );
                                    idr_guard.mark_idr_needed(
                                        &needs_idr,
                                        &on_idr_needed,
                                        Instant::now(),
                                    );
                                    trigger_rebuild_reason = Some("静默卡死达阈值");
                                }
                            }
                        }
                    }
                    Err(err) => {
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        counters.decode_errors.fetch_add(1, Ordering::Relaxed);
                        warn!(
                            consecutive_errors,
                            frame_seq = packet.header.frame_seq,
                            "主控端单帧解码失败：{err}"
                        );
                        idr_guard.mark_idr_needed(&needs_idr, &on_idr_needed, Instant::now());

                        if consecutive_errors >= DECODER_REBUILD_ERROR_THRESHOLD {
                            trigger_rebuild_reason = Some("连续解码报错达阈值");
                        }
                    }
                }
                if let Some(reason) = trigger_rebuild_reason {
                    let prefs = rebuild_hardware_preference_order(
                        decoder.is_hardware(),
                        consecutive_hw_rebuilds,
                    );
                    let rebuilt = rebuilder(pkt_codec, prefs[0]).or_else(|first_err| {
                        if prefs[1] != prefs[0] {
                            rebuilder(pkt_codec, prefs[1])
                        } else {
                            Err(first_err)
                        }
                    });
                    match rebuilt {
                        Ok(new_dec) => {
                            let new_is_hw = new_dec.is_hardware();
                            decoder = new_dec;
                            consecutive_errors = 0;
                            consecutive_none_packets = 0;
                            consecutive_none_idrs = 0;
                            consecutive_hw_rebuilds = if new_is_hw {
                                consecutive_hw_rebuilds.saturating_add(1)
                            } else {
                                0
                            };
                            counters.decoder_rebuilds.fetch_add(1, Ordering::Relaxed);
                            info!(
                                ?pkt_codec,
                                reason,
                                hardware = new_is_hw,
                                "已完成解码器原地重建并注入缓存参数集"
                            );
                            if let Some(recovered) = prime_rebuilt_decoder(
                                decoder.as_mut(),
                                pkt_codec,
                                &param_cache,
                                &packet,
                                pkt_is_idr,
                            ) {
                                consecutive_hw_rebuilds = 0;
                                if pkt_is_idr {
                                    idr_guard.on_idr_decoded(&needs_idr);
                                }
                                publish_decoded_frame(
                                    recovered,
                                    packet.header.encode_time_us,
                                    &latest_slot,
                                    recycle_pool.as_ref(),
                                    &counters,
                                );
                            }
                        }
                        Err(rebuild_err) => {
                            warn!(
                                "原地重建解码器失败（{reason}），回退 flush 清空 DPB：{rebuild_err}"
                            );
                            decoder.flush();
                            consecutive_errors = 0;
                            consecutive_none_packets = 0;
                            consecutive_none_idrs = 0;
                        }
                    }
                }
                if decoder.take_idr_request() {
                    idr_guard.mark_idr_needed(&needs_idr, &on_idr_needed, Instant::now());
                }
                idr_guard.poll_periodic_retry(&needs_idr, &on_idr_needed, Instant::now());
            }
        }
    }
    latest_slot.close();
}
