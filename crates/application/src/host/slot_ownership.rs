//! 被控端交互会话准入归属校验、物理拓扑快照自愈、同对端重连无损交接与末会话虚拟屏生命周期结算。
//!
//! 根因设计说明：
//! 1. **宿主机单一权威**：虚拟显示器不再归属单个会话；同对端重连顶替或存在其他活跃桌面会话时绝不误拆宿主机虚拟屏；
//! 2. **末会话退出策略**：仅当最后一条桌面视频会话退出时，才按 `force_restore` 与 `keep_virtual_displays_on_disconnect`
//!    统一交由 `VirtualDisplayPort` 执行回收或晋升常驻；
//! 3. **严格单向锁序**：凡同时涉及虚拟屏端口操作与编排器状态更新时，统一遵循 `virtual_display_op_lock -> state` 单向锁序，
//!    且绝不跨 `.await` 持有同步互斥锁。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_domain::{EndpointIdentity, SessionId, VirtualDisplayLifetime};
use nndesk_protocol::DisplayDescriptor;

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    host::host_orchestrator::{
        ActiveHostSession, HostInternalState, HostSessionOrchestrator, HostSessionRecord,
    },
    ports::media::VirtualDisplayPort,
};

/// 顶替旧会话时关闭可能已黑洞化的旧 QUIC 连接的最大等待预算，防止拖慢新连接握手。
const SUPERSEDED_TRANSPORT_CLOSE_BUDGET: Duration = Duration::from_millis(200);

/// 从显示器列表中提取全部非虚拟物理显示器，并确保非空时至少有一块标记为主屏供恢复兜底。
pub(crate) fn extract_physical_displays(displays: &[DisplayDescriptor]) -> Vec<DisplayDescriptor> {
    let mut physical: Vec<DisplayDescriptor> =
        displays.iter().filter(|d| !d.is_virtual).cloned().collect();
    if !physical.is_empty() && !physical.iter().any(|d| d.is_primary) {
        physical[0].is_primary = true;
    }
    physical
}

/// 保证非空显示器列表至少存在一块主屏（优先选取物理显示器）。
pub(crate) fn ensure_primary_display(displays: &mut [DisplayDescriptor]) {
    if !displays.is_empty() && !displays.iter().any(|d| d.is_primary) {
        if let Some(first_phys) = displays.iter_mut().find(|d| !d.is_virtual) {
            first_phys.is_primary = true;
        } else {
            displays[0].is_primary = true;
        }
    }
}

/// 按生命周期规则从缓存拓扑中清理已回收虚拟屏（`include_resident == false` 时保留 `Resident` 与 `External`），
/// 返回被移除的 `display_id` 列表。
pub(crate) fn purge_virtual_displays_by_lifetime(
    current_displays: &mut Vec<DisplayDescriptor>,
    last_physical: &[DisplayDescriptor],
    include_resident: bool,
) -> Vec<u16> {
    let mut removed_ids = Vec::new();
    current_displays.retain(|display| {
        if !display.is_virtual {
            return true;
        }
        if display.virtual_lifetime == Some(VirtualDisplayLifetime::External) {
            return true;
        }
        if !include_resident && display.virtual_lifetime == Some(VirtualDisplayLifetime::Resident) {
            return true;
        }
        removed_ids.push(display.id);
        false
    });
    if current_displays.is_empty() && !last_physical.is_empty() {
        *current_displays = last_physical.to_vec();
    } else {
        ensure_primary_display(current_displays);
    }
    removed_ids
}

/// 在末会话断开保留晋升成功后，同步将缓存拓扑中的会话临时屏更新为 `Resident` 并清理隐私独占屏。
fn promote_cached_displays_to_resident(
    current_displays: &mut Vec<DisplayDescriptor>,
    last_physical: &[DisplayDescriptor],
    port: &dyn VirtualDisplayPort,
) {
    current_displays.retain(|display| {
        !(display.is_virtual
            && display.virtual_lifetime == Some(VirtualDisplayLifetime::PrivacyOverlay))
    });
    for display in current_displays.iter_mut() {
        if display.is_virtual
            && matches!(
                display.virtual_lifetime,
                None | Some(VirtualDisplayLifetime::SessionEphemeral)
            )
        {
            display.virtual_lifetime = Some(VirtualDisplayLifetime::Resident);
        }
    }
    port.annotate_displays(current_displays);
    if current_displays.is_empty() && !last_physical.is_empty() {
        *current_displays = last_physical.to_vec();
    } else {
        ensure_primary_display(current_displays);
    }
}

