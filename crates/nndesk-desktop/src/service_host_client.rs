//! 桌面端委派被控客户端（`ServiceHostClient`）：
//! 当 Windows 后台系统服务（`NNDeskHostService`）已运行时，桌面端通过命名管道 `\\.\pipe\nndesk-host-ctrl-v1`
//! 委派全部被控职责给高权限系统服务 Worker，桌面自身以独立 `viewer_seed` 纯主控身份运行：
//! - 首次启动自动执行 `AdoptAndSync` 将老节点 32 字节 Ed25519 种子与全套设置平滑移交给服务，老设备 ID 零变化；
//! - 内存缓存最新 `HostServiceSnapshot`，保障 GPUI 主线程 0ms 零阻塞读取 PIN、节点状态与「本机被控中」列表；
//! - 后台 1s 轻量轮询同步入站主控会话变化并触发 `WindowCommand::SyncIncomingHostState` 驱动置顶胶囊窗。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use crossbeam_channel::Sender;
use nndesk_application::ports::transport::PeerAddress;
use nndesk_domain::{EndpointIdentity, SessionId};
use nndesk_infrastructure::{
    HOST_CONTROL_PIPE_NAME, HostAssistAuthModeDto, HostIncomingControllerDto,
    HostServiceAdoptPayload, HostServiceConfigPatch, HostServiceRequest, HostServiceResponse,
    HostServiceSnapshot, encode_host_secret_b64, endpoint_id_from_ed25519_seed,
    send_host_control_request,
};
use nndesk_ui::{AssistAuthMode as UiAssistAuthMode, IncomingControllerSession};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::runtime::WindowCommand;

const INITIAL_PIPE_WAIT_BUDGET: Duration = Duration::from_secs(6);
const ADOPT_RESPAWN_WAIT_BUDGET: Duration = Duration::from_secs(8);
const IPC_CALL_TIMEOUT: Duration = Duration::from_secs(2);
const SNAPSHOT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// 桌面端连接系统服务被控端的控制面客户端与 0ms 内存快照缓存。
pub struct ServiceHostClient {
    pipe_name: String,
    runtime_handle: tokio::runtime::Handle,
    snapshot: Arc<Mutex<HostServiceSnapshot>>,
    connected_online: Arc<Mutex<bool>>,
    pending_adopt: Arc<Mutex<Option<HostServiceAdoptPayload>>>,
    disconnecting_ids: Arc<Mutex<HashSet<SessionId>>>,
    window_cmd_tx: Sender<WindowCommand>,
    poll_cancel: CancellationToken,
}

