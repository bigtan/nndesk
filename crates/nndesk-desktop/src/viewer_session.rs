//! 主控端实时会话运行时（`LiveViewerSession`）：驱动 `ViewerSessionOrchestrator` 建链与重连、
//! 托管 `viewer_pumps` 解码与四平面任务、维护光标/末帧/实际分辨率状态并支持有界关闭回收。
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, CursorShapeUpdate, FileTransferService, ShutdownDeadline, ViewerConnectRequest,
    ViewerSessionOrchestrator, ViewerSessionSnapshot,
    ports::{
        media::DecodedFrame,
        system::ClipboardPort,
        transport::{PeerTransport, TransportEndpoint},
    },
};
use nndesk_domain::{DeviceId, SessionGeneration, SessionId, SessionPhase, StreamProfile};
use nndesk_media::{AtomicLatestFrameSlot, ViewerMediaRunner};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::viewer_pumps::start_viewer_pipelines;

/// 主控端活跃会话内部运行任务与解码线程集合。
pub(crate) struct ActiveViewerPipelines {
    pub(crate) cancel: CancellationToken,
    pub(crate) decoder_runner: Arc<Mutex<Option<ViewerMediaRunner>>>,
    pub(crate) tasks: Vec<JoinHandle<()>>,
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

/// 单个主控端远程桌面窗口绑定的实时会话运行时。
pub struct LiveViewerSession {
    pub(crate) device_name: String,
    pub(crate) device_id: Option<DeviceId>,
    pub(crate) runtime: tokio::runtime::Handle,
    pub(crate) orchestrator: Arc<ViewerSessionOrchestrator>,
    pub(crate) request: Mutex<ViewerConnectRequest>,
    pub(crate) file_transfer: Arc<FileTransferService>,
    pub(crate) clipboard: Option<Arc<dyn ClipboardPort>>,
    pub(crate) diagnostics_dir: PathBuf,
    pub(crate) prefer_hardware_decoder: bool,
    pub(crate) enable_audio_playback: bool,
    pub(crate) audio_enabled: AtomicBool,
    pub(crate) clipboard_sync: AtomicBool,
    pub(crate) host_muted: AtomicBool,
    pub(crate) mic_passthrough: AtomicBool,
    pub(crate) uac_warning: AtomicBool,
    pub(crate) actual_width: AtomicU32,
    pub(crate) actual_height: AtomicU32,
    pub(crate) remote_failure: Mutex<Option<(SessionGeneration, String)>>,
    pub(crate) latest_cursor_shape: Mutex<Option<CursorShapeUpdate>>,
    pub(crate) latest_slot: Mutex<Arc<AtomicLatestFrameSlot<DecodedFrame>>>,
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
        let device_id = init.request.device_id;
        let audio_enabled = init.request.profile.audio_enabled && init.enable_audio_playback;
        let clipboard_sync = init.request.profile.clipboard_sync;
        let orchestrator = Arc::new(ViewerSessionOrchestrator::new(
            init.endpoint,
            init.request.target.endpoint_id.clone(),
            init.request.device_id,
            init.request.access_mode,
            init.request.profile.clone(),
        )?);
        Ok(Arc::new(Self {
            device_name: init.device_name,
            device_id,
            runtime: init.runtime,
            orchestrator,
            request: Mutex::new(init.request),
            file_transfer: init.file_transfer,
            clipboard: init.clipboard,
            diagnostics_dir: init.diagnostics_dir,
            prefer_hardware_decoder: init.prefer_hardware_decoder,
            enable_audio_playback: init.enable_audio_playback,
            audio_enabled: AtomicBool::new(audio_enabled),
            clipboard_sync: AtomicBool::new(clipboard_sync),
            host_muted: AtomicBool::new(false),
            mic_passthrough: AtomicBool::new(false),
            uac_warning: AtomicBool::new(false),
            actual_width: AtomicU32::new(0),
            actual_height: AtomicU32::new(0),
            remote_failure: Mutex::new(None),
            latest_cursor_shape: Mutex::new(None),
            latest_slot: Mutex::new(Arc::new(AtomicLatestFrameSlot::new())),
            last_rendered_frame: Mutex::new(None),
            active_pipelines: AsyncMutex::new(None),
        }))
    }

    /// 返回当前会话稳定领域主键，供组合根注册表精确索引与摘除。
    pub fn session_id(&self) -> SessionId {
        self.orchestrator.snapshot().session_id
    }

    /// 返回关联的设备簿主键（若通过设备簿发起）。
    pub fn device_id(&self) -> Option<DeviceId> {
        self.device_id
    }

    /// 返回当前是否已由主控端本地静音远端音频播放。
    pub fn is_host_muted(&self) -> bool {
        self.host_muted.load(Ordering::Relaxed)
    }

    /// 返回被控端是否触发 UAC / 安全桌面访问拒绝提示（供会话窗顶部告警条消费）。
    pub fn uac_warning(&self) -> bool {
        self.uac_warning.load(Ordering::Relaxed)
    }

    /// 读取远端最近下发的光标形状增量快照（供画布或诊断查询）。
    pub fn latest_cursor_shape(&self) -> Option<CursorShapeUpdate> {
        self.latest_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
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

    /// 非阻塞拉取最新一帧已解码 BGRA 画面，并同步刷新真实解码分辨率用于 HUD 显示。
    pub fn take_latest_decoded_frame(&self) -> Option<DecodedFrame> {
        let slot = self
            .latest_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let frame = slot.take_latest()?;
        if frame.width > 0 && frame.height > 0 {
            self.actual_width.store(frame.width, Ordering::Relaxed);
            self.actual_height.store(frame.height, Ordering::Relaxed);
        }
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

    /// 启动并注册当前活跃解码线程与异步接收泵。
    async fn start_media_and_rx_loops(
        self: &Arc<Self>,
        snapshot: &ViewerSessionSnapshot,
    ) -> Result<(), AppError> {
        self.stop_active_pipelines(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
            .await;
        let pipelines = start_viewer_pipelines(self, snapshot).await?;
        let mut guard = self.active_pipelines.lock().await;
        *guard = Some(pipelines);
        Ok(())
    }

    /// 停止并回收当前活跃解码线程与异步接收泵。
    async fn stop_active_pipelines(&self, deadline: ShutdownDeadline) {
        let active = self.active_pipelines.lock().await.take();
        if let Some(pipelines) = active {
            pipelines.shutdown(deadline).await;
        }
    }

    /// 更新缓存的 `StreamProfile`、音频热开关与剪贴板同步开关（供后续重连与实时泵沿用）。
    pub fn remember_profile(&self, profile: StreamProfile) {
        self.audio_enabled.store(
            profile.audio_enabled && self.enable_audio_playback,
            Ordering::Relaxed,
        );
        self.clipboard_sync
            .store(profile.clipboard_sync, Ordering::Relaxed);
        let mut guard = self.request.lock().unwrap_or_else(|p| p.into_inner());
        guard.profile = profile;
    }

    /// 读取当前活跃传输连接，供命令桥接执行扩展控制或 Plane 3 批量上传。
    pub fn active_transport(&self) -> Option<Arc<dyn PeerTransport>> {
        self.orchestrator.active_transport()
    }
}
