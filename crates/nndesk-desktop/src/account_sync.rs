//! 自建服务器账号与设备同步管理器（`AccountSyncManager`）：
//! 负责加密保存/恢复 Bearer Token（经 `EncryptedSecretVault`）、登录后自动绑定本机与 30s 心跳、
//! 云端设备在线态与直连地址同步、同账号免 PIN 信任白名单注入及退出注销清理。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::{Local, Utc};
use nndesk_application::{
    HostSessionOrchestrator,
    ports::{
        storage::{DeviceRepository, SecretVault},
        transport::{PeerAddress, RelayPolicy, TransportEndpoint},
    },
};
use nndesk_domain::{AccessMode, AccessPolicy, Device, EndpointIdentity, TrustRecord};
use nndesk_infrastructure::{EncryptedSecretVault, SqliteDeviceRepository};
use nndesk_transport::IrohTransportEndpoint;
use nndesk_ui::{AccountSessionSnapshot, ServerProbeResult};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    server_client::{
        HeartbeatDeviceRequest, PatchDeviceRequest, RegisterDeviceRequest, ServerApiClient,
        ServerDeviceView, api_to_device_os, device_os_to_api,
    },
    shared_peer::current_device_os,
};

const ACCOUNT_SESSION_VAULT_KEY: &str = "nndesk/account/session/v1";
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// 加密存储在 `EncryptedSecretVault` 中的持久化账号会话凭据。
#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredAccountSession {
    server_url: String,
    username: String,
    token: String,
    relay_url: Option<String>,
}

/// 账号同步运行时共享内存状态。
#[derive(Default)]
struct AccountRuntimeState {
    session: Option<StoredAccountSession>,
    last_synced_at: Option<String>,
    last_sync_count: usize,
    peer_hints: HashMap<String, PeerAddress>,
    synced_endpoints: Vec<EndpointIdentity>,
}

/// 桌面端自建服务器账号、30s 心跳与同账号免 PIN 信任协调器。
pub struct AccountSyncManager {
    api: ServerApiClient,
    runtime_handle: tokio::runtime::Handle,
    vault: Arc<EncryptedSecretVault>,
    device_repo: Arc<SqliteDeviceRepository>,
    endpoint: Arc<IrohTransportEndpoint>,
    host_orchestrator: Arc<HostSessionOrchestrator>,
    state: Mutex<AccountRuntimeState>,
    base_policy: Mutex<AccessPolicy>,
    allow_same_account: Mutex<bool>,
    device_name: Mutex<String>,
    heartbeat_cancel: AsyncMutex<Option<CancellationToken>>,
}

/// 构造 `AccountSyncManager` 的结构化初始化参数，保持装配清晰无位置歧义。
pub struct AccountSyncInit {
    pub runtime_handle: tokio::runtime::Handle,
    pub vault: Arc<EncryptedSecretVault>,
    pub device_repo: Arc<SqliteDeviceRepository>,
    pub endpoint: Arc<IrohTransportEndpoint>,
    pub host_orchestrator: Arc<HostSessionOrchestrator>,
    pub initial_policy: AccessPolicy,
    pub allow_same_account: bool,
    pub device_name: String,
}

impl AccountSyncManager {
    /// 构造账号同步管理器（尚未发起网络请求，随后通过 `restore_saved_session` 按需恢复登录态）。
    pub fn new(init: AccountSyncInit) -> Result<Arc<Self>, String> {
        Ok(Arc::new(Self {
            api: ServerApiClient::new()?,
            runtime_handle: init.runtime_handle,
            vault: init.vault,
            device_repo: init.device_repo,
            endpoint: init.endpoint,
            host_orchestrator: init.host_orchestrator,
            state: Mutex::new(AccountRuntimeState::default()),
            base_policy: Mutex::new(init.initial_policy),
            allow_same_account: Mutex::new(init.allow_same_account),
            device_name: Mutex::new(init.device_name),
            heartbeat_cancel: AsyncMutex::new(None),
        }))
    }