impl ServiceHostClient {
    /// 启动时有界探测并连接系统服务控制管道，按需完成首次老身份移交（`AdoptAndSync`）后拉起后台 1s 同步循环。
    ///
    /// 设计取舍：当 SCM 已报告服务处于 `Running / StartPending` 但 4s 内管道仍未就绪时，
    /// 绝不回退启动重复内置被控端（彻底防脑裂），而是保留 `pending_adopt` 由后台 1s 轮询自动补完接管。
    pub async fn connect_and_adopt(
        runtime_handle: tokio::runtime::Handle,
        host_seed: [u8; 32],
        initial_host_name: String,
        initial_patch: HostServiceConfigPatch,
        window_cmd_tx: Sender<WindowCommand>,
    ) -> Arc<Self> {
        let pipe_name = HOST_CONTROL_PIPE_NAME.to_owned();
        let fallback_ep = endpoint_id_from_ed25519_seed(&host_seed)
            .unwrap_or_else(|_| EndpointIdentity::parse("0".repeat(64)).expect("zero hex ep"));
        let adopt_payload = HostServiceAdoptPayload {
            node_seed_b64: encode_host_secret_b64(&host_seed),
            config: initial_patch.clone(),
        };

        let mut connected_online = false;
        let mut pending_adopt = Some(adopt_payload.clone());
        let mut initial_snapshot = HostServiceSnapshot {
            endpoint_id: fallback_ep.clone(),
            direct_addrs: Vec::new(),
            relay_url: None,
            relay_connected: false,
            observed_public_addrs: 0,
            relay_last_error: Some("正在连接后台系统服务…".to_owned()),
            host_name: initial_host_name,
            current_pin: "------".to_owned(),
            allow_incoming: true,
            allow_file_transfer: true,
            identity_adopted: false,
            incoming_controllers: Vec::new(),
        };

        if let Some(snap) = wait_for_snapshot(&pipe_name, INITIAL_PIPE_WAIT_BUDGET).await {
            connected_online = true;
            if !snap.identity_adopted {
                info!("检测到系统服务尚未移交桌面端原节点身份，执行平滑 AdoptAndSync");
                match send_host_control_request(
                    &pipe_name,
                    &HostServiceRequest::AdoptAndSync(adopt_payload),
                    Duration::from_secs(3),
                )
                .await
                {
                    Ok(HostServiceResponse::AdoptedRestarting) => {
                        if let Some(respawned) = wait_for_adopted_snapshot(
                            &pipe_name,
                            &fallback_ep,
                            ADOPT_RESPAWN_WAIT_BUDGET,
                        )
                        .await
                        {
                            info!(
                                endpoint_id = %respawned.endpoint_id.short_label(),
                                "系统服务已完成身份移交并无缝重启就绪"
                            );
                            initial_snapshot = respawned;
                            pending_adopt = None;
                        } else {
                            warn!("等待系统服务身份移交重启超时，后台轮询将继续自动重连");
                            initial_snapshot = snap;
                        }
                    }
                    Ok(HostServiceResponse::Snapshot(updated)) => {
                        initial_snapshot = updated;
                        pending_adopt = None;
                    }
                    Ok(other) => {
                        warn!("系统服务响应 AdoptAndSync 非预期结果：{other:?}");
                        initial_snapshot = snap;
                    }
                    Err(err) => {
                        warn!("发送 AdoptAndSync 到系统服务失败：{err}");
                        initial_snapshot = snap;
                    }
                }
            } else {
                pending_adopt = None;
                let _ = send_host_control_request(
                    &pipe_name,
                    &HostServiceRequest::UpdateConfig(initial_patch),
                    IPC_CALL_TIMEOUT,
                )
                .await;
                initial_snapshot = wait_for_snapshot(&pipe_name, Duration::from_millis(800))
                    .await
                    .unwrap_or(snap);
            }
        } else {
            warn!("4s 内暂未连通系统服务控制管道，桌面端以零脑裂委派模式启动并由后台自动重连");
        }

        let client = Arc::new(Self {
            pipe_name,
            runtime_handle: runtime_handle.clone(),
            snapshot: Arc::new(Mutex::new(initial_snapshot)),
            connected_online: Arc::new(Mutex::new(connected_online)),
            pending_adopt: Arc::new(Mutex::new(pending_adopt)),
            disconnecting_ids: Arc::new(Mutex::new(HashSet::new())),
            window_cmd_tx,
            poll_cancel: CancellationToken::new(),
        });
        client.spawn_background_poller();
        client
    }

    /// 供隔离单元测试构造绑定自定义管道与初始快照的委派客户端（不触碰真实系统管道）。
    pub fn from_test_snapshot(
        pipe_name: String,
        runtime_handle: tokio::runtime::Handle,
        initial_snapshot: HostServiceSnapshot,
        window_cmd_tx: Sender<WindowCommand>,
    ) -> Arc<Self> {
        Arc::new(Self {
            pipe_name,
            runtime_handle,
            snapshot: Arc::new(Mutex::new(initial_snapshot)),
            connected_online: Arc::new(Mutex::new(true)),
            pending_adopt: Arc::new(Mutex::new(None)),
            disconnecting_ids: Arc::new(Mutex::new(HashSet::new())),
            window_cmd_tx,
            poll_cancel: CancellationToken::new(),
        })
    }

