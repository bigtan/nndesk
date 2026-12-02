//! 主控端实时会话运行时（`LiveViewerSession`）：驱动 `ViewerSessionOrchestrator` 建链与重连、
//! 拉起硬件/软件 `ViewerMediaRunner` 解码管线、采集实时端到端遥测并推送最新帧到 GPUI 画布。
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ControlMessage, FileTransferService, IdrReason, ShutdownDeadline,
    ViewerConnectRequest, ViewerSessionOrchestrator, ViewerSessionSnapshot,
    ports::{
        media::{AudioFrame, AudioPlayer, DecodedFrame, EncodedFrame},
        system::ClipboardPort,
        transport::{PeerTransport, TransportEndpoint},
    },
};
use nndesk_domain::{SessionGeneration, SessionId, SessionPhase, StreamProfile, TelemetrySnapshot};
use nndesk_media::{
    AtomicLatestFrameSlot, CpalAudioPlayer, DecoderFactory, FrameBufferPool, ViewerMediaRunner,
};
use nndesk_protocol::DatagramPacket;
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use crate::shared_peer::{is_access_denied_or_uac_reason, now_unix_us};

/// 主控端活跃会话内部运行任务与解码线程集合。
struct ActiveViewerPipelines {
    cancel: CancellationToken,
    decoder_runner: Arc<Mutex<Option<ViewerMediaRunner>>>,
    hw_decoder: bool,
    tasks: Vec<JoinHandle<()>>,
}

impl ActiveViewerPipelines {
    /// 按共享截止时间停止全部接收任务与解码 OS 线程。
    async fn shutdown(self, deadline: ShutdownDeadline) {
        self.cancel.cancel();
        let runner = self
            .decoder_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(mut runner) = runner {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = runner.shutdown(deadline);
            })
            .await;
        }
        for handle in self.tasks {
            handle.abort();
            let remaining = deadline.remaining();
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, handle).await;
            }
        }
    }
}

/// 单个主控端远程桌面窗口绑定的实时会话运行时。
pub struct LiveViewerSession {
    pub(crate) device_name: String,
    pub(crate) runtime: tokio::runtime::Handle,
    pub(crate) orchestrator: Arc<ViewerSessionOrchestrator>,
    pub(crate) request: Mutex<ViewerConnectRequest>,
    pub(crate) file_transfer: Arc<FileTransferService>,
    pub(crate) clipboard: Option<Arc<dyn ClipboardPort>>,
    pub(crate) diagnostics_dir: PathBuf,
    pub(crate) prefer_hardware_decoder: bool,
    pub(crate) enable_audio_playback: bool,
    pub(crate) host_muted: AtomicBool,
    pub(crate) mic_passthrough: AtomicBool,
    uac_warning: AtomicBool,
    remote_failure: Mutex<Option<(SessionGeneration, String)>>,
    latest_slot: Mutex<Arc<AtomicLatestFrameSlot<DecodedFrame>>>,
    last_rendered_frame: Mutex<Option<DecodedFrame>>,
    active_pipelines: AsyncMutex<Option<ActiveViewerPipelines>>,
}

/// 创建 `LiveViewerSession` 所需的结构化初始化参数，避免过多位置参数造成调用歧义。
pub struct ViewerSessionInit {
    pub device_name: String,
    pub runtime: tokio::runtime::Handle,
    pub endpoint: Arc<dyn TransportEndpoint>,
    pub request: ViewerConnectRequest,
    pub file_transfer: Arc<FileTransferService>,
    pub clipboard: Option<Arc<dyn ClipboardPort>>,
    pub diagnostics_dir: PathBuf,
    pub prefer_hardware_decoder: bool,
    pub enable_audio_playback: bool,
}

