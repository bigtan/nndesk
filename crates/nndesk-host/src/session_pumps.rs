//! 无头被控端单会话四平面任务泵总装入口。
//!
//! @author kongweiguang

#[path = "session_pumps_media.rs"]
mod media;
#[path = "session_pumps_subordinate.rs"]
pub(crate) mod subordinate;

pub use media::{build_negotiated_abr_controller, build_negotiated_stream_profile};
use media::{spawn_abr_task, spawn_audio_tx_task, spawn_cursor_shape_tx_task};
pub(crate) use media::{
    spawn_runner_bridges, start_host_media_runner, start_host_media_runner_with_meta,
};
pub(crate) use subordinate::{SubscribeDisplayRequest, SyncSubordinatesRequest};

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, AudioEndpointPort, ControlMessage, FileTransferService, HostSessionOrchestrator,
    HostSessionRecord, ShutdownDeadline,
    ports::{
        media::{AudioPlayer, DisplayInfo, EncoderConfig, InputInjector, ScreenCapturer},
        system::HostPowerControlPort,
        transport::PeerTransport,
    },
};
use nndesk_domain::{AccessMode, SessionId, StreamProfile};
use nndesk_infrastructure::SystemClipboardPort;
use nndesk_media::{FrameBufferPool, HostMediaConfig, HostMediaRunner};
use nndesk_transport::{AbrConfig, AbrController, IrohPeerTransport, initial_bitrate_for_path};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use subordinate::{
    DatagramRxArgs, NoopInputInjector, SubordinateDisplayMap, spawn_datagram_rx_task,
};

use crate::{
    bulk_handler::{BulkRxDeps, spawn_bulk_rx_task},
    host_ext_handlers::WebRtcSessionSlot,
    host_net_diag::{
        build_host_peer_capabilities_ext, default_platform_capture_backend_label,
        warm_local_net_env_async,
    },
    session_control::{
        ClipboardTxArgs, ControlRxArgs, SessionControlState, enforce_software_codec_clamp,
        restore_system_control_bounded, spawn_clipboard_tx_task, spawn_control_rx_task,
    },
    terminal_ipc::RemoteTerminalBackend,
};

/// 允许测试注入观测型屏幕采集器工厂。
pub type CapturerFactoryFn =
    Arc<dyn Fn(u16, FrameBufferPool) -> Result<Box<dyn ScreenCapturer>, AppError> + Send + Sync>;

/// 允许测试注入观测型输入注入器工厂。
pub type InjectorFactoryFn =
    Arc<dyn Fn(Vec<DisplayInfo>) -> Result<Box<dyn InputInjector>, AppError> + Send + Sync>;

/// 单会话四平面媒体与控制泵共享依赖上下文。
#[derive(Clone)]
pub struct SessionPumpDeps {
    pub config_root: Option<PathBuf>,
    pub is_system_service: bool,
    pub viewport_fit: Option<Arc<nndesk_infrastructure::HostViewportFitController>>,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub file_transfer: Arc<FileTransferService>,
    pub clipboard: Option<Arc<SystemClipboardPort>>,
    pub system_control: Arc<dyn HostPowerControlPort>,
    pub audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
    pub preferred_virtual_mic: Arc<std::sync::RwLock<Option<String>>>,
    pub terminal_backend: RemoteTerminalBackend,
    pub default_profile: StreamProfile,
    pub displays: Vec<DisplayInfo>,
    pub displays_override: Option<Vec<DisplayInfo>>,
    pub download_dir: PathBuf,
    pub allow_file_transfer: bool,
    pub prefer_hardware_encoder: bool,
    pub prefer_vram_zero_copy: bool,
    pub enable_audio_capture: bool,
    pub capturer_factory: CapturerFactoryFn,
    pub injector_factory: InjectorFactoryFn,
}

/// 单个入站会话运行句柄。
pub struct RunningHostSession {
    session_id: SessionId,
    peer: Arc<IrohPeerTransport>,
    webrtc_slot: WebRtcSessionSlot,
    granted_mode: AccessMode,
    cancel: CancellationToken,
    reclaim_notify: CancellationToken,
    media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    subordinate_runners: SubordinateDisplayMap,
    injector: Arc<Mutex<Box<dyn InputInjector>>>,
    system_control: Arc<dyn HostPowerControlPort>,
    audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
    control_state: Arc<SessionControlState>,
    mic_passthrough_enabled: Arc<AtomicBool>,
    voice_intercom_enabled: Arc<AtomicBool>,
    mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    voice_op_lock: Arc<AsyncMutex<()>>,
    tasks: Vec<JoinHandle<()>>,
}

