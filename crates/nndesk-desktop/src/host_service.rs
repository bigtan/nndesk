//! 被控端实时宿主运行服务（`HostRuntimeService`）：接受入站 Iroh 连接、驱动 `HostSessionOrchestrator`
//! 握手鉴权、委派单会话媒体与四平面任务泵、在存在活跃远控连接期间自动开启 `SleepInhibitPort` 防休眠，
//! 并在单会话断开/顶替或整机退出时按统一 `ShutdownDeadline` 自动回收。
//!
//! @author kongweiguang

#[path = "host_service_controllers.rs"]
mod controllers;
#[path = "host_service_media.rs"]
mod media_bootstrap;

pub(crate) use media_bootstrap::{
    start_host_media_runner, start_host_media_runner_with_optional_injector,
};

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock, atomic::AtomicBool},
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, AudioEndpointPort, ControlMessage, FileTransferService, HostSessionOrchestrator,
    PersistentTerminalPort, ShutdownDeadline,
    ports::{
        media::{DisplayInfo, InputInjector, ScreenCapturer},
        system::{ClipboardPort, HostPowerControlPort, SleepInhibitPort},
        transport::PeerTransport,
    },
};
use nndesk_domain::{EndpointIdentity, SessionId};
use nndesk_infrastructure::{HostServiceConfigPatch, create_host_power_control};
use nndesk_media::{
    CaptureFactory, FrameBufferPool, InputInjectorFactory, has_audio_playback_endpoint,
    has_paired_virtual_mic_endpoint,
};
use nndesk_transport::{IrohPeerTransport, IrohTransportEndpoint};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    host_bulk::{DownloadDirResolver, DropTargetDirResolver},
    host_pumps::{RunningHostSession, spawn_session_pumps},
    shared_peer::{SharedPeerTransport, format_media_start_failure},
};

const SESSION_RECLAIM_TIMEOUT: Duration = Duration::from_secs(3);

/// 允许测试注入自定义屏幕采集器工厂，生产环境默认使用真实 DXGI 屏幕采集。
pub type CapturerBuilder =
    Arc<dyn Fn(u16, FrameBufferPool) -> Result<Box<dyn ScreenCapturer>, AppError> + Send + Sync>;
/// 允许测试注入观测型输入注入器以避免污染开发者桌面真实键鼠，生产默认使用 `InputInjectorFactory`。
pub type InjectorBuilder =
    Arc<dyn Fn(Vec<DisplayInfo>) -> Result<Box<dyn InputInjector>, AppError> + Send + Sync>;
/// 入站连接进入 `HostSessionOrchestrator` 鉴权握手前的可选异步预检钩子（如按需刷新同账号免密白名单）。
pub type PreHandshakeHook =
    Arc<dyn Fn(EndpointIdentity) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;
/// 远程一键提权移交 `NNDeskHostService` 前采集最新全量宿主配置（含无人值守密钥、账号会话、同账号控制与局域网发现）的异步构造器。
pub type ServiceAdoptPatchBuilder =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = HostServiceConfigPatch> + Send>> + Send + Sync>;