impl LiveViewerSession {
    /// 创建处于 `Idle` 态的主控端实时会话实例，后续通过 `connect_and_start` 启动真实 Iroh 建链与解码。
    pub fn create(init: ViewerSessionInit) -> Result<Arc<Self>, AppError> {
        let orchestrator = Arc::new(ViewerSessionOrchestrator::new(
            init.endpoint,
            init.request.target.endpoint_id.clone(),
            init.request.device_id,
            init.request.access_mode,
            init.request.profile.clone(),
        )?);
        Ok(Arc::new(Self {
            device_name: init.device_name,
            runtime: init.runtime,
            orchestrator,
            request: Mutex::new(init.request),
            file_transfer: init.file_transfer,
            clipboard: init.clipboard,
            diagnostics_dir: init.diagnostics_dir,
            prefer_hardware_decoder: init.prefer_hardware_decoder,
            enable_audio_playback: init.enable_audio_playback,
            host_muted: AtomicBool::new(false),
            mic_passthrough: AtomicBool::new(false),
            uac_warning: AtomicBool::new(false),
            remote_failure: Mutex::new(None),
            latest_slot: Mutex::new(Arc::new(AtomicLatestFrameSlot::new())),
            last_rendered_frame: Mutex::new(None),
            active_pipelines: AsyncMutex::new(None),
        }))
    }

    /// 返回当前会话稳定领域主键，供组合根注册表精确索引与摘除。
    pub fn session_id(&self) -> SessionId {
        self.orchestrator.snapshot().session_id
    }

    /// 返回被控端是否触发 UAC / 安全桌面访问拒绝提示（供会话窗顶部告警条消费）。
    pub fn uac_warning(&self) -> bool {
        self.uac_warning.load(Ordering::Relaxed)
    }

    /// 返回当前只读会话快照；若因远端异常关闭或断线导致退出，投影为 `Failed` 与可读 `last_error`。
    pub fn snapshot(&self) -> ViewerSessionSnapshot {
        let mut snap = self.orchestrator.snapshot();
        if snap.phase == SessionPhase::Closed
            && let Some((failed_gen, reason)) = self
                .remote_failure
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
            && *failed_gen == snap.generation
        {
            snap.phase = SessionPhase::Failed;
            snap.last_error = Some(reason.clone());
        }
        snap
    }

    /// 判断当前会话是否仍持有运行中的 `ViewerMediaRunner` 解码线程，供资源回收测试核验。
    pub async fn is_decoder_running(&self) -> bool {
        let guard = self.active_pipelines.lock().await;
        guard.as_ref().is_some_and(|pipelines| {
            pipelines
                .decoder_runner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some()
        })
    }

    /// 非阻塞拉取最新一帧已解码 BGRA 画面，供 GPUI 窗口刷新回调直接推入 `RemoteSessionView`。
    pub fn take_latest_decoded_frame(&self) -> Option<DecodedFrame> {
        let slot = self
            .latest_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let frame = slot.take_latest()?;
        *self
            .last_rendered_frame
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(frame.clone());
        Some(frame)
    }