impl RunningHostSession {
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }
    pub fn peer(&self) -> &Arc<IrohPeerTransport> {
        &self.peer
    }
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }
    /// 返回控制泵完成有序清理（释放超级屏并按 `handled_closing` 恢复账本/显示）后才触发的回收通知令牌。
    pub fn reclaim_token(&self) -> CancellationToken {
        self.reclaim_notify.clone()
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub async fn shutdown(self, deadline: ShutdownDeadline) {
        self.shutdown_inner(deadline, true).await;
    }

    /// 同对端重连顶替旧会话时回收旧管线：保留视口账本交由新会话继承，避免闪退还原窗口。
    pub async fn shutdown_for_reconnect(self, deadline: ShutdownDeadline) {
        self.control_state
            .viewport_fit_touched
            .store(false, Ordering::SeqCst);
        self.shutdown_inner(deadline, false).await;
    }

    async fn shutdown_inner(self, deadline: ShutdownDeadline, active_client_exit: bool) {
        self.cancel.cancel();
        self.reclaim_notify.cancel();
        self.webrtc_slot.shutdown();
        let voice_wait = deadline.remaining().min(Duration::from_secs(2));
        let _voice_guard = if voice_wait.is_zero() {
            None
        } else {
            tokio::time::timeout(voice_wait, self.voice_op_lock.lock())
                .await
                .ok()
        };
        self.mic_passthrough_enabled.store(false, Ordering::SeqCst);
        self.voice_intercom_enabled.store(false, Ordering::SeqCst);
        *self.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;
        if let Some(ref ep) = self.audio_endpoint {
            let _ = ep.restore_original_default_mic();
        }
        drop(_voice_guard);
        if self.granted_mode == AccessMode::FullControl {
            let _ = self
                .injector
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .release_all_modifiers();
            restore_system_control_bounded(
                self.system_control.clone(),
                Arc::clone(&self.control_state),
                active_client_exit,
            )
            .await;
        }
        self.subordinate_runners.shutdown_all(deadline).await;
        let runner = self
            .media_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(mut runner) = runner {
            let remaining = deadline.remaining();
            let stop_task = tokio::task::spawn_blocking(move || {
                let _ = runner.shutdown(deadline);
            });
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, stop_task).await;
            }
        }
        for mut handle in self.tasks {
            let grace = deadline.remaining().min(Duration::from_millis(250));
            if !grace.is_zero() && tokio::time::timeout(grace, &mut handle).await.is_ok() {
                continue;
            }
            handle.abort();
            let remaining = deadline.remaining();
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, handle).await;
            }
        }
    }
}