/// 被控端宿主运行服务依赖装配参数。
#[derive(Clone)]
pub struct HostRuntimeDeps {
    pub endpoint: Arc<IrohTransportEndpoint>,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub file_transfer: Arc<FileTransferService>,
    pub clipboard: Option<Arc<dyn ClipboardPort>>,
    pub system_control: Arc<dyn HostPowerControlPort>,
    pub audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
    pub terminal_port: Option<Arc<dyn PersistentTerminalPort>>,
    pub sleep_inhibitor: Option<Arc<dyn SleepInhibitPort>>,
    pub displays: Vec<DisplayInfo>,
    pub download_dir: PathBuf,
    pub download_dir_resolver: DownloadDirResolver,
    pub allow_file_transfer: Arc<AtomicBool>,
    pub prefer_hardware_encoder: bool,
    pub prefer_vram_zero_copy: bool,
    pub enable_audio_capture: bool,
    pub use_paired_capture_and_input: bool,
    pub capturer_builder: CapturerBuilder,
    pub injector_builder: InjectorBuilder,
    pub on_sessions_changed: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl HostRuntimeDeps {
    /// 构造默认生产环境被控端依赖（全平台统一工厂：Windows VRAM 零拷贝 / macOS SCK+VT / Linux Wayland Portal 联合会话与 X11）。
    pub fn production(
        endpoint: Arc<IrohTransportEndpoint>,
        orchestrator: Arc<HostSessionOrchestrator>,
        file_transfer: Arc<FileTransferService>,
        clipboard: Option<Arc<dyn ClipboardPort>>,
        displays: Vec<DisplayInfo>,
        download_dir: PathBuf,
    ) -> Self {
        let dir_for_resolver = download_dir.clone();
        Self {
            endpoint,
            orchestrator,
            file_transfer,
            clipboard,
            system_control: create_host_power_control(),
            audio_endpoint: None,
            terminal_port: None,
            sleep_inhibitor: None,
            displays,
            download_dir,
            download_dir_resolver: Arc::new(move || dir_for_resolver.clone()),
            allow_file_transfer: Arc::new(AtomicBool::new(true)),
            prefer_hardware_encoder: true,
            prefer_vram_zero_copy: cfg!(windows),
            enable_audio_capture: true,
            use_paired_capture_and_input: true,
            capturer_builder: Arc::new(|display_id, pool| {
                CaptureFactory::create(Some(display_id), pool).map(|(_, cap)| cap)
            }),
            injector_builder: Arc::new(InputInjectorFactory::create),
            on_sessions_changed: None,
        }
    }
}

/// 后台运行中的被控端监听与多会话媒体服务。
pub struct HostRuntimeService {
    pub(super) deps: HostRuntimeDeps,
    cancel: CancellationToken,
    accept_task: AsyncMutex<Option<JoinHandle<()>>>,
    pub(super) active_sessions: Arc<AsyncMutex<HashMap<SessionId, RunningHostSession>>>,
    pub(super) disconnecting_ids: StdMutex<HashSet<SessionId>>,
    pub(super) pre_handshake_hook: StdMutex<Option<PreHandshakeHook>>,
    pub(super) drop_target_resolver: StdMutex<Option<DropTargetDirResolver>>,
    pub(super) preferred_virtual_mic: Arc<StdRwLock<Option<String>>>,
    pub(super) elevation_in_progress: Arc<AtomicBool>,
    pub(super) window_cmd_tx:
        StdMutex<Option<crossbeam_channel::Sender<crate::runtime::WindowCommand>>>,
    pub(super) service_adopt_patch_builder: StdMutex<Option<ServiceAdoptPatchBuilder>>,
}

impl HostRuntimeService {
    /// 在指定 Tokio 运行时上启动 Iroh 入站监听循环，探测真实音频/虚拟麦能力并自动接管与回收每个通过鉴权的远控会话。
    pub fn start(runtime: &tokio::runtime::Handle, deps: HostRuntimeDeps) -> Arc<Self> {
        if deps.enable_audio_capture || deps.audio_endpoint.is_some() {
            let mut caps = deps.orchestrator.platform_capabilities();
            caps.supports_mic_passthrough |= has_paired_virtual_mic_endpoint();
            caps.supports_voice_intercom |= has_audio_playback_endpoint();
            deps.orchestrator.set_platform_capabilities(caps);
        }

        let cancel = CancellationToken::new();
        let active_sessions = Arc::new(AsyncMutex::new(HashMap::new()));
        let service = Arc::new(Self {
            deps,
            cancel,
            accept_task: AsyncMutex::new(None),
            active_sessions,
            disconnecting_ids: StdMutex::new(HashSet::new()),
            pre_handshake_hook: StdMutex::new(None),
            drop_target_resolver: StdMutex::new(None),
            preferred_virtual_mic: Arc::new(StdRwLock::new(None)),
            elevation_in_progress: Arc::new(AtomicBool::new(false)),
            window_cmd_tx: StdMutex::new(None),
            service_adopt_patch_builder: StdMutex::new(None),
        });

        let svc_for_loop = Arc::clone(&service);
        let handle = runtime.spawn(async move {
            svc_for_loop.run_accept_loop().await;
        });
        if let Ok(mut guard) = service.accept_task.try_lock() {
            *guard = Some(handle);
        }
        service
    }

    /// 构造仅占位、不启动入站监听循环的静默 `HostRuntimeService`（当本机被控职责已委派给 Windows 系统服务时使用，杜绝双监听分裂）。
    pub fn start_inactive(deps: HostRuntimeDeps) -> Arc<Self> {
        Arc::new(Self {
            deps,
            cancel: CancellationToken::new(),
            accept_task: AsyncMutex::new(None),
            active_sessions: Arc::new(AsyncMutex::new(HashMap::new())),
            disconnecting_ids: StdMutex::new(HashSet::new()),
            pre_handshake_hook: StdMutex::new(None),
            drop_target_resolver: StdMutex::new(None),
            preferred_virtual_mic: Arc::new(StdRwLock::new(None)),
            elevation_in_progress: Arc::new(AtomicBool::new(false)),
            window_cmd_tx: StdMutex::new(None),
            service_adopt_patch_builder: StdMutex::new(None),
        })
    }