    /// 0ms 读取内存缓存的最新系统服务运行快照。
    pub fn snapshot(&self) -> HostServiceSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 当前是否已与系统服务控制管道连通。
    pub fn is_online(&self) -> bool {
        *self
            .connected_online
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// 0ms 返回系统服务持有的本机对外被控 `EndpointIdentity`。
    pub fn endpoint_id(&self) -> EndpointIdentity {
        self.snapshot().endpoint_id
    }

    /// 0ms 构造系统服务的 `PeerAddress`（供分享票据与自回环连接直连提示使用）。
    pub fn peer_address(&self) -> PeerAddress {
        let snap = self.snapshot();
        PeerAddress {
            endpoint_id: snap.endpoint_id,
            relay_url: snap.relay_url,
            direct_addrs: snap.direct_addrs,
        }
    }

    /// 0ms 读取系统服务当前的 6 位临时访问 PIN。
    pub fn temporary_pin(&self) -> String {
        self.snapshot().current_pin
    }

    /// 0ms 读取当前入站主控会话快照（过滤已乐观标记断开的 ID）。
    pub fn incoming_controllers(&self) -> Vec<IncomingControllerSession> {
        let disconnecting = self
            .disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        self.snapshot()
            .incoming_controllers
            .into_iter()
            .filter(|dto| !disconnecting.contains(&dto.session_id))
            .map(dto_to_incoming_session)
            .collect()
    }

    /// 在 GPUI 主线程同步将指定入站会话标记为正在断开（0ms 乐观摘除防连点）。
    pub fn mark_session_disconnecting(&self, session_id: SessionId) -> bool {
        let exists = self
            .snapshot()
            .incoming_controllers
            .iter()
            .any(|c| c.session_id == session_id);
        if !exists {
            return false;
        }
        self.disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(session_id)
    }

    /// 在 GPUI 主线程同步将全部活跃入站会话标记为正在断开。
    pub fn mark_all_sessions_disconnecting(&self) -> Vec<SessionId> {
        let ids: Vec<SessionId> = self
            .snapshot()
            .incoming_controllers
            .into_iter()
            .map(|c| c.session_id)
            .collect();
        if !ids.is_empty() {
            let mut guard = self
                .disconnecting_ids
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for &sid in &ids {
                guard.insert(sid);
            }
        }
        ids
    }

    /// 异步请求系统服务轮换新的 6 位临时访问 PIN，并立即刷新本地内存快照。
    pub async fn rotate_pin(&self) -> Result<String, String> {
        match send_host_control_request(
            &self.pipe_name,
            &HostServiceRequest::RotatePin,
            IPC_CALL_TIMEOUT,
        )
        .await
        {
            Ok(HostServiceResponse::PinRotated { pin }) => {
                self.snapshot
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .current_pin = pin.clone();
                let _ = self
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
                Ok(pin)
            }
            Ok(HostServiceResponse::Error { message }) => Err(message),
            Ok(other) => Err(format!("刷新系统服务临时 PIN 返回异常响应：{other:?}")),
            Err(err) => Err(format!("刷新系统服务临时 PIN 失败：{err}")),
        }
    }

    /// 异步将配置增量补丁推送至系统服务。
    pub async fn update_config(&self, patch: HostServiceConfigPatch) -> Result<(), String> {
        match send_host_control_request(
            &self.pipe_name,
            &HostServiceRequest::UpdateConfig(patch),
            IPC_CALL_TIMEOUT,
        )
        .await
        {
            Ok(HostServiceResponse::Ok) => Ok(()),
            Ok(HostServiceResponse::Error { message }) => Err(message),
            Ok(other) => Err(format!("同步配置到系统服务返回异常：{other:?}")),
            Err(err) => Err(format!("同步配置到系统服务失败：{err}")),
        }
    }

    /// 非阻塞后台推送配置增量补丁至系统服务（供 GPUI 主线程 0ms 调用）。
    pub fn push_config_async(self: &Arc<Self>, patch: HostServiceConfigPatch) {
        let client = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            if let Err(err) = client.update_config(patch).await {
                debug!("后台同步配置至系统服务失败：{err}");
            }
        });
    }

    /// 非阻塞同步云端账号会话 JSON 至系统服务（登录/恢复/中继元信息更新后调用）。
    pub fn push_account_session_async(self: &Arc<Self>, session_json: Option<String>) {
        self.push_config_async(HostServiceConfigPatch {
            account_session_json: Some(session_json),
            ..HostServiceConfigPatch::default()
        });
    }

    /// 异步通知系统服务立即清空云端会话并停止 30s 心跳（用于安全退出登录时序）。
    pub async fn clear_cloud_session(&self) -> Result<(), String> {
        match send_host_control_request(
            &self.pipe_name,
            &HostServiceRequest::ClearCloudSession,
            IPC_CALL_TIMEOUT,
        )
        .await
        {
            Ok(HostServiceResponse::Ok) => Ok(()),
            Ok(HostServiceResponse::Error { message }) => Err(message),
            Ok(other) => Err(format!("清理系统服务云端会话返回异常：{other:?}")),
            Err(err) => Err(format!("清理系统服务云端会话失败：{err}")),
        }
    }

    /// 异步踢出单个入站主控会话并刷新本地缓存快照。
    pub async fn kick_session(&self, session_id: SessionId) -> Result<(), String> {
        let res = send_host_control_request(
            &self.pipe_name,
            &HostServiceRequest::KickSession { session_id },
            Duration::from_secs(4),
        )
        .await;
        self.disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&session_id);
        let _ = self.refresh_snapshot_once().await;
        match res {
            Ok(HostServiceResponse::Ok) => Ok(()),
            Ok(HostServiceResponse::Error { message }) => Err(message),
            Ok(other) => Err(format!("断开系统服务入站会话返回异常：{other:?}")),
            Err(err) => Err(format!("断开系统服务入站会话失败：{err}")),
        }
    }

    /// 异步踢出全部入站主控会话并刷新本地缓存快照。
    pub async fn kick_all_sessions(&self) -> Result<(), String> {
        let res = send_host_control_request(
            &self.pipe_name,
            &HostServiceRequest::KickAllSessions,
            Duration::from_secs(4),
        )
        .await;
        self.disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        let _ = self.refresh_snapshot_once().await;
        match res {
            Ok(HostServiceResponse::Ok) => Ok(()),
            Ok(HostServiceResponse::Error { message }) => Err(message),
            Ok(other) => Err(format!("断开全部系统服务入站会话返回异常：{other:?}")),
            Err(err) => Err(format!("断开全部系统服务入站会话失败：{err}")),
        }
    }

    /// 通知系统服务重新探测虚拟外设驱动并向在途会话热广播最新 `HostInfo`。
    pub fn refresh_drivers_and_broadcast_async(self: &Arc<Self>) {
        let client = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let _ = send_host_control_request(
                &client.pipe_name,
                &HostServiceRequest::RefreshDriversAndBroadcast,
                Duration::from_secs(4),
            )
            .await;
        });
    }

    /// 通知系统服务清除历史驱动熔断并在隔离探针中重新检测本机硬件编解码能力。
    pub fn reprobe_hardware_codecs_async(self: &Arc<Self>) {
        let client = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let _ = send_host_control_request(
                &client.pipe_name,
                &HostServiceRequest::ReprobeHardwareCodecs,
                Duration::from_secs(8),
            )
            .await;
        });
    }

    /// 异步请求系统服务立即清空全部受管虚拟显示器（含常驻与临时屏，保留外部自建屏）。
    pub async fn purge_all_virtual_displays(&self) -> Result<(), String> {
        match send_host_control_request(
            &self.pipe_name,
            &HostServiceRequest::PurgeAllVirtualDisplays,
            Duration::from_secs(8),
        )
        .await
        {
            Ok(HostServiceResponse::Ok) => Ok(()),
            Ok(HostServiceResponse::Error { message }) => Err(message),
            Ok(other) => Err(format!("清空系统服务虚拟显示器返回异常：{other:?}")),
            Err(err) => Err(format!("清空系统服务虚拟显示器失败：{err}")),
        }
    }

    /// 桌面端退出时仅停止本地轮询任务，绝不干扰后台持续运行的系统服务。
    pub fn shutdown(&self) {
        self.poll_cancel.cancel();
    }

    async fn refresh_snapshot_once(&self) -> bool {
        let Ok(HostServiceResponse::Snapshot(fresh)) = send_host_control_request(
            &self.pipe_name,
            &HostServiceRequest::GetSnapshot,
            Duration::from_millis(900),
        )
        .await
        else {
            *self
                .connected_online
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = false;
            return false;
        };

        *self
            .connected_online
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = true;

        let pending_payload = if !fresh.identity_adopted {
            self.pending_adopt
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        } else {
            *self.pending_adopt.lock().unwrap_or_else(|p| p.into_inner()) = None;
            None
        };

        if let Some(payload) = pending_payload {
            match send_host_control_request(
                &self.pipe_name,
                &HostServiceRequest::AdoptAndSync(payload),
                Duration::from_secs(3),
            )
            .await
            {
                Ok(HostServiceResponse::AdoptedRestarting) => return true,
                Ok(HostServiceResponse::Snapshot(updated)) => {
                    *self.pending_adopt.lock().unwrap_or_else(|p| p.into_inner()) = None;
                    self.apply_snapshot_and_notify(updated);
                    return true;
                }
                _ => {}
            }
        }

        self.apply_snapshot_and_notify(fresh);
        true
    }

    fn apply_snapshot_and_notify(&self, fresh: HostServiceSnapshot) {
        let (incoming_changed, console_changed) = {
            let mut guard = self.snapshot.lock().unwrap_or_else(|p| p.into_inner());
            let inc_changed = guard.incoming_controllers != fresh.incoming_controllers;
            let con_changed = guard.endpoint_id != fresh.endpoint_id
                || guard.current_pin != fresh.current_pin
                || guard.relay_connected != fresh.relay_connected
                || guard.relay_url != fresh.relay_url
                || guard.host_name != fresh.host_name;
            *guard = fresh;
            (inc_changed, con_changed)
        };
        if incoming_changed {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::SyncIncomingHostState);
        }
        if console_changed {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        }
    }

    fn spawn_background_poller(self: &Arc<Self>) {
        let client = Arc::clone(self);
        let cancel = self.poll_cancel.clone();
        self.runtime_handle.spawn(async move {
            let mut interval = tokio::time::interval(SNAPSHOT_POLL_INTERVAL);
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let _ = client.refresh_snapshot_once().await;
                    }
                }
            }
        });
    }
}