/// 为通过鉴权的单条入站连接拉起受管任务（自动识别 `supported_codecs.is_empty()` 免视频轻量会话）。
pub async fn spawn_session_pumps(
    deps: &SessionPumpDeps,
    parent_cancel: &CancellationToken,
    mut record: HostSessionRecord,
    peer: Arc<IrohPeerTransport>,
) -> Result<RunningHostSession, AppError> {
    let session_cancel = parent_cancel.child_token();
    warm_local_net_env_async(&tokio::runtime::Handle::current());
    let video_free = record.peer_capabilities.supported_codecs.is_empty();
    if !video_free && !deps.prefer_hardware_encoder {
        let _ = deps
            .orchestrator
            .set_session_hardware_codec(record.session_id, false);
        let n = &mut record.negotiated;
        let before = (n.selected_codec, n.chroma, n.color_depth);
        enforce_software_codec_clamp(n, false);
        if (n.selected_codec, n.chroma, n.color_depth) != before {
            let _ = peer
                .send_control(&ControlMessage::NegotiateStream(record.negotiated.clone()))
                .await;
        }
    }
    let negotiated_profile =
        build_negotiated_stream_profile(&deps.default_profile, &record.negotiated);
    let st = peer.stats();
    let path_kbps = initial_bitrate_for_path(&negotiated_profile, st.path_kind, st.rtt_ms);
    let mut abr_cfg = AbrConfig::from_profile(&negotiated_profile);
    let initial_bitrate_kbps = path_kbps
        .min(record.negotiated.initial_bitrate_kbps)
        .clamp(abr_cfg.min_bitrate_kbps, abr_cfg.max_bitrate_kbps);
    abr_cfg.initial_bitrate_kbps = initial_bitrate_kbps;

    let enc_cfg = EncoderConfig {
        width: record.negotiated.width,
        height: record.negotiated.height,
        target_fps: record.negotiated.target_fps,
        bitrate_kbps: initial_bitrate_kbps,
        chroma: record.negotiated.chroma,
        color_depth: record.negotiated.color_depth,
        intra_refresh: true,
    };

    let (cursor_tx, cursor_rx) = mpsc::channel(16);
    let initial_bridge_cancel = session_cancel.child_token();
    let (webrtc_slot, webrtc_ctrl_rx, webrtc_dgram_rx) = WebRtcSessionSlot::new();
    let mut subordinate_runners = SubordinateDisplayMap::new();
    subordinate_runners.attach_webrtc_bridge_slot(webrtc_slot.bridge_arc());
    let mut tasks = Vec::new();

    let (media_runner, injector, initial_hw_encode, capture_backend) = if video_free {
        (
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(
                Box::new(NoopInputInjector) as Box<dyn InputInjector>
            )),
            deps.prefer_hardware_encoder,
            default_platform_capture_backend_label(),
        )
    } else {
        let pool = FrameBufferPool::new(4, nndesk_media::DEFAULT_FRAME_POOL_MAX_BYTES);
        let media_config = HostMediaConfig {
            initial_display_id: record.negotiated.display_id,
            target_fps: record.negotiated.target_fps,
            capture_timeout_ms: 16,
            encoded_queue_depth: 4,
            cursor_queue_depth: 16,
            ..HostMediaConfig::default()
        };
        let started = start_host_media_runner_with_meta(
            deps,
            record.negotiated.selected_codec,
            enc_cfg.clone(),
            media_config,
            pool,
            &record.peer_capabilities,
        )
        .await?;
        started.runner.request_idr();
        let (video_bridge, cursor_bridge) = spawn_runner_bridges(
            &started.runner,
            Arc::clone(&peer),
            subordinate_runners.clone(),
            cursor_tx.clone(),
            initial_bridge_cancel.clone(),
        );
        tasks.push(video_bridge);
        tasks.push(cursor_bridge);
        let inj = Arc::new(Mutex::new((deps.injector_factory)(deps.displays.clone())?));
        (
            Arc::new(Mutex::new(Some(started.runner))),
            inj,
            started.hw_encode,
            started.capture_backend,
        )
    };

    let active_hw_encode = Arc::new(AtomicBool::new(initial_hw_encode));
    let push_initial_ext = !video_free
        || deps
            .orchestrator
            .peer_capabilities_ext(record.session_id)
            .is_some();
    if push_initial_ext {
        let _ = peer
            .send_control(&build_host_peer_capabilities_ext(
                initial_hw_encode,
                capture_backend,
            ))
            .await;
    }

    if !video_free {
        let primary_idr = Arc::clone(&media_runner);
        let sub_idr = subordinate_runners.clone();
        peer.set_on_display_idr_needed(Arc::new(move |display_id| {
            if !sub_idr.request_idr_for(display_id)
                && let Some(r) = primary_idr
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
            {
                r.request_idr();
            }
        }));
    }

    let runner_bridge_cancel = Arc::new(Mutex::new(initial_bridge_cancel));
    let abr = Arc::new(Mutex::new(AbrController::new(abr_cfg)));
    let clipboard_sync_enabled = Arc::new(AtomicBool::new(
        !video_free && negotiated_profile.clipboard_sync,
    ));
    let audio_enabled = Arc::new(AtomicBool::new(
        !video_free && record.negotiated.audio_enabled && deps.enable_audio_capture,
    ));
    let selected_output_device = Arc::new(Mutex::new(None::<String>));
    let selected_input_device = Arc::new(Mutex::new(None::<String>));
    let audio_notify = Arc::new(Notify::new());
    let mut inherit_viewport_fit = false;
    if !video_free
        && record.granted_mode == AccessMode::FullControl
        && let Some(ref vf) = deps.viewport_fit
    {
        let _ = vf.on_session_reconnected();
        inherit_viewport_fit = vf.active_record_count() > 0;
    }
    let control_state = Arc::new(
        SessionControlState::new(deps.prefer_hardware_encoder)
            .with_viewport_fit(deps.viewport_fit.clone()),
    );
    if inherit_viewport_fit {
        control_state
            .viewport_fit_touched
            .store(true, Ordering::SeqCst);
    }
    let file_guard = crate::host_file_security::build_headless_file_access_guard(
        deps.config_root.as_deref(),
        &deps.download_dir,
        deps.is_system_service,
        record.auth_method,
        deps.allow_file_transfer,
    );
    let mic_passthrough_enabled = Arc::new(AtomicBool::new(false));
    let voice_intercom_enabled = Arc::new(AtomicBool::new(false));
    let mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>> = Arc::new(Mutex::new(None));
    let active_enc_cfg = Arc::new(Mutex::new(enc_cfg));
    let active_codec = Arc::new(Mutex::new(record.negotiated.selected_codec));

    if !video_free {
        tasks.push(spawn_cursor_shape_tx_task(
            Arc::clone(&peer),
            webrtc_slot.clone(),
            cursor_rx,
            session_cancel.clone(),
        ));
    }

    let voice_op_lock = Arc::new(AsyncMutex::new(()));
    let input_uipi_blocked = Arc::new(AtomicBool::new(false));
    let reclaim_notify = CancellationToken::new();
    tasks.push(spawn_control_rx_task(ControlRxArgs {
        deps: deps.clone(),
        peer: Arc::clone(&peer),
        webrtc_slot: webrtc_slot.clone(),
        webrtc_ctrl_rx,
        file_guard: Arc::clone(&file_guard),
        ext_replied: AtomicBool::new(push_initial_ext),
        orchestrator: Arc::clone(&deps.orchestrator),
        clipboard: deps.clipboard.clone(),
        clipboard_sync_enabled: Arc::clone(&clipboard_sync_enabled),
        audio_enabled: Arc::clone(&audio_enabled),
        selected_output_device: Arc::clone(&selected_output_device),
        selected_input_device,
        audio_notify: Arc::clone(&audio_notify),
        mic_passthrough_enabled: Arc::clone(&mic_passthrough_enabled),
        voice_intercom_enabled: Arc::clone(&voice_intercom_enabled),
        mic_player: Arc::clone(&mic_player),
        voice_op_lock: Arc::clone(&voice_op_lock),
        input_uipi_blocked: Arc::clone(&input_uipi_blocked),
        control_state: Arc::clone(&control_state),
        system_control: deps.system_control.clone(),
        media_runner: Arc::clone(&media_runner),
        subordinate_runners: subordinate_runners.clone(),
        runner_bridge_cancel,
        cursor_tx,
        injector: Arc::clone(&injector),
        abr: Arc::clone(&abr),
        active_enc_cfg: Arc::clone(&active_enc_cfg),
        active_codec,
        active_hw_encode: Arc::clone(&active_hw_encode),
        capture_backend,
        peer_capabilities: record.peer_capabilities,
        session_id: record.session_id,
        granted_mode: record.granted_mode,
        video_free,
        cancel: session_cancel.clone(),
        reclaim_notify: reclaim_notify.clone(),
    }));

    if !video_free
        && record.granted_mode == AccessMode::FullControl
        && let Some(clip) = &deps.clipboard
    {
        tasks.push(spawn_clipboard_tx_task(ClipboardTxArgs {
            peer: Arc::clone(&peer),
            webrtc_slot: webrtc_slot.clone(),
            file_guard: Arc::clone(&file_guard),
            orchestrator: Arc::clone(&deps.orchestrator),
            session_id: record.session_id,
            allow_file_transfer: deps.allow_file_transfer,
            clipboard: Arc::clone(clip),
            clipboard_sync_enabled: Arc::clone(&clipboard_sync_enabled),
            cancel: session_cancel.clone(),
        }));
    }

    tasks.push(spawn_datagram_rx_task(DatagramRxArgs {
        peer: Arc::clone(&peer),
        webrtc_slot: webrtc_slot.clone(),
        webrtc_dgram_rx,
        injector: Arc::clone(&injector),
        media_runner: Arc::clone(&media_runner),
        mic_passthrough_enabled: Arc::clone(&mic_passthrough_enabled),
        voice_intercom_enabled: Arc::clone(&voice_intercom_enabled),
        mic_player: Arc::clone(&mic_player),
        input_uipi_blocked: Arc::clone(&input_uipi_blocked),
        granted_mode: record.granted_mode,
        cancel: session_cancel.clone(),
    }));

    tasks.push(spawn_bulk_rx_task(BulkRxDeps {
        peer: Arc::clone(&peer),
        file_transfer: Arc::clone(&deps.file_transfer),
        download_dir: deps.download_dir.clone(),
        file_guard: Some(file_guard),
        terminal_backend: deps.terminal_backend.clone(),
        granted_mode: record.granted_mode,
        allow_file_transfer: deps.allow_file_transfer,
        cancel: session_cancel.clone(),
    }));

    if !video_free {
        tasks.push(spawn_abr_task(
            Arc::clone(&peer),
            webrtc_slot.clone(),
            Arc::clone(&media_runner),
            Arc::clone(&abr),
            Arc::clone(&active_enc_cfg),
            session_cancel.clone(),
        ));

        if deps.enable_audio_capture {
            tasks.push(spawn_audio_tx_task(
                Arc::clone(&peer),
                webrtc_slot.clone(),
                audio_enabled,
                selected_output_device,
                audio_notify,
                session_cancel.clone(),
            ));
        }
    }

    Ok(RunningHostSession {
        session_id: record.session_id,
        peer,
        webrtc_slot,
        granted_mode: record.granted_mode,
        cancel: session_cancel,
        reclaim_notify,
        media_runner,
        subordinate_runners,
        injector,
        system_control: Arc::clone(&deps.system_control),
        audio_endpoint: deps.audio_endpoint.clone(),
        control_state,
        mic_passthrough_enabled,
        voice_intercom_enabled,
        mic_player,
        voice_op_lock,
        tasks,
    })
}
