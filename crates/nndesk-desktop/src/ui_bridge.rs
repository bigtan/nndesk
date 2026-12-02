//! 主控制台 UI 桥接实现（`DesktopUiBridge`）：将 `nndesk-ui::UiAppBridge` 全部动作对接至
//! `DesktopRuntime` 装配的真实设备簿、设置存储、账号同步、Iroh 节点、mDNS、剪贴板、WoL、
//! 文件传输追踪与 Plane 3 TCP 端口映射运行时（零空转按钮、零假成功态）。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::{
    ControlMessage, RemotePowerAction, ShutdownDeadline,
    ports::{
        storage::{AppSettings, DeviceRepository, SecretVault, SettingsStore},
        system::{ClipboardPayload, ClipboardPort, PlatformPermissionState},
        transport::{DiscoveredLanPeer, LanDiscovery, RelayPolicy, TransportEndpoint},
    },
};
use nndesk_domain::{
    AccessMode, Device, DeviceId, PortForwardDirection, PortMappingRule, PortProtocol,
    QuickLaunchPreset, TransferId,
};
use nndesk_transport::{CustomRelayHint, validate_relay_policy};
use nndesk_ui::{
    AccountSessionSnapshot, LocalNodeStatus, PortForwardRuleView, ServerProbeResult,
    SessionLaunchRequest, TransferProgressItem, UiAppBridge, UiExtraPreferences,
};
use tracing::warn;
use uuid::Uuid;

use crate::{
    runtime::{DesktopRuntime, WindowCommand, map_ui_assist_auth_mode},
    shared_peer::current_device_os,
};

/// 注入 `MainConsoleView` 的生产级 `UiAppBridge` 实现，全量对接真实存储、传输、账号与窗口管理。
pub struct DesktopUiBridge {
    runtime: Arc<DesktopRuntime>,
}

impl DesktopUiBridge {
    /// 绑定桌面端组合根构造 `UiAppBridge` 实例。
    pub fn new(runtime: Arc<DesktopRuntime>) -> Arc<Self> {
        Arc::new(Self { runtime })
    }

    /// 按设备主键查找其 `EndpointIdentity` 字符串表示，用于匹配活跃会话。
    fn device_endpoint_str(&self, device_id: DeviceId) -> String {
        self.runtime
            .runtime_handle
            .block_on(self.runtime.device_repo.get_device(device_id))
            .ok()
            .flatten()
            .map(|dev| dev.endpoint_id.as_str().to_owned())
            .unwrap_or_default()
    }
}