    /// 返回最近一帧画面快照（用于控制中心“截屏”功能导出真实 PNG）。
    pub fn last_frame_snapshot(&self) -> Option<DecodedFrame> {
        self.last_rendered_frame
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 执行真实 Iroh QUIC 建链、鉴权、流协商并立即启动硬件/软件解码线程与四平面后台接收泵。
    pub async fn connect_and_start(
        self: &Arc<Self>,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        self.clear_remote_failure();
        let req = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let snapshot = self.orchestrator.connect(req, deadline).await?;
        self.start_media_and_rx_loops(&snapshot).await?;
        Ok(snapshot)
    }

    /// 断开旧管线后以新代次重新建链并恢复解码与遥测采样。
    pub async fn reconnect_and_restart(
        self: &Arc<Self>,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        self.clear_remote_failure();
        self.stop_active_pipelines(deadline).await;
        let req = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let snapshot = self.orchestrator.reconnect(reason, req, deadline).await?;
        self.start_media_and_rx_loops(&snapshot).await?;
        Ok(snapshot)
    }

    /// 按统一绝对截止时间停止解码线程、收发循环、释放末帧缓冲并优雅关闭底层 Iroh 传输连接。
    pub async fn disconnect_and_stop(
        &self,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        self.clear_remote_failure();
        self.stop_active_pipelines(deadline).await;
        *self
            .last_rendered_frame
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.orchestrator.disconnect(reason, deadline).await
    }

    /// 清除历史远端异常断开错误与 UAC 安全桌面告警标记。
    fn clear_remote_failure(&self) {
        *self
            .remote_failure
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.uac_warning.store(false, Ordering::Relaxed);
    }

    /// 根据协商完成的编码标准启动 `ViewerMediaRunner` 及 Plane 0/1/2 异步接收与遥测任务。
    async fn start_media_and_rx_loops(
        self: &Arc<Self>,
        snapshot: &ViewerSessionSnapshot,
    ) -> Result<(), AppError> {
        self.stop_active_pipelines(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
            .await;

        let transport = self
            .orchestrator
            .active_transport()
            .ok_or_else(|| AppError::InvalidState("会话建链后缺少活跃传输句柄".to_owned()))?;
        let negotiated = snapshot
            .negotiated
            .clone()
            .ok_or_else(|| AppError::InvalidState("会话建链后缺少流协商参数".to_owned()))?;

        let (backend, decoder) =
            DecoderFactory::create(negotiated.selected_codec, self.prefer_hardware_decoder)?;
        let hw_decoder = backend.is_hardware();
        let pool = FrameBufferPool::new(4, 16 * 1024 * 1024);
        let runner = ViewerMediaRunner::spawn(decoder, 4, Some(pool))?;
        let slot = runner.latest_frame_slot();
        *self.latest_slot.lock().unwrap_or_else(|p| p.into_inner()) = Arc::clone(&slot);

        let runner_arc = Arc::new(Mutex::new(Some(runner)));
        let cancel = CancellationToken::new();
        let generation = snapshot.generation;
        let rx_bytes_counter = Arc::new(AtomicU64::new(0));
        let last_rtt_ms = Arc::new(AtomicU32::new(0));
        let mut tasks = Vec::new();

        // 1. Plane 2 视频帧接收循环：送入零缓冲解码器，若序号断层或队列满立即发 PLI/IDR。
        let t_video = Arc::clone(&transport);
        let r_video = Arc::clone(&runner_arc);
        let orch_video = Arc::clone(&self.orchestrator);
        let bytes_video = Arc::clone(&rx_bytes_counter);
        let c_video = cancel.clone();
        tasks.push(tokio::spawn(async move {
            let mut last_seq: Option<u64> = None;
            loop {
                let incoming = tokio::select! {
                    _ = c_video.cancelled() => break,
                    res = t_video.recv_video_frame() => match res {
                        Ok(Some(frame)) => frame,
                        Ok(None) | Err(_) => break,
                    }
                };
                bytes_video.fetch_add(incoming.payload.len() as u64, Ordering::Relaxed);
                let seq_gap = last_seq.is_some_and(|prev| incoming.header.frame_seq > prev + 1);
                last_seq = Some(incoming.header.frame_seq);
                let submitted = r_video
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                    .is_some_and(|runner| {
                        runner.try_submit_encoded(EncodedFrame {
                            header: incoming.header,
                            payload: incoming.payload,
                        })
                    });
                if !submitted || seq_gap {
                    let _ = orch_video.request_idr(IdrReason::PacketLoss).await;
                }
            }
        }));

        // 2. Plane 0 控制消息接收循环（剪贴板同步、Pong RTT、远端关闭或意外断线主动切入失败态）。
        let t_ctrl = Arc::clone(&transport);
        let clip_ctrl = self.clipboard.clone();
        let rtt_ctrl = Arc::clone(&last_rtt_ms);
        let r_ctrl = Arc::clone(&runner_arc);
        let session_ctrl = Arc::clone(self);
        let c_ctrl = cancel.clone();
        tasks.push(tokio::spawn(async move {
            let mut remote_disconnect_reason: Option<String> = None;
            loop {
                let msg = tokio::select! {
                    _ = c_ctrl.cancelled() => break,
                    res = t_ctrl.recv_control() => match res {
                        Ok(Some(msg)) => msg,
                        Ok(None) => {
                            remote_disconnect_reason = Some("远端主机已关闭控制通道".to_owned());
                            break;
                        }
                        Err(err) => {
                            remote_disconnect_reason = Some(format!("远端控制通道连接中断：{err}"));
                            break;
                        }
                    }
                };
                match msg {
                    ControlMessage::ClipboardUpdate(payload) => {
                        if let Some(clip) = &clip_ctrl {
                            let _ = clip.write(&payload).await;
                        }
                    }
                    ControlMessage::Pong { client_ts_us, .. } => {
                        let rtt_us = now_unix_us().saturating_sub(client_ts_us);
                        rtt_ctrl.store((rtt_us / 1000) as u32, Ordering::Relaxed);
                    }
                    ControlMessage::SessionClosing { reason } => {
                        info!("收到远端会话关闭通知：{reason}");
                        remote_disconnect_reason = Some(reason);
                        break;
                    }
                    _ => {}
                }
            }

            if let Some(reason) = remote_disconnect_reason
                && !c_ctrl.is_cancelled()
            {
                c_ctrl.cancel();
                let cleanup_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let runner = r_ctrl.lock().unwrap_or_else(|p| p.into_inner()).take();
                if let Some(mut runner) = runner {
                    let remaining = cleanup_deadline.remaining();
                    let stop_task = tokio::task::spawn_blocking(move || {
                        let _ = runner.shutdown(cleanup_deadline);
                    });
                    if !remaining.is_zero() {
                        let _ = tokio::time::timeout(remaining, stop_task).await;
                    }
                }
                if session_ctrl.orchestrator.snapshot().generation == generation
                    && let Ok(closed_snap) = session_ctrl
                        .orchestrator
                        .disconnect(&reason, cleanup_deadline)
                        .await
                {
                    let is_uac = is_access_denied_or_uac_reason(&reason);
                    session_ctrl.uac_warning.store(is_uac, Ordering::Relaxed);
                    *session_ctrl
                        .remote_failure
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) =
                        Some((closed_snap.generation, reason));
                }
            }
        }));

        // 3. Plane 1 Datagram 接收循环（音频播放 + RTT Pong）。
        let t_dgram = Arc::clone(&transport);
        let rtt_dgram = Arc::clone(&last_rtt_ms);
        let c_dgram = cancel.clone();
        let audio_enabled = self.enable_audio_playback && negotiated.audio_enabled;
        let session_ref = Arc::clone(self);
        tasks.push(tokio::spawn(async move {
            let mut player = if audio_enabled {
                CpalAudioPlayer::new().ok()
            } else {
                None
            };
            loop {
                let pkt = tokio::select! {
                    _ = c_dgram.cancelled() => break,
                    res = t_dgram.recv_datagram() => match res {
                        Ok(Some(pkt)) => pkt,
                        Ok(None) | Err(_) => break,
                    }
                };
                match pkt {
                    DatagramPacket::OpusAudio {
                        seq,
                        timestamp_us,
                        channels,
                        frame_ms,
                        payload,
                    } => {
                        if let Some(player) = player.as_mut() {
                            player.set_muted(session_ref.host_muted.load(Ordering::Relaxed));
                            let _ = player.play(&AudioFrame {
                                seq,
                                timestamp_us,
                                sample_rate: nndesk_media::STREAM_AUDIO_SAMPLE_RATE,
                                channels,
                                frame_ms,
                                payload,
                            });
                        }
                    }
                    DatagramPacket::TelemetryPong { client_ts_us, .. } => {
                        let rtt_us = now_unix_us().saturating_sub(client_ts_us);
                        rtt_dgram.store((rtt_us / 1000) as u32, Ordering::Relaxed);
                    }
                    _ => {}
                }
            }
        }));

        // 4. 每 500ms 采样真实链路 RTT/码率/FPS/解码耗时并写入代次受保护的 TelemetrySnapshot。
        let t_tel = Arc::clone(&transport);
        let r_tel = Arc::clone(&runner_arc);
        let orch_tel = Arc::clone(&self.orchestrator);
        let bytes_tel = Arc::clone(&rx_bytes_counter);
        let rtt_tel = Arc::clone(&last_rtt_ms);
        let c_tel = cancel.clone();
        let neg_tel = negotiated.clone();
        tasks.push(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(500));
            let mut last_tick = Instant::now();
            let mut last_decoded_frames = 0u64;
            let mut ping_seq = 1u64;
            loop {
                tokio::select! {
                    _ = c_tel.cancelled() => break,
                    _ = interval.tick() => {
                        let _ = t_tel
                            .send_datagram(&DatagramPacket::TelemetryPing {
                                seq: ping_seq,
                                client_ts_us: now_unix_us(),
                            })
                            .await;
                        ping_seq = ping_seq.saturating_add(1);

                        let dt = last_tick.elapsed().as_secs_f32().max(0.05);
                        last_tick = Instant::now();
                        let rx_bytes = bytes_tel.swap(0, Ordering::Relaxed);
                        let bitrate_kbps = ((rx_bytes as f64 * 8.0) / (f64::from(dt) * 1000.0)) as u32;
                        let peer_stats = t_tel.stats();
                        let (decoded_total, decode_ms) = r_tel
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_ref()
                            .map_or((last_decoded_frames, 0.0), |runner| {
                                let st = runner.stats();
                                (st.decoded_frames, st.last_decode_time_us as f32 / 1000.0)
                            });
                        let delta_frames = decoded_total.saturating_sub(last_decoded_frames);
                        last_decoded_frames = decoded_total;
                        let fps = delta_frames as f32 / dt;
                        let measured_rtt = peer_stats.rtt_ms.max(rtt_tel.load(Ordering::Relaxed));
                        let e2e_est_ms = measured_rtt.saturating_add(decode_ms.ceil() as u32);
                        let snapshot = TelemetrySnapshot {
                            path_kind: peer_stats.path_kind,
                            rtt_ms: measured_rtt,
                            encode_ms: 0.0,
                            decode_ms,
                            e2e_est_ms,
                            fps,
                            bitrate_kbps: bitrate_kbps.max(peer_stats.rx_bitrate_kbps),
                            packet_loss_pct: peer_stats.packet_loss_pct,
                            width: neg_tel.width,
                            height: neg_tel.height,
                            codec: Some(neg_tel.selected_codec),
                            hw_accelerated: hw_decoder,
                            chroma: Some(neg_tel.chroma),
                        };
                        if let Err(err) = orch_tel.record_telemetry(generation, snapshot) {
                            debug!("遥测写入因会话代次变化终止：{err}");
                            break;
                        }
                    }
                }
            }
        }));

        let mut guard = self.active_pipelines.lock().await;
        *guard = Some(ActiveViewerPipelines {
            cancel,
            decoder_runner: runner_arc,
            hw_decoder,
            tasks,
        });
        Ok(())
    }

    /// 停止并回收当前活跃解码线程与异步接收泵。
    async fn stop_active_pipelines(&self, deadline: ShutdownDeadline) {
        let active = self.active_pipelines.lock().await.take();
        if let Some(pipelines) = active {
            let _ = pipelines.hw_decoder;
            pipelines.shutdown(deadline).await;
        }
    }

    /// 更新缓存的 `StreamProfile`（供后续重连沿用当前画质档位）。
    pub fn remember_profile(&self, profile: StreamProfile) {
        let mut guard = self.request.lock().unwrap_or_else(|p| p.into_inner());
        guard.profile = profile;
    }

    /// 读取当前活跃传输连接，供命令桥接执行扩展控制或 Plane 3 批量上传。
    pub fn active_transport(&self) -> Option<Arc<dyn PeerTransport>> {
        self.orchestrator.active_transport()
    }
}