    /// 启动时从 `EncryptedSecretVault` 静默恢复已保存的账号会话，并在后台启动注册与 30s 心跳。
    pub async fn restore_saved_session(self: &Arc<Self>) {
        let Ok(Some(raw)) = self.vault.load_secret(ACCOUNT_SESSION_VAULT_KEY).await else {
            return;
        };
        let Ok(stored) = serde_json::from_slice::<StoredAccountSession>(&raw) else {
            warn!("加密 Vault 中的账号会话 JSON 已损坏，已忽略并保持离线模式");
            return;
        };
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.session = Some(stored.clone());
        }
        // 校验令牌仍有效；若已失效（401）则静默清理本地缓存，网络不可达时保留离线快照待重试。
        match self.api.me(&stored.server_url, &stored.token).await {
            Ok(me) => {
                info!(username = %me.username, "已自动恢复自建服务器账号登录态");
                let _ = self.register_local_and_sync().await;
                self.restart_heartbeat_task().await;
            }
            Err(err) if err.contains("unauthorized") => {
                warn!("已保存的账号令牌已失效，自动切回未登录状态：{err}");
                let _ = self.clear_local_session().await;
            }
            Err(err) => {
                warn!("恢复账号态时暂未连通服务器，保留会话并在后台按心跳重试：{err}");
                self.restart_heartbeat_task().await;
            }
        }
    }

    /// 返回当前面向 UI 的只读账号会话快照。
    pub fn snapshot(&self) -> AccountSessionSnapshot {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match &guard.session {
            Some(sess) => AccountSessionSnapshot {
                signed_in: true,
                username: Some(sess.username.clone()),
                server_url: sess.server_url.clone(),
                sync_summary: format!("已同步 {} 台账号设备 · 30s 在线心跳", guard.last_sync_count),
                last_synced_at: guard.last_synced_at.clone(),
            },
            None => AccountSessionSnapshot::default(),
        }
    }

    /// 按对端 `EndpointId` 查询云端最新同步的直连地址与中继 URL 提示，辅助 P2P 一键建链。
    pub fn peer_address_hint(&self, endpoint_id: &str) -> Option<PeerAddress> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .peer_hints
            .get(endpoint_id)
            .cloned()
    }

    /// 同步用户核心设置变更（设备名与基础 `AccessPolicy`），并重新投影同账号免 PIN 信任列表。
    pub fn update_base_policy_and_name(
        &self,
        policy: AccessPolicy,
        device_name: String,
    ) -> Result<(), String> {
        *self.base_policy.lock().unwrap_or_else(|p| p.into_inner()) = policy;
        *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) = device_name;
        self.apply_effective_access_policy()
    }

    /// 动态开关「允许同账号设备免密直接控制本机」，实时增删被控端信任白名单。
    pub fn set_allow_same_account_control(&self, allow: bool) -> Result<(), String> {
        *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = allow;
        self.apply_effective_access_policy()
    }

    /// 探测自建服务器 `/api/v1/health` 连通性并返回实测延迟与中继节点状态描述。
    pub async fn test_server_connection(
        &self,
        server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        let (health, latency_ms) = self.api.health(server_url).await?;
        let relay_status = match health.relay_url {
            Some(url) => format!("中继可用：{url}（注册模式：{}）", health.registration_mode),
            None => format!(
                "纯目录/直连模式，未通告内置中继（注册模式：{}）",
                health.registration_mode
            ),
        };
        Ok(ServerProbeResult {
            latency_ms,
            relay_status,
        })
    }

    /// 登录自建服务器账号：加密落盘 Token、同步中继地址、绑定本机设备并拉取账号设备清单。
    pub async fn login(
        self: &Arc<Self>,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let normalized_url = ServerApiClient::normalize_base_url(server_url)?;
        let auth = self.api.login(&normalized_url, username, password).await?;
        self.finish_auth_session(normalized_url, auth.user.username, auth.token)
            .await
    }

    /// 在自建服务器注册新账号并直接完成登录、设备注册与同步。
    pub async fn register(
        self: &Arc<Self>,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let normalized_url = ServerApiClient::normalize_base_url(server_url)?;
        let auth = self
            .api
            .register(&normalized_url, username, password, None)
            .await?;
        self.finish_auth_session(normalized_url, auth.user.username, auth.token)
            .await
    }

    /// 退出登录：尽力调用服务端 `/api/v1/auth/logout` 吊销令牌、停止心跳、清理加密 Vault 与白名单。
    pub async fn logout(&self) -> Result<(), String> {
        let active = {
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .session
                .clone()
        };
        if let Some(sess) = active
            && let Err(err) = self.api.logout(&sess.server_url, &sess.token).await
        {
            debug!("退出登录通知服务端吊销令牌失败（仍继续本地清理）：{err}");
        }
        self.clear_local_session().await
    }

    /// 立即向服务端上报本机心跳并拉取同步账号设备列表，返回同步到的设备总数。
    pub async fn sync_devices(&self) -> Result<usize, String> {
        self.register_local_and_sync().await
    }

    /// 若当前处于登录态，将本地重命名/收藏变更异步同步到服务端（不阻断本地操作）。
    pub fn sync_device_patch_best_effort(
        self: &Arc<Self>,
        endpoint_id: String,
        name: Option<String>,
        favorite: Option<bool>,
    ) {
        let Some(sess) = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone()
        else {
            return;
        };
        let api = self.api.clone();
        self.runtime_handle.spawn(async move {
            let req = PatchDeviceRequest { name, favorite };
            if let Err(err) = api
                .patch_device(&sess.server_url, &sess.token, &endpoint_id, &req)
                .await
            {
                debug!(%endpoint_id, "同步设备属性变更至自建服务器失败：{err}");
            }
        });
    }

    /// 若当前处于登录态，将本地设备删除同步到服务端。
    pub fn sync_device_delete_best_effort(self: &Arc<Self>, endpoint_id: String) {
        let Some(sess) = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone()
        else {
            return;
        };
        let api = self.api.clone();
        self.runtime_handle.spawn(async move {
            if let Err(err) = api
                .delete_device(&sess.server_url, &sess.token, &endpoint_id)
                .await
            {
                debug!(%endpoint_id, "同步删除设备至自建服务器失败：{err}");
            }
        });
    }

    /// 应用退出时停止 30s 后台心跳任务。
    pub async fn shutdown(&self) {
        if let Some(cancel) = self.heartbeat_cancel.lock().await.take() {
            cancel.cancel();
        }
    }

    /// 登录/注册成功后的公共落盘、中继发现、设备同步与心跳启动流程。
    async fn finish_auth_session(
        self: &Arc<Self>,
        server_url: String,
        username: String,
        token: String,
    ) -> Result<AccountSessionSnapshot, String> {
        let relay_url = self
            .api
            .health(&server_url)
            .await
            .ok()
            .and_then(|(health, _)| health.relay_url);

        if let Some(url) = &relay_url
            && matches!(self.endpoint.relay_policy(), RelayPolicy::Custom(_))
        {
            let _ = self
                .endpoint
                .apply_relay_policy(RelayPolicy::Custom(vec![url.clone()]))
                .await;
        }

        let stored = StoredAccountSession {
            server_url,
            username,
            token,
            relay_url,
        };
        let encoded =
            serde_json::to_vec(&stored).map_err(|err| format!("编码账号会话失败：{err}"))?;
        self.vault
            .store_secret(ACCOUNT_SESSION_VAULT_KEY, &encoded)
            .await
            .map_err(|err| format!("写入加密 Vault 账号会话失败：{err}"))?;

        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.session = Some(stored);
        }

        let _ = self.register_local_and_sync().await?;
        self.restart_heartbeat_task().await;
        Ok(self.snapshot())
    }

    /// 绑定本机节点并拉取当前账号全部云端设备，合并入本地 SQLite 与同账号免 PIN 信任白名单。
    async fn register_local_and_sync(&self) -> Result<usize, String> {
        let sess = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone()
            .ok_or_else(|| "请先登录自建服务器账号后再同步设备".to_owned())?;

        let local_id = self.endpoint.local_endpoint_id();
        let local_addr = self.endpoint.local_peer_address().ok();
        let direct_addrs = local_addr
            .as_ref()
            .map(|a| a.direct_addrs.clone())
            .unwrap_or_default();
        let relay_url = local_addr
            .as_ref()
            .and_then(|a| a.relay_url.clone())
            .or_else(|| sess.relay_url.clone());
        let local_name = self
            .device_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();

        let reg_req = RegisterDeviceRequest {
            endpoint_id: local_id.as_str().to_owned(),
            name: if local_name.trim().is_empty() {
                "nnDesk".to_owned()
            } else {
                local_name
            },
            os: device_os_to_api(current_device_os()).to_owned(),
            favorite: false,
            wol_mac: None,
            wol_broadcast: None,
            relay_url,
            direct_addrs,
        };
        self.api
            .register_device(&sess.server_url, &sess.token, &reg_req)
            .await?;

        let cloud_devices = self.api.list_devices(&sess.server_url, &sess.token).await?;
        self.merge_cloud_devices(&cloud_devices).await?;
        self.apply_effective_access_policy()?;
        Ok(cloud_devices.len())
    }

    /// 将服务端返回的设备列表合并入本地 SQLite 设备簿并更新直连地址与在线态缓存。
    async fn merge_cloud_devices(&self, cloud: &[ServerDeviceView]) -> Result<(), String> {
        let now = Utc::now();
        let existing = self
            .device_repo
            .list_devices()
            .await
            .map_err(|err| format!("读取本地设备簿失败：{err}"))?;
        let mut by_ep: HashMap<String, Device> = existing
            .into_iter()
            .map(|dev| (dev.endpoint_id.as_str().to_owned(), dev))
            .collect();

        let mut peer_hints = HashMap::new();
        let mut synced_endpoints = Vec::new();
        for item in cloud {
            let Ok(ep) = EndpointIdentity::parse(&item.endpoint_id) else {
                continue;
            };
            synced_endpoints.push(ep.clone());
            peer_hints.insert(
                ep.as_str().to_owned(),
                PeerAddress {
                    endpoint_id: ep.clone(),
                    relay_url: item.relay_url.clone(),
                    direct_addrs: item.direct_addrs.clone(),
                },
            );

            let mut dev = match by_ep.remove(ep.as_str()) {
                Some(mut existing_dev) => {
                    let _ = existing_dev.rename(&item.name, now);
                    existing_dev.favorite = item.favorite;
                    existing_dev.os = api_to_device_os(&item.os);
                    existing_dev
                }
                None => {
                    match Device::new(&item.name, ep.clone(), api_to_device_os(&item.os), now) {
                        Ok(mut created) => {
                            created.favorite = item.favorite;
                            created
                        }
                        Err(_) => continue,
                    }
                }
            };
            if item.online {
                dev.mark_online(item.direct_addrs.clone(), now);
            } else {
                dev.mark_offline(now);
            }
            if let Err(err) = self.device_repo.save_device(&dev).await {
                warn!(endpoint = %ep.short_label(), "写入云端同步设备至本地 SQLite 失败：{err}");
            }
        }

        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.peer_hints = peer_hints;
        guard.synced_endpoints = synced_endpoints;
        guard.last_sync_count = cloud.len();
        guard.last_synced_at = Some(Local::now().format("%H:%M:%S").to_string());
        Ok(())
    }

    /// 重启 30s 周期心跳与设备在线态拉取任务，先取消旧任务防重复并发。
    async fn restart_heartbeat_task(self: &Arc<Self>) {
        let next_cancel = CancellationToken::new();
        {
            let mut guard = self.heartbeat_cancel.lock().await;
            if let Some(old) = guard.replace(next_cancel.clone()) {
                old.cancel();
            }
        }

        let mgr = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = next_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let maybe_sess = mgr
                            .state
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .session
                            .clone();
                        let Some(sess) = maybe_sess else {
                            break;
                        };
                        let local_id = mgr.endpoint.local_endpoint_id();
                        let local_addr = mgr.endpoint.local_peer_address().ok();
                        let hb_req = HeartbeatDeviceRequest {
                            endpoint_id: local_id.as_str().to_owned(),
                            relay_url: local_addr
                                .as_ref()
                                .and_then(|a| a.relay_url.clone())
                                .or_else(|| sess.relay_url.clone()),
                            direct_addrs: local_addr
                                .map(|a| a.direct_addrs)
                                .unwrap_or_default(),
                        };
                        if let Err(err) = mgr
                            .api
                            .heartbeat_device(&sess.server_url, &sess.token, &hb_req)
                            .await
                        {
                            debug!("自建服务器 30s 心跳上报失败：{err}");
                            continue;
                        }
                        if let Ok(devices) = mgr
                            .api
                            .list_devices(&sess.server_url, &sess.token)
                            .await
                        {
                            let _ = mgr.merge_cloud_devices(&devices).await;
                            let _ = mgr.apply_effective_access_policy();
                        }
                    }
                }
            }
        });
    }

    /// 将基础 `AccessPolicy` 与同账号免 PIN 信任节点（当登录且开启开关时）合成后写入被控端编排器。
    fn apply_effective_access_policy(&self) -> Result<(), String> {
        let mut policy = self
            .base_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let allow_same = *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let local_id = self.endpoint.local_endpoint_id();
        let (signed_in, synced_eps) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (guard.session.is_some(), guard.synced_endpoints.clone())
        };

        if signed_in && allow_same {
            let now = Utc::now();
            for ep in synced_eps {
                if ep == local_id {
                    continue;
                }
                if !policy
                    .trusted_peers
                    .iter()
                    .any(|tp| tp.peer_endpoint == ep && !tp.revoked)
                {
                    policy.trusted_peers.push(TrustRecord {
                        peer_endpoint: ep,
                        display_name: "同账号信任设备".to_owned(),
                        granted_mode: AccessMode::FullControl,
                        trusted_at: now,
                        expires_at: None,
                        revoked: false,
                    });
                }
            }
        }

        self.host_orchestrator
            .update_access_policy(policy)
            .map_err(|err| format!("更新被控端访问策略失败：{err}"))
    }

    /// 清理本地内存态、加密 Vault 会话、后台心跳与同账号信任白名单。
    async fn clear_local_session(&self) -> Result<(), String> {
        self.shutdown().await;
        let _ = self.vault.delete_secret(ACCOUNT_SESSION_VAULT_KEY).await;
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.session = None;
            guard.last_synced_at = None;
            guard.last_sync_count = 0;
            guard.peer_hints.clear();
            guard.synced_endpoints.clear();
        }
        self.apply_effective_access_policy()
    }
}