impl HostSessionOrchestrator {
    /// 先锁虚拟屏操作锁再摘除会话；仅当最后一条桌面视频会话退出时，才按策略回收或晋升虚拟屏。
    ///
    /// 设计约束：
    /// - 仍有其他活跃桌面视频会话在线时，绝不拆毁宿主机共享虚拟显示器；
    /// - 免视频工具或 `StandaloneApp` 会话退出时，绝不触碰桌面虚拟显示器；
    /// - `force_restore == true`（宿主主动踢出/撤权）即使开启断开保留也强制回收临时/隐私虚拟屏。
    pub(crate) fn remove_session_and_restore(
        &self,
        session_id: SessionId,
        force_restore: bool,
    ) -> Option<(ActiveHostSession, Result<(), AppError>)> {
        let _vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .expect("virtual display op mutex poisoned");

        #[derive(Clone, Copy)]
        enum LastSessionAction {
            None,
            Reclaim,
            Promote,
        }

        let (session, action) = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let session = guard.remove_session(session_id)?;
            let has_other_desktop_video = guard
                .sessions
                .values()
                .any(|other| other.record.is_desktop_video_session());
            let action = if !session.record.is_desktop_video_session() || has_other_desktop_video {
                LastSessionAction::None
            } else if force_restore || !guard.keep_virtual_displays_on_disconnect {
                LastSessionAction::Reclaim
            } else {
                LastSessionAction::Promote
            };
            (session, action)
        };