/// 将 UI 层远程协助鉴权模式转换为控制面 DTO 枚举。
pub fn map_ui_auth_mode_to_dto(mode: UiAssistAuthMode) -> HostAssistAuthModeDto {
    match mode {
        UiAssistAuthMode::PinOnly => HostAssistAuthModeDto::PinOnly,
        UiAssistAuthMode::UnattendedOnly => HostAssistAuthModeDto::UnattendedOnly,
        UiAssistAuthMode::Both => HostAssistAuthModeDto::Both,
    }
}

fn dto_to_incoming_session(dto: HostIncomingControllerDto) -> IncomingControllerSession {
    IncomingControllerSession {
        session_id: dto.session_id,
        peer_endpoint: dto.peer_endpoint,
        client_name: dto.client_name,
        client_os: dto.client_os,
        access_mode: dto.access_mode,
        same_account: dto.same_account,
        connected_secs: dto.connected_secs,
    }
}

async fn wait_for_snapshot(pipe_name: &str, budget: Duration) -> Option<HostServiceSnapshot> {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        if let Ok(HostServiceResponse::Snapshot(snap)) = send_host_control_request(
            pipe_name,
            &HostServiceRequest::GetSnapshot,
            Duration::from_millis(700),
        )
        .await
        {
            return Some(snap);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn wait_for_adopted_snapshot(
    pipe_name: &str,
    expected_endpoint_id: &EndpointIdentity,
    budget: Duration,
) -> Option<HostServiceSnapshot> {
    let deadline = tokio::time::Instant::now() + budget;
    // 先等待旧 Worker 优雅关闭管道，再精确核验新 Worker 已按目标移交种子上线，避免读到旧实例残留快照。
    tokio::time::sleep(Duration::from_millis(300)).await;
    loop {
        if let Ok(HostServiceResponse::Snapshot(snap)) = send_host_control_request(
            pipe_name,
            &HostServiceRequest::GetSnapshot,
            Duration::from_millis(700),
        )
        .await
            && snap.identity_adopted
            && snap.endpoint_id == *expected_endpoint_id
        {
            return Some(snap);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