impl UiAppBridge for DesktopUiBridge {
    fn local_node_status(&self) -> LocalNodeStatus {
        let endpoint_id = self.runtime.endpoint.local_endpoint_id();
        if self.runtime.endpoint.is_closed() {
            return LocalNodeStatus {
                ready: false,
                path_summary: "P2P 节点离线".to_owned(),
                detail_tooltip: format!("本机 EndpointId：{}", endpoint_id.as_str()),
                endpoint_id,
            };
        }

        let policy = self.runtime.endpoint.relay_policy();
        let relay = self.runtime.endpoint.relay_connection_snapshot();
        let (ready, path_summary, detail_tooltip) = match policy {
            RelayPolicy::Disabled => (
                true,
                "P2P 就绪 · 仅局域网直连".to_owned(),
                format!(
                    "已禁用公网中继（仅局域网直连）\n本机 EndpointId：{}",
                    endpoint_id.as_str()
                ),
            ),
            RelayPolicy::DefaultN0 => {
                if relay.connected {
                    let host = relay.home_relay_url.as_deref().unwrap_or("N0 默认中继");
                    (
                        true,
                        "P2P 就绪 · N0 中继已连".to_owned(),
                        format!(
                            "公网 N0 中继已连通：{host}（已探测公网直连候选 {} 个）\n点击复制本机 EndpointId：{}",
                            relay.observed_public_addrs,
                            endpoint_id.as_str()
                        ),
                    )
                } else if let Some(err) = relay.last_error {
                    (
                        false,
                        "N0 中继未连通 · 仅局域网".to_owned(),
                        format!(
                            "未能连接海外默认 N0 公共中继：{err}\n跨家庭网建议检查网络/系统代理，或在「设置 → 网络」改用自建 nndesk-server 中继\n本机 EndpointId：{}",
                            endpoint_id.as_str()
                        ),
                    )
                } else {
                    (
                        false,
                        "正在连接 N0 公共中继…".to_owned(),
                        format!(
                            "正在后台探测海外 N0 公共中继，就绪前仅支持局域网直连\n本机 EndpointId：{}",
                            endpoint_id.as_str()
                        ),
                    )
                }
            }
            RelayPolicy::Custom(_) => {
                if relay.connected {
                    let host = relay.home_relay_url.as_deref().unwrap_or("自定义中继");
                    (
                        true,
                        "P2P 就绪 · 自建中继已连".to_owned(),
                        format!(
                            "自定义私有中继已连通：{host}（已探测公网直连候选 {} 个）\n点击复制本机 EndpointId：{}",
                            relay.observed_public_addrs,
                            endpoint_id.as_str()
                        ),
                    )
                } else if let Some(err) = relay.last_error {
                    (
                        false,
                        "自建中继未连通 · 重试中".to_owned(),
                        format!(
                            "自定义中继连接失败：{err}\n请检查服务器地址、HTTPS/HTTP 端口与 UDP 7842 防火墙放行\n本机 EndpointId：{}",
                            endpoint_id.as_str()
                        ),
                    )
                } else {
                    (
                        false,
                        "正在连接自建中继…".to_owned(),
                        format!(
                            "正在连接自定义私有中继，就绪后自动支持跨网打洞与中继\n本机 EndpointId：{}",
                            endpoint_id.as_str()
                        ),
                    )
                }
            }
        };

        LocalNodeStatus {
            ready,
            path_summary,
            detail_tooltip,
            endpoint_id,
        }
    }

    fn local_share_ticket(&self) -> String {
        let settings = self.runtime.cached_settings();
        match self.runtime.endpoint.local_peer_address() {
            Ok(addr) => self
                .runtime
                .directory
                .generate_share_ticket(addr, Some(settings.device_name), Some(current_device_os()))
                .unwrap_or_else(|_| self.runtime.endpoint.local_endpoint_id().to_string()),
            Err(_) => self.runtime.endpoint.local_endpoint_id().to_string(),
        }
    }

    fn local_temporary_pin(&self) -> String {
        self.runtime.temporary_pin()
    }

    fn refresh_temporary_pin(&self) -> Result<String, String> {
        self.runtime.rotate_pin().map_err(|err| err.to_string())
    }

    fn copy_to_clipboard(&self, text: &str) -> Result<(), String> {
        let payload = ClipboardPayload::Text(text.to_owned());
        self.runtime
            .runtime_handle
            .block_on(self.runtime.clipboard.write(&payload))
            .map_err(|err| err.to_string())
    }

    fn devices(&self) -> Vec<Device> {
        self.runtime
            .runtime_handle
            .block_on(self.runtime.directory.list_merged_devices())
            .unwrap_or_default()
    }

    fn discovered_lan_peers(&self) -> Vec<DiscoveredLanPeer> {
        let Some(mdns) = &self.runtime.lan_discovery else {
            return Vec::new();
        };
        self.runtime
            .runtime_handle
            .block_on(mdns.discovered_peers())
            .unwrap_or_default()
    }

    fn transfers(&self) -> Vec<TransferProgressItem> {
        self.runtime.transfer_manager.list_progress_items()
    }

    fn settings(&self) -> AppSettings {
        self.runtime.cached_settings()
    }