    /// 绑定主窗口控制指令发送端，供生产环境远程一键提权确认后自动调度延迟自重启并优雅退出切换至服务托管态。
    pub fn set_window_command_sender(
        &self,
        tx: crossbeam_channel::Sender<crate::runtime::WindowCommand>,
    ) {
        *self.window_cmd_tx.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx);
    }

    /// 绑定远程提权切换托管前的完整 `HostServiceConfigPatch` 异步采集器（同步无人值守密钥、账号会话、同账号控制与局域网发现）。
    pub fn set_service_adopt_patch_builder(&self, builder: ServiceAdoptPatchBuilder) {
        *self
            .service_adopt_patch_builder
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(builder);
    }

    /// 设置本机用户在「设置 → 驱动」选定的默认首选虚拟麦克风标识（热更新免重启，全部在途与新会话即时可见）。
    pub fn set_preferred_virtual_mic(&self, preferred: Option<String>) {
        let normalized = preferred
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
        *self
            .preferred_virtual_mic
            .write()
            .unwrap_or_else(|p| p.into_inner()) = normalized;
    }

    /// 持续接受 Iroh 入站 `nndesk/1` 连接，并在独立任务内执行鉴权与会话媒体泵。
    async fn run_accept_loop(self: Arc<Self>) {
        loop {
            let peer = tokio::select! {
                _ = self.cancel.cancelled() => break,
                accepted = self.deps.endpoint.accept_peer() => match accepted {
                    Ok(peer) => Arc::new(peer),
                    Err(err) => {
                        if self.cancel.is_cancelled() || self.deps.endpoint.is_closed() {
                            break;
                        }
                        warn!("被控端接受入站连接失败：{err}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                }
            };

            let svc = Arc::clone(&self);
            tokio::spawn(async move {
                svc.handle_accepted_peer(peer).await;
            });
        }
    }

    /// 对单条已建立的 Iroh 连接执行应用层握手、鉴权、协商，并在成功后拉起受管媒体与四平面任务。
    async fn handle_accepted_peer(self: Arc<Self>, peer: Arc<IrohPeerTransport>) {
        self.reap_stale_sessions().await;

        let maybe_hook = self
            .pre_handshake_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(hook) = maybe_hook {
            hook(peer.remote_endpoint_id()).await;
        }

        let handshake_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(10));
        let shared = Box::new(SharedPeerTransport::new(Arc::clone(&peer)));
        let record = match self
            .deps
            .orchestrator
            .handle_incoming_peer(shared, Utc::now(), handshake_deadline)
            .await
        {
            Ok(record) => record,
            Err(err) => {
                debug!("入站连接未通过握手或鉴权：{err}");
                return;
            }
        };

        self.reap_stale_sessions().await;

        info!(
            session_id = %record.session_id,
            peer = %record.peer_endpoint.short_label(),
            video_free = record.peer_capabilities.supported_codecs.is_empty(),
            codec = ?record.negotiated.selected_codec,
            "被控端入站会话握手完成，启动受管管线"
        );

        let drop_target_resolver = self
            .drop_target_resolver
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let window_cmd_tx = self
            .window_cmd_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let service_adopt_patch_builder = self
            .service_adopt_patch_builder
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();

        let is_video_session = !record.peer_capabilities.supported_codecs.is_empty();
        // 对桌面视频会话，在建立 DXGI 采集前提前启用防休眠并主动发送亮屏唤醒脉冲，
        // 避免显示器处于熄屏低功耗态时首帧 DuplicateOutput 直接返回 0x80070005。
        if is_video_session && self.deps.sleep_inhibitor.is_some() {
            let existing_desktop = self
                .active_sessions
                .lock()
                .await
                .values()
                .filter(|s| !s.is_video_free())
                .count();
            self.sync_sleep_inhibition(existing_desktop.saturating_add(1));
            let _ = tokio::task::spawn_blocking(nndesk_media::wake_windows_display).await;
        }

        match spawn_session_pumps(
            &self.deps,
            &self.cancel,
            record.clone(),
            Arc::clone(&peer),
            crate::host_pumps::SessionPumpHooks {
                drop_target_resolver,
                preferred_virtual_mic: Arc::clone(&self.preferred_virtual_mic),
                elevation_in_progress: Arc::clone(&self.elevation_in_progress),
                window_cmd_tx,
                service_adopt_patch_builder,
            },
        )
        .await
        {
            Ok(running) => {
                let sid = running.session_id();
                let is_video_free = running.is_video_free();
                let session_cancel = running.cancel_token();
                let (previous, desktop_count) = {
                    let mut guard = self.active_sessions.lock().await;
                    let prev = guard.insert(sid, running);
                    let count = guard.values().filter(|s| !s.is_video_free()).count();
                    (prev, count)
                };
                self.sync_sleep_inhibition(desktop_count);
                if !is_video_free {
                    self.notify_sessions_changed();
                }
                if let Some(old) = previous {
                    old.shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                        .await;
                }
                let svc_reap = Arc::clone(&self);
                tokio::spawn(async move {
                    session_cancel.cancelled().await;
                    svc_reap.reclaim_session(sid).await;
                });
            }
            Err(err) => {
                if is_video_session {
                    let desktop_count = self
                        .active_sessions
                        .lock()
                        .await
                        .values()
                        .filter(|s| !s.is_video_free())
                        .count();
                    self.sync_sleep_inhibition(desktop_count);
                }
                let readable_reason = format_media_start_failure(&err);
                warn!(session_id = %record.session_id, "启动被控端会话媒体管线失败：{err}");
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    peer.send_control(&ControlMessage::SessionClosing {
                        reason: readable_reason.clone(),
                    }),
                )
                .await;
                let _ = self
                    .deps
                    .orchestrator
                    .disconnect_session(
                        record.session_id,
                        &readable_reason,
                        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
                    )
                    .await;
            }
        }
    }

    /// 摘除并有界关闭单个已退出入站会话的 `HostMediaRunner` 与全部后台任务（并发幂等），返回是否实际移除。
    pub(super) async fn reclaim_session(&self, session_id: SessionId) -> bool {
        let (removed, desktop_count) = {
            let mut guard = self.active_sessions.lock().await;
            let r = guard.remove(&session_id);
            let count = guard.values().filter(|s| !s.is_video_free()).count();
            (r, count)
        };
        self.disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&session_id);
        self.sync_sleep_inhibition(desktop_count);
        if let Some(session) = removed {
            let was_video_free = session.is_video_free();
            session
                .shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                .await;
            let _ = self
                .deps
                .orchestrator
                .disconnect_session(
                    session_id,
                    "session exited",
                    ShutdownDeadline::from_timeout(Duration::from_secs(1)),
                )
                .await;
            debug!(%session_id, "已自动回收退出或被顶替的被控端会话资源");
            if !was_video_free {
                self.notify_sessions_changed();
            }
            true
        } else {
            false
        }
    }

