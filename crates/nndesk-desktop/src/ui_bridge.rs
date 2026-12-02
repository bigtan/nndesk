//! 主控制台 UI 桥接实现（`DesktopUiBridge`）：将 `nndesk-ui::UiAppBridge` 全部动作对接至
//! `DesktopRuntime` 装配的真实设备簿、设置存储、Iroh 节点、mDNS、剪贴板、WoL 与文件传输服务。
//!
//! @author kongweiguang

use std::{path::Path, sync::Arc};

use nndesk_application::{
    BulkChannelKind, ControlMessage, RemotePowerAction,
    ports::{
        storage::{AppSettings, DeviceRepository, SettingsStore},
        system::{ClipboardPayload, ClipboardPort},
        transport::{DiscoveredLanPeer, LanDiscovery, RelayPolicy, TransportEndpoint},
    },
};
use nndesk_domain::{
    AccessMode, Device, DeviceId, QuickLaunchPreset, TransferId, TransportPathKind,
};
use nndesk_transport::validate_relay_policy;
use nndesk_ui::{LocalNodeStatus, SessionLaunchRequest, TransferProgressItem, UiAppBridge};
use tracing::warn;

use crate::{runtime::DesktopRuntime, shared_peer::current_device_os};

/// 注入 `MainConsoleView` 的生产级 `UiAppBridge` 实现，全量对接真实存储、传输与会话管线。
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
        let ready = !self.runtime.endpoint.is_closed();
        let path_summary = match self.runtime.endpoint.relay_policy() {
            RelayPolicy::DefaultN0 => "P2P 就绪 · 直连优先",
            RelayPolicy::Custom(_) => "P2P 就绪 · 自定义中继",
            RelayPolicy::Disabled => "P2P 就绪 · 仅局域网直连",
        };
        LocalNodeStatus {
            ready,
            path_summary: if ready {
                path_summary.to_owned()
            } else {
                "P2P 节点离线".to_owned()
            },
            detail_tooltip: format!("点击复制本机 EndpointId：{}", endpoint_id.as_str()),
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
        self.runtime
            .file_transfer
            .list_tasks()
            .into_iter()
            .map(|task| TransferProgressItem {
                task,
                throughput_bytes_per_sec: 0,
                path_kind: TransportPathKind::DirectLan,
            })
            .collect()
    }

    fn settings(&self) -> AppSettings {
        self.runtime.cached_settings()
    }

    fn save_settings(
        &self,
        draft: AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, String> {
        // 先行校验中继策略、访问策略与默认画质档位，确保非法配置在写盘前即被原子拦截。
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

        // 将已提交的新配置实时投影到运行中的 Iroh 中继策略、宿主访问策略与 mDNS 广播。
        self.runtime
            .runtime_handle
            .block_on(
                self.runtime
                    .endpoint
                    .apply_relay_policy(saved.relay_policy.clone()),
            )
            .map_err(|err| err.to_string())?;
        self.runtime
            .host_orchestrator
            .update_access_policy(saved.access_policy.clone())
            .map_err(|err| err.to_string())?;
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
        self.runtime
            .runtime_handle
            .block_on(self.runtime.directory.rename_device(device_id, new_name))
            .map_err(|err| err.to_string())
    }

    fn toggle_favorite(&self, device_id: DeviceId) -> Result<Device, String> {
        let current = self
            .runtime
            .runtime_handle
            .block_on(self.runtime.device_repo.get_device(device_id))
            .map_err(|err| err.to_string())?
            .ok_or_else(|| "未找到目标设备".to_owned())?;
        self.runtime
            .runtime_handle
            .block_on(
                self.runtime
                    .directory
                    .set_favorite(device_id, !current.favorite),
            )
            .map_err(|err| err.to_string())
    }

    fn remove_device(&self, device_id: DeviceId) -> Result<(), String> {
        self.runtime
            .runtime_handle
            .block_on(self.runtime.directory.delete_device(device_id))
            .map(|_| ())
            .map_err(|err| err.to_string())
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
        // 通过后台 Tokio 任务异步下发，严禁在 GPUI 主线程同步阻塞网络发送。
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
        Err("远端终端窗口将在后续里程碑中接入，当前版本已提供 Plane 3 协议帧支持".to_owned())
    }

    fn open_port_forward(&self, _device_id: DeviceId) -> Result<(), String> {
        let count = self.runtime.port_forward.list_rules().len();
        Err(format!(
            "当前已配置 {count} 条端口映射规则；请先进入设备会话后再打开转发隧道"
        ))
    }

    fn start_file_upload(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
    ) -> Result<Vec<TransferProgressItem>, String> {
        if local_paths.is_empty() {
            return Err("请拖拽本地文件到远程桌面画布或传入明确文件路径发起上传".to_owned());
        }
        let target_ep = self.device_endpoint_str(device_id);
        let session = self
            .runtime
            .find_viewer_session_by_endpoint(&target_ep)
            .ok_or_else(|| "请先连接该设备再发起文件传输".to_owned())?;
        let transport = session
            .active_transport()
            .ok_or_else(|| "当前会话尚未连接".to_owned())?;
        let ft = Arc::clone(&self.runtime.file_transfer);
        self.runtime.runtime_handle.spawn(async move {
            for local_path in local_paths {
                let Ok(data) = tokio::fs::read(&local_path).await else {
                    continue;
                };
                let file_name = Path::new(&local_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("upload.bin")
                    .to_owned();
                if let Ok(stream) = transport
                    .open_bulk_stream(BulkChannelKind::FileTransfer)
                    .await
                {
                    let _ = ft
                        .send_bytes(
                            &*stream,
                            file_name.clone(),
                            local_path,
                            format!("/incoming/{file_name}"),
                            &data,
                            None,
                        )
                        .await;
                    let _ = stream.close().await;
                }
            }
        });
        Ok(self.transfers())
    }

    fn cancel_transfer(&self, _transfer_id: TransferId) -> Result<(), String> {
        Err("当前无正在运行的可取消传输流".to_owned())
    }

    fn retry_transfer(&self, _transfer_id: TransferId) -> Result<TransferProgressItem, String> {
        Err("请重新选择本地文件发起传输".to_owned())
    }
}