    fn save_settings(
        &self,
        draft: AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, String> {
        validate_relay_policy(&draft.relay_policy).map_err(|err| err.to_string())?;
        draft
            .access_policy
            .validate()
            .map_err(|err| err.to_string())?;
        draft
            .default_profile
            .validate()
            .map_err(|err| err.to_string())?;

        let saved = self
            .runtime
            .runtime_handle
            .block_on(
                self.runtime
                    .settings_store
                    .save_if_revision_matches(&draft, expected_revision),
            )
            .map_err(|err| err.to_string())?;

        let relay_hint = match &saved.relay_policy {
            RelayPolicy::Custom(urls) => self.runtime.account_sync.custom_relay_hint_for(urls),
            _ => CustomRelayHint::default(),
        };
        self.runtime
            .runtime_handle
            .block_on(
                self.runtime
                    .endpoint
                    .apply_relay_policy_with_hint(saved.relay_policy.clone(), relay_hint),
            )
            .map_err(|err| err.to_string())?;
        self.runtime
            .account_sync
            .update_base_policy_and_name(saved.access_policy.clone(), saved.device_name.clone())?;
        self.runtime
            .prefs
            .apply_auto_start(saved.launch_on_startup)?;
        if let Some(mdns) = &self.runtime.lan_discovery {
            let mdns_res = if saved.enable_lan_discovery {
                self.runtime
                    .runtime_handle
                    .block_on(mdns.start_advertising(&saved.device_name, current_device_os()))
            } else {
                self.runtime
                    .runtime_handle
                    .block_on(mdns.stop_advertising())
            };
            if let Err(err) = mdns_res {
                warn!("更新局域网 mDNS 广播状态失败：{err}");
            }
        }
        self.runtime.update_cached_settings(saved.clone());
        self.runtime
            .notify_theme_changed(saved.theme, saved.reduce_motion);
        Ok(saved)
    }

    fn open_session(&self, request: SessionLaunchRequest) -> Result<(), String> {
        self.runtime
            .launch_viewer_session(request)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    fn wake_device(&self, device_id: DeviceId) -> Result<(), String> {
        self.runtime
            .runtime_handle
            .block_on(self.runtime.directory.wake_device(device_id))
            .map_err(|err| err.to_string())
    }

    fn rename_device(&self, device_id: DeviceId, new_name: String) -> Result<Device, String> {
        let updated = self
            .runtime
            .runtime_handle
            .block_on(self.runtime.directory.rename_device(device_id, new_name))
            .map_err(|err| err.to_string())?;
        self.runtime.account_sync.sync_device_patch_best_effort(
            updated.endpoint_id.as_str().to_owned(),
            Some(updated.name.clone()),
            None,
        );
        Ok(updated)
    }

    fn toggle_favorite(&self, device_id: DeviceId) -> Result<Device, String> {
        let current = self
            .runtime
            .runtime_handle
            .block_on(self.runtime.device_repo.get_device(device_id))
            .map_err(|err| err.to_string())?
            .ok_or_else(|| "未找到目标设备".to_owned())?;
        let updated = self
            .runtime
            .runtime_handle
            .block_on(
                self.runtime
                    .directory
                    .set_favorite(device_id, !current.favorite),
            )
            .map_err(|err| err.to_string())?;
        self.runtime.account_sync.sync_device_patch_best_effort(
            updated.endpoint_id.as_str().to_owned(),
            None,
            Some(updated.favorite),
        );
        Ok(updated)
    }

    fn remove_device(&self, device_id: DeviceId) -> Result<(), String> {
        let target_ep = self.device_endpoint_str(device_id);
        self.runtime
            .runtime_handle
            .block_on(self.runtime.directory.delete_device(device_id))
            .map(|_| ())
            .map_err(|err| err.to_string())?;
        if !target_ep.is_empty() {
            self.runtime
                .account_sync
                .sync_device_delete_best_effort(target_ep);
        }
        Ok(())
    }

    fn upsert_preset(
        &self,
        device_id: DeviceId,
        preset: QuickLaunchPreset,
    ) -> Result<Device, String> {
        self.runtime
            .runtime_handle
            .block_on(
                self.runtime
                    .directory
                    .upsert_quick_launch_preset(device_id, preset),
            )
            .map_err(|err| err.to_string())
    }

    fn send_power_action(
        &self,
        device_id: DeviceId,
        action: RemotePowerAction,
    ) -> Result<(), String> {
        let target_ep = self.device_endpoint_str(device_id);
        let session = self
            .runtime
            .find_viewer_session_by_endpoint(&target_ep)
            .ok_or_else(|| "请先建立该设备的远程桌面会话再执行电源指令".to_owned())?;
        if session.snapshot().access_mode == AccessMode::ViewOnly {
            return Err("当前为观看模式，禁止执行远端电源指令".to_owned());
        }
        let transport = session
            .active_transport()
            .ok_or_else(|| "当前会话尚未连接".to_owned())?;
        self.runtime.runtime_handle.spawn(async move {
            if let Err(err) = transport
                .send_control(&ControlMessage::PowerAction(action))
                .await
            {
                warn!("异步下发远端电源指令失败：{err}");
            }
        });
        Ok(())
    }

    fn open_terminal(&self, _device_id: DeviceId) -> Result<(), String> {
        Err(
            "当前桌面版未内置交互式终端窗口，可使用「端口映射」通过 Plane 3 转发 SSH 22 端口"
                .to_owned(),
        )
    }

    fn open_port_forward(&self, device_id: DeviceId) -> Result<(), String> {
        let target_ep = self.device_endpoint_str(device_id);
        let session = self
            .runtime
            .find_viewer_session_by_endpoint(&target_ep)
            .ok_or_else(|| "请先建立该设备的远程桌面会话再激活 Plane 3 TCP 端口映射".to_owned())?;
        let transport = session
            .active_transport()
            .ok_or_else(|| "当前会话尚未连接".to_owned())?;
        let rules: Vec<_> = self
            .runtime
            .port_forward
            .list_rules()
            .into_iter()
            .filter(|rule| rule.enabled)
            .collect();
        if rules.is_empty() {
            return Err("当前暂无已启用的端口映射规则，请先添加映射规则后再激活隧道".to_owned());
        }
        let mut started = 0usize;
        for rule in rules {
            self.runtime
                .runtime_handle
                .block_on(
                    self.runtime
                        .port_forward_runtime
                        .start_tcp_forward(rule, Arc::clone(&transport)),
                )
                .map_err(|err| err.to_string())?;
            started += 1;
        }
        if started > 0 {
            Ok(())
        } else {
            Err("未能启动任何端口映射监听".to_owned())
        }
    }

    fn start_file_upload(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
    ) -> Result<Vec<TransferProgressItem>, String> {
        if local_paths.is_empty() {
            return Err("请先选择或拖拽待上传的本地文件".to_owned());
        }
        let target_ep = self.device_endpoint_str(device_id);
        let session = self
            .runtime
            .find_viewer_session_by_endpoint(&target_ep)
            .ok_or_else(|| "请先连接该设备再发起文件传输".to_owned())?;
        let transport = session
            .active_transport()
            .ok_or_else(|| "当前会话尚未连接".to_owned())?;
        self.runtime.transfer_manager.spawn_uploads(
            &self.runtime.runtime_handle,
            transport,
            Some(device_id),
            target_ep,
            local_paths,
        );
        Ok(self.transfers())
    }

    fn cancel_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        self.runtime.transfer_manager.cancel_transfer(transfer_id)
    }

    fn retry_transfer(&self, transfer_id: TransferId) -> Result<TransferProgressItem, String> {
        let (device_id, endpoint_id, local_path) =
            self.runtime.transfer_manager.retry_target(transfer_id)?;
        let session = self
            .runtime
            .find_viewer_session_by_endpoint(&endpoint_id)
            .ok_or_else(|| "原目标设备当前未连接，请先重连会话后再重试传输".to_owned())?;
        let transport = session
            .active_transport()
            .ok_or_else(|| "当前会话尚未建立活跃传输连接".to_owned())?;
        self.runtime.transfer_manager.spawn_uploads(
            &self.runtime.runtime_handle,
            transport,
            device_id,
            endpoint_id,
            vec![local_path],
        );
        self.transfers()
            .into_iter()
            .last()
            .ok_or_else(|| "已重新提交上传任务".to_owned())
    }

    fn active_session_count(&self, device_id: &DeviceId) -> usize {
        let target_ep = self.device_endpoint_str(*device_id);
        self.runtime
            .active_sessions_for_device(*device_id, &target_ep)
            .len()
    }

    fn focus_device_session(&self, device_id: &DeviceId) -> Result<(), String> {
        let target_ep = self.device_endpoint_str(*device_id);
        let session = self
            .runtime
            .active_sessions_for_device(*device_id, &target_ep)
            .into_iter()
            .last()
            .ok_or_else(|| "当前未找到该设备的活跃远控窗口".to_owned())?;
        let _ = self
            .runtime
            .window_command_sender()
            .send(WindowCommand::FocusSessionWindow {
                session_id: session.session_id(),
            });
        Ok(())
    }

    fn disconnect_device_sessions(&self, device_id: &DeviceId) -> Result<(), String> {
        let target_ep = self.device_endpoint_str(*device_id);
        let sessions = self
            .runtime
            .active_sessions_for_device(*device_id, &target_ep);
        if sessions.is_empty() {
            return Err("当前无活跃远控会话可断开".to_owned());
        }
        let tx = self.runtime.window_command_sender();
        for session in sessions {
            let sid = session.session_id();
            self.runtime.remove_viewer_session(sid);
            let _ = tx.send(WindowCommand::CloseSessionWindow { session_id: sid });
            self.runtime.runtime_handle.spawn(async move {
                let _ = session
                    .disconnect_and_stop(
                        "用户从主控制台断开全部远控会话",
                        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
                    )
                    .await;
            });
        }
        Ok(())
    }

    fn recent_assist_targets(&self) -> Vec<String> {
        self.runtime.prefs.recent_assist_targets()
    }

    fn save_recent_assist_targets(&self, targets: Vec<String>) -> Result<(), String> {
        self.runtime.prefs.save_recent_assist_targets(targets)
    }

    fn account_snapshot(&self) -> AccountSessionSnapshot {
        self.runtime.account_sync.snapshot()
    }

    fn login_account(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let url = server_url.to_owned();
        let user = username.to_owned();
        let pass = password.to_owned();
        self.runtime
            .runtime_handle
            .block_on(
                self.runtime
                    .runtime_handle
                    .spawn(async move { sync.login(&url, &user, &pass).await }),
            )
            .map_err(|err| format!("执行账号登录任务异常：{err}"))?
    }

    fn register_account(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let url = server_url.to_owned();
        let user = username.to_owned();
        let pass = password.to_owned();
        self.runtime
            .runtime_handle
            .block_on(
                self.runtime
                    .runtime_handle
                    .spawn(async move { sync.register(&url, &user, &pass).await }),
            )
            .map_err(|err| format!("执行账号注册任务异常：{err}"))?
    }

    fn logout_account(&self) -> Result<(), String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        self.runtime
            .runtime_handle
            .block_on(
                self.runtime
                    .runtime_handle
                    .spawn(async move { sync.logout().await }),
            )
            .map_err(|err| format!("执行退出登录任务异常：{err}"))?
    }

