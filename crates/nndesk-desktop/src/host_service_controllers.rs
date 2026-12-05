//! 被控端入站远控会话快照投影与单/全量主动踢出实现（`host_service` 子模块）：
//! - `incoming_controller_snapshots` 0ms 只读读取 `HostSessionOrchestrator::active_sessions()`，按接入时间升序排列并计算实时连接秒数；
//! - `disconnect_incoming_session` / `disconnect_all_incoming_sessions` 先尽力向对端发送 `ControlMessage::SessionClosing`，再断开编排器会话并回收采集编码泵与防休眠句柄。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, ControlMessage, ShutdownDeadline, clean_peer_display_name,
    ports::transport::PeerTransport,
};
use nndesk_domain::SessionId;
use nndesk_transport::IrohPeerTransport;
use nndesk_ui::IncomingControllerSession;

use super::HostRuntimeService;

impl HostRuntimeService {
    /// 触发入站远控会话状态变更钩子（驱动桌面置顶胶囊窗显隐与主控制台「本机被控中」切换）。
    pub(super) fn notify_sessions_changed(&self) {
        if let Some(ref cb) = self.deps.on_sessions_changed {
            cb();
        }
    }

    /// 读取当前所有活跃入站远控/观看会话只读快照（按 `accepted_at` 升序排列）。
    pub fn incoming_controller_snapshots(&self) -> Vec<IncomingControllerSession> {
        let now = Utc::now();
        let mut records = self.deps.orchestrator.active_sessions();
        records.sort_by_key(|rec| rec.accepted_at);
        records
            .into_iter()
            .map(|record| {
                let connected_secs = now
                    .signed_duration_since(record.accepted_at)
                    .num_seconds()
                    .max(0) as u64;
                IncomingControllerSession {
                    session_id: record.session_id,
                    peer_endpoint: record.peer_endpoint.clone(),
                    client_name: clean_peer_display_name(
                        &record.client_name,
                        &record.peer_endpoint,
                    ),
                    client_os: record.client_os,
                    access_mode: record.granted_mode,
                    same_account: record.auth_method == AuthMethod::TrustedPeerKey,
                    connected_secs,
                }
            })
            .collect()
    }

    /// 主动断开单个正在远控本机的入站会话，停掉其采集编码管线并按需释放防休眠。
    pub async fn disconnect_incoming_session(
        &self,
        session_id: SessionId,
        reason: &str,
    ) -> Result<bool, AppError> {
        let peer_opt: Option<Arc<IrohPeerTransport>> = {
            let guard = self.active_sessions.lock().await;
            guard.get(&session_id).map(|s| Arc::clone(s.peer()))
        };
        if let Some(peer) = peer_opt {
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                peer.send_control(&ControlMessage::SessionClosing {
                    reason: reason.to_owned(),
                }),
            )
            .await;
        }
        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(3));
        let orch_removed = self
            .deps
            .orchestrator
            .disconnect_session(session_id, reason, deadline)
            .await?;
        let pump_removed = self.reclaim_session(session_id).await;
        if orch_removed && !pump_removed {
            self.notify_sessions_changed();
        }
        Ok(orch_removed || pump_removed)
    }

    /// 主动断开全部正在远控本机的入站会话，返回成功踢出的会话数量。
    pub async fn disconnect_all_incoming_sessions(&self, reason: &str) -> Result<usize, AppError> {
        let ids: Vec<SessionId> = self
            .deps
            .orchestrator
            .active_sessions()
            .into_iter()
            .map(|r| r.session_id)
            .collect();
        let mut count = 0usize;
        for sid in ids {
            if self.disconnect_incoming_session(sid, reason).await? {
                count += 1;
            }
        }
        Ok(count)
    }
}