        let result = match (action, self.virtual_display_port.as_deref()) {
            (LastSessionAction::None, _) | (_, None) => Ok(()),
            (LastSessionAction::Reclaim, Some(port)) => {
                let res = port.reclaim_ephemeral_and_privacy();
                if res.is_ok() {
                    let mut guard = self.state.lock().expect("host state mutex poisoned");
                    guard.pending_virtual_displays.retain(|_, (_, lt)| {
                        matches!(
                            lt,
                            VirtualDisplayLifetime::Resident | VirtualDisplayLifetime::External
                        )
                    });
                    let last_physical = guard.last_physical_displays.clone();
                    let removed = purge_virtual_displays_by_lifetime(
                        &mut guard.config.displays,
                        &last_physical,
                        false,
                    );
                    if !removed.is_empty() {
                        guard.bump_topology_generation();
                    }
                }
                res
            }
            (LastSessionAction::Promote, Some(port)) => {
                let res = port.promote_ephemeral_to_resident().map(|_| ());
                if res.is_ok() {
                    let mut guard = self.state.lock().expect("host state mutex poisoned");
                    guard
                        .pending_virtual_displays
                        .retain(|_, (_, lt)| *lt != VirtualDisplayLifetime::PrivacyOverlay);
                    for (_, lt) in guard.pending_virtual_displays.values_mut() {
                        if *lt == VirtualDisplayLifetime::SessionEphemeral {
                            *lt = VirtualDisplayLifetime::Resident;
                        }
                    }
                    let last_physical = guard.last_physical_displays.clone();
                    promote_cached_displays_to_resident(
                        &mut guard.config.displays,
                        &last_physical,
                        port,
                    );
                    guard.bump_topology_generation();
                }
                res
            }
        };
        Some((session, result))
    }

    /// 当「断开后保留虚拟屏」开关被关闭且当前无活跃桌面视频会话时，立即清理残留的临时/隐私虚拟屏（保留常驻屏）。
    pub(crate) fn reclaim_if_no_active_desktop_video(&self) {
        let _vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .expect("virtual display op mutex poisoned");
        let should_reclaim = {
            let guard = self.state.lock().expect("host state mutex poisoned");
            !guard.keep_virtual_displays_on_disconnect
                && !guard
                    .sessions
                    .values()
                    .any(|s| s.record.is_desktop_video_session())
        };
        if !should_reclaim {
            return;
        }
        if let Some(port) = self.virtual_display_port.as_deref() {
            match port.reclaim_ephemeral_and_privacy() {
                Ok(()) => {
                    let mut guard = self.state.lock().expect("host state mutex poisoned");
                    guard.pending_virtual_displays.retain(|_, (_, lt)| {
                        matches!(
                            lt,
                            VirtualDisplayLifetime::Resident | VirtualDisplayLifetime::External
                        )
                    });
                    let last_physical = guard.last_physical_displays.clone();
                    let removed = purge_virtual_displays_by_lifetime(
                        &mut guard.config.displays,
                        &last_physical,
                        false,
                    );
                    if !removed.is_empty() {
                        guard.bump_topology_generation();
                    }
                }
                Err(err) => {
                    eprintln!("关闭断开保留后回收临时虚拟屏失败：{err}");
                }
            }
        }
    }

    /// 单应用独占交互桌面；不同对端的桌面视频会话可并存，同对端携带更高代次 `SessionReconnectClaim` 时允许无损顶替。
    pub(crate) fn check_slot_owner(
        &self,
        peer_id: &EndpointIdentity,
        purpose: crate::ports::transport::ConnectionPurpose,
        claim: Option<(uuid::Uuid, u64)>,
    ) -> Result<Option<SessionId>, AppError> {
        let guard = self.state.lock().expect("host state mutex poisoned");
        if purpose == crate::ports::transport::ConnectionPurpose::StandaloneApp
            && let Some((id, _)) = claim
            && guard
                .revoked_app_claims
                .iter()
                .any(|(peer, revoked)| peer == peer_id && *revoked == id)
        {
            return Err(AppError::PermissionDenied(
                "单应用会话已由被控端撤权".into(),
            ));
        }
        let mut replaced = None;
        for owner in guard
            .sessions
            .values()
            .map(|entry| &entry.record)
            .filter(|record| record.owns_interactive_slot())
        {
            if owner.peer_endpoint != *peer_id
                && owner.is_desktop_video_session()
                && owner.connection_purpose == purpose
                && claim.is_none_or(|(id, _)| id != owner.logical_session_id)
            {
                continue;
            }
            if owner.peer_endpoint == *peer_id
                && owner.connection_purpose == purpose
                && claim.is_some_and(|(id, generation)| {
                    id == owner.logical_session_id && generation > owner.session_generation
                })
            {
                replaced = Some(owner.session_id);
                continue;
            }
            return Err(AppError::Conflict(format!(
                "SessionConflict {{ active_kind: {:?} }}",
                owner.connection_purpose
            )));
        }
        Ok(replaced)
    }

    /// 原子提交新会话准入并摘除被顶替的旧会话；重连交接期间绝不销毁宿主机现有虚拟显示器。
    pub(crate) fn commit_admission(
        &self,
        replaced: Option<SessionId>,
        incoming: ActiveHostSession,
    ) -> Result<(HostSessionRecord, Option<ActiveHostSession>), AppError> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let stale = replaced.and_then(|id| guard.remove_session(id));
        let record = incoming.record.clone();
        guard.sessions.insert(record.session_id, incoming);
        Ok((record, stale))
    }

    /// 仅关闭已经原子摘出的精确旧连接，黑洞网络不得无限拖住新连接。
    pub(crate) async fn retire_superseded(stale: ActiveHostSession, deadline: ShutdownDeadline) {
        let close_until = deadline
            .as_instant()
            .min(Instant::now() + SUPERSEDED_TRANSPORT_CLOSE_BUDGET);
        let _ = tokio::time::timeout(
            SUPERSEDED_TRANSPORT_CLOSE_BUDGET,
            stale
                .transport
                .close("superseded by authenticated reconnect", close_until),
        )
        .await;
    }
}

impl HostInternalState {
    /// 返回准入协商时使用的宿主机当前权威显示器拓扑快照。
    pub(crate) fn displays_for_admission(&self) -> Vec<DisplayDescriptor> {
        self.config.displays.clone()
    }
}