    fn sync_account_devices(&self) -> Result<usize, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        self.runtime
            .runtime_handle
            .block_on(
                self.runtime
                    .runtime_handle
                    .spawn(async move { sync.sync_devices().await }),
            )
            .map_err(|err| format!("执行设备同步任务异常：{err}"))?
    }

    fn test_server_connection(&self, server_url: &str) -> Result<ServerProbeResult, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let url = server_url.to_owned();
        self.runtime
            .runtime_handle
            .block_on(
                self.runtime
                    .runtime_handle
                    .spawn(async move { sync.test_server_connection(&url).await }),
            )
            .map_err(|err| format!("执行服务器连通性探测任务异常：{err}"))?
    }

    fn ui_preferences(&self) -> UiExtraPreferences {
        self.runtime.prefs.ui_preferences()
    }

    fn save_ui_preferences(&self, prefs: UiExtraPreferences) -> Result<(), String> {
        self.runtime.prefs.save_ui_preferences(prefs.clone())?;
        self.runtime
            .host_orchestrator
            .set_assist_auth_mode(map_ui_assist_auth_mode(prefs.assist_auth_mode));
        self.runtime
            .set_allow_file_transfer(prefs.allow_assist_file_transfer);
        self.runtime
            .account_sync
            .set_allow_same_account_control(prefs.allow_same_account_control)?;
        Ok(())
    }

    fn set_unattended_password(&self, password: &str) -> Result<(), String> {
        let trimmed = password.trim();
        if trimmed.is_empty() {
            self.runtime
                .runtime_handle
                .block_on(async {
                    self.runtime.password_store.clear_password().await?;
                    self.runtime
                        .vault
                        .delete_secret(crate::runtime::UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
                        .await
                })
                .map_err(|err| err.to_string())?;
            self.runtime.host_orchestrator.set_unattended_secret(None);
            return Ok(());
        }
        if trimmed.chars().count() < 6 {
            return Err("无人值守访问密码长度至少需要 6 位".to_owned());
        }
        let secret = zeroize::Zeroizing::new(trimmed.as_bytes().to_vec());
        self.runtime
            .runtime_handle
            .block_on(async {
                self.runtime.password_store.set_password(trimmed).await?;
                self.runtime
                    .vault
                    .store_secret(
                        crate::runtime::UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
                        secret.as_slice(),
                    )
                    .await
            })
            .map_err(|err| err.to_string())?;
        self.runtime
            .host_orchestrator
            .set_unattended_secret(Some(secret.to_vec()));
        if !self.runtime.prefs.has_explicit_ui_preferences() {
            self.runtime
                .host_orchestrator
                .set_assist_auth_mode(nndesk_application::AssistAuthMode::Both);
        }
        Ok(())
    }

    fn port_forward_rules(&self) -> Vec<PortForwardRuleView> {
        let bound_addrs = self
            .runtime
            .runtime_handle
            .block_on(self.runtime.port_forward_runtime.snapshot_bound_addrs());
        self.runtime
            .port_forward
            .list_rules()
            .into_iter()
            .map(|rule| {
                let active_local_addr = bound_addrs.get(&rule.id).map(ToString::to_string);
                PortForwardRuleView {
                    rule,
                    active_local_addr,
                }
            })
            .collect()
    }

    fn add_port_forward_rule(
        &self,
        device_id: DeviceId,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        let target_host = {
            let trimmed = remote_host.trim();
            if trimmed.is_empty() {
                "127.0.0.1".to_owned()
            } else {
                trimmed.to_owned()
            }
        };
        let target_ep = self.device_endpoint_str(device_id);
        let active_transport = self
            .runtime
            .active_sessions_for_device(device_id, &target_ep)
            .into_iter()
            .find_map(|s| s.active_transport());

        let rule = PortMappingRule {
            id: Uuid::new_v4(),
            name: format!("TCP {local_port}->{remote_port}"),
            protocol: PortProtocol::Tcp,
            direction: PortForwardDirection::LocalToRemote,
            bind_host: "127.0.0.1".to_owned(),
            bind_port: local_port,
            target_host,
            target_port: remote_port,
            enabled: active_transport.is_some(),
        };
        self.runtime
            .port_forward
            .upsert_rule(rule.clone())
            .map_err(|err| err.to_string())?;

        if let Some(transport) = active_transport {
            match self.runtime.runtime_handle.block_on(
                self.runtime
                    .port_forward_runtime
                    .start_tcp_forward(rule.clone(), transport),
            ) {
                Ok(addr) => {
                    self.runtime
                        .prefs
                        .upsert_port_forward_rule(Some(device_id), rule.clone())?;
                    Ok(PortForwardRuleView {
                        rule,
                        active_local_addr: Some(addr.to_string()),
                    })
                }
                Err(err) => {
                    self.runtime.port_forward.remove_rule(rule.id);
                    Err(err.to_string())
                }
            }
        } else {
            self.runtime
                .prefs
                .upsert_port_forward_rule(Some(device_id), rule.clone())?;
            Ok(PortForwardRuleView {
                rule,
                active_local_addr: None,
            })
        }
    }

    fn toggle_port_forward_rule(
        &self,
        device_id: DeviceId,
        rule_id: Uuid,
        enabled: bool,
    ) -> Result<PortForwardRuleView, String> {
        let existing = self
            .runtime
            .port_forward
            .list_rules()
            .into_iter()
            .find(|r| r.id == rule_id)
            .ok_or_else(|| "未找到指定的端口映射规则".to_owned())?;

        if enabled {
            let target_ep = self.device_endpoint_str(device_id);
            let transport = self
                .runtime
                .active_sessions_for_device(device_id, &target_ep)
                .into_iter()
                .find_map(|s| s.active_transport())
                .ok_or_else(|| "请先建立该设备的远程桌面会话再启用端口映射隧道".to_owned())?;
            let next_rule = PortMappingRule {
                enabled: true,
                ..existing.clone()
            };
            self.runtime
                .port_forward
                .upsert_rule(next_rule.clone())
                .map_err(|err| err.to_string())?;
            match self.runtime.runtime_handle.block_on(
                self.runtime
                    .port_forward_runtime
                    .start_tcp_forward(next_rule.clone(), transport),
            ) {
                Ok(addr) => {
                    self.runtime
                        .prefs
                        .upsert_port_forward_rule(Some(device_id), next_rule.clone())?;
                    Ok(PortForwardRuleView {
                        rule: next_rule,
                        active_local_addr: Some(addr.to_string()),
                    })
                }
                Err(err) => {
                    let _ = self.runtime.port_forward.upsert_rule(existing);
                    Err(err.to_string())
                }
            }
        } else {
            let _ = self
                .runtime
                .runtime_handle
                .block_on(self.runtime.port_forward_runtime.stop_tcp_forward(rule_id));
            let next_rule = PortMappingRule {
                enabled: false,
                ..existing
            };
            self.runtime
                .port_forward
                .upsert_rule(next_rule.clone())
                .map_err(|err| err.to_string())?;
            self.runtime
                .prefs
                .upsert_port_forward_rule(Some(device_id), next_rule.clone())?;
            Ok(PortForwardRuleView {
                rule: next_rule,
                active_local_addr: None,
            })
        }
    }

    fn remove_port_forward_rule(&self, rule_id: Uuid) -> Result<(), String> {
        let _ = self
            .runtime
            .runtime_handle
            .block_on(self.runtime.port_forward_runtime.stop_tcp_forward(rule_id));
        if self.runtime.port_forward.remove_rule(rule_id) {
            self.runtime.prefs.remove_port_forward_rule(rule_id)?;
            Ok(())
        } else {
            Err("未找到指定的端口映射规则".to_owned())
        }
    }

    fn apply_custom_relay(&self, relay_url: &str) -> Result<AppSettings, String> {
        let trimmed = relay_url.trim().trim_end_matches('/');
        let policy = RelayPolicy::Custom(vec![trimmed.to_owned()]);
        validate_relay_policy(&policy).map_err(|err| err.to_string())?;

        let current = self
            .runtime
            .runtime_handle
            .block_on(self.runtime.settings_store.load())
            .map_err(|err| err.to_string())?;
        let mut next = current.clone();
        next.relay_policy = policy.clone();
        let saved = self
            .runtime
            .runtime_handle
            .block_on(
                self.runtime
                    .settings_store
                    .save_if_revision_matches(&next, current.revision),
            )
            .map_err(|err| err.to_string())?;

        let urls = vec![trimmed.to_owned()];
        let hint = self.runtime.account_sync.custom_relay_hint_for(&urls);
        self.runtime
            .runtime_handle
            .block_on(
                self.runtime
                    .endpoint
                    .apply_relay_policy_with_hint(saved.relay_policy.clone(), hint),
            )
            .map_err(|err| err.to_string())?;
        self.runtime.update_cached_settings(saved.clone());
        Ok(saved)
    }

    fn platform_permission_state(&self) -> PlatformPermissionState {
        self.runtime.permission_checker.check_permissions()
    }

    fn open_permission_settings(&self, permission: &str) -> Result<(), String> {
        self.runtime
            .permission_checker
            .open_permission_settings(permission)
            .map_err(|err| err.to_string())
    }
}