    /// 注册远控画布拖放落点目录探测回调，用于将 `/@drop/...` 精准落盘至资源管理器活动目录或桌面。
    pub fn set_drop_target_resolver(&self, resolver: DropTargetDirResolver) {
        *self
            .drop_target_resolver
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(resolver);
    }

    /// 清理已不在编排器活跃表或已触发取消令牌的历史会话句柄。
    async fn reap_stale_sessions(&self) {
        let orchestrator_ids: HashSet<SessionId> = self
            .deps
            .orchestrator
            .active_sessions()
            .into_iter()
            .map(|rec| rec.session_id)
            .collect();
        let (stale, desktop_count): (Vec<RunningHostSession>, usize) = {
            let mut guard = self.active_sessions.lock().await;
            let stale_ids: Vec<SessionId> = guard
                .iter()
                .filter(|(sid, sess)| !orchestrator_ids.contains(sid) || sess.is_cancelled())
                .map(|(sid, _)| *sid)
                .collect();
            let drained = stale_ids
                .into_iter()
                .filter_map(|sid| guard.remove(&sid))
                .collect();
            let count = guard.values().filter(|s| !s.is_video_free()).count();
            (drained, count)
        };
        self.sync_sleep_inhibition(desktop_count);
        let had_stale = !stale.is_empty();
        for session in stale {
            session
                .shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                .await;
        }
        if had_stale {
            self.notify_sessions_changed();
        }
    }

    /// 按统一绝对截止时间关闭入站监听、释放防休眠、回收全部会话与虚拟显示器及默认麦克风。
    pub async fn shutdown(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.cancel.cancel();
        if let Some(handle) = self.accept_task.lock().await.take() {
            handle.abort();
            let remaining = deadline.remaining();
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, handle).await;
            }
        }
        let sessions: Vec<RunningHostSession> = {
            let mut guard = self.active_sessions.lock().await;
            guard.drain().map(|(_, sess)| sess).collect()
        };
        self.sync_sleep_inhibition(0);
        for session in sessions {
            session.shutdown(deadline).await;
        }
        if let Some(ref audio_ep) = self.deps.audio_endpoint {
            let _ = audio_ep.restore_original_default_mic();
        }
        self.deps.orchestrator.shutdown_all(deadline).await
    }
}
