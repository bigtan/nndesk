//! 桌面内嵌被控端无头主机自动虚拟主屏与 15 秒延迟回收协同控制器（`host_service` 子模块）。
//!
//! 设计原因与约束：
//! - 严禁在未鉴权探测阶段挂载虚拟屏：仅在 `HostSessionOrchestrator::handle_incoming_peer` 鉴权通过后的视频会话
//!   且宿主无任何活跃物理/虚拟显示器时调用 `SystemVirtualDisplayPort::acquire_headless_session`；
//! - 末个持有无头虚拟屏引用的会话断开或启动失败时，仅释放引用并按 `HEADLESS_RECLAIM_GRACE`（15s）启动延迟回收；
//! - 宽限期满后再次原子读取当前活跃会话数并调用 `reclaim_headless_if_idle(epoch, active_now)`，避免断线重连闪断误拆屏。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, HostSessionOrchestrator,
    ports::{media::DisplayInfo, transport::PeerTransport},
};
use nndesk_domain::SessionId;
use nndesk_infrastructure::{HEADLESS_RECLAIM_GRACE, SystemVirtualDisplayPort};
use nndesk_media::CaptureFactory;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::shared_peer::display_infos_to_descriptors;

const HEADLESS_DISPLAY_POLL_STEP: Duration = Duration::from_millis(100);
const HEADLESS_DISPLAY_POLL_ATTEMPTS: usize = 15;

/// 管理无头自动虚拟主屏在认证会话生命周期内的按需挂载与 15 秒宽限延迟回收。
pub struct HeadlessDisplayCoordinator {
    port: StdMutex<Option<Arc<SystemVirtualDisplayPort>>>,
    held_sessions: StdMutex<HashSet<SessionId>>,
    reclaim_grace: Duration,
}

impl Default for HeadlessDisplayCoordinator {
    /// 构造默认使用 `HEADLESS_RECLAIM_GRACE`（15 秒）宽限期的无头虚拟屏协调器。
    fn default() -> Self {
        Self::new()
    }
}

impl HeadlessDisplayCoordinator {
    /// 构造无头虚拟屏协调器（默认宽限期 `HEADLESS_RECLAIM_GRACE = 15s`）。
    pub fn new() -> Self {
        Self {
            port: StdMutex::new(None),
            held_sessions: StdMutex::new(HashSet::new()),
            reclaim_grace: HEADLESS_RECLAIM_GRACE,
        }
    }

    /// 构造自定义回收宽限期的协调器（供外置集成测试无等待验证延迟回收与重连防抖）。
    pub fn with_reclaim_grace(reclaim_grace: Duration) -> Self {
        Self {
            port: StdMutex::new(None),
            held_sessions: StdMutex::new(HashSet::new()),
            reclaim_grace,
        }
    }

    /// 绑定具象 `SystemVirtualDisplayPort` 实例以启用无头自动插屏与延迟回收。
    pub fn set_port(&self, port: Arc<SystemVirtualDisplayPort>) {
        *self.port.lock().unwrap_or_else(|p| p.into_inner()) = Some(port);
    }

    /// 获取当前绑定的 `SystemVirtualDisplayPort` 副本。
    pub fn port(&self) -> Option<Arc<SystemVirtualDisplayPort>> {
        self.port.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// 仅在入站会话鉴权通过后调用：若本机无活跃显示器则自动申请/复用无头虚拟主屏并登记会话所有权。
    pub async fn ensure_display_after_auth(
        &self,
        session_id: SessionId,
        width: u32,
        height: u32,
        refresh_hz: u16,
        has_active_displays: bool,
    ) -> Result<bool, AppError> {
        if has_active_displays {
            return Ok(false);
        }
        let Some(port) = self.port() else {
            return Ok(false);
        };
        let w = width.clamp(640, 3840);
        let h = height.clamp(480, 2160);
        let hz = refresh_hz.clamp(30, 120);
        let acquired = tokio::task::spawn_blocking(move || port.acquire_headless_session(w, h, hz))
            .await
            .map_err(|err| AppError::Internal(format!("申请无头虚拟主屏任务异常：{err}")))??;
        if acquired.is_some() {
            self.held_sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(session_id);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// 认证会话断开或媒体启动失败时释放其无头虚拟屏引用；末个引用归零后启动 `reclaim_grace` 延迟核验回收。
    pub fn release_session_and_schedule_reclaim<F>(
        &self,
        session_id: SessionId,
        cancel: CancellationToken,
        active_sessions_count: F,
    ) where
        F: Fn() -> usize + Send + Sync + 'static,
    {
        let removed = self
            .held_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&session_id);
        if !removed {
            return;
        }
        let Some(port) = self.port() else {
            return;
        };
        let epoch = match port.release_headless_session() {
            Ok(Some(epoch)) => epoch,
            Ok(None) => return,
            Err(err) => {
                warn!(%session_id, "释放无头自动虚拟屏引用失败：{err}");
                return;
            }
        };
        let grace = self.reclaim_grace;
        debug!(
            %session_id,
            epoch,
            grace_secs = grace.as_secs(),
            "末个无头会话已断开，已调度无头虚拟主屏延迟回收"
        );
        tokio::spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(grace) => {}
            }
            let active_now = active_sessions_count();
            let res = tokio::task::spawn_blocking(move || {
                port.reclaim_headless_if_idle(epoch, active_now)
            })
            .await;
            match res {
                Ok(Ok(true)) => info!(epoch, "无头自动虚拟主屏宽限期满且无活跃会话，已自动回收"),
                Ok(Ok(false)) => {
                    debug!(epoch, active_now, "无头虚拟屏延迟回收被新会话或新代际取消")
                }
                Ok(Err(err)) => warn!(epoch, "无头自动虚拟主屏延迟回收失败：{err}"),
                Err(err) => warn!(epoch, "无头自动虚拟主屏延迟回收阻塞任务异常：{err}"),
            }
        });
    }

    /// 清空全部已登记无头会话引用（整机停机时调用，配合上层 `restore_all` 回收）。
    pub fn clear_all(&self) {
        self.held_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }
}

/// 在无头虚拟主屏刚挂载完成后轮询等待系统枚举出可见显示器，刷新编排器并向主控端推送最新拓扑。
pub(crate) async fn wait_and_publish_headless_displays(
    orchestrator: &HostSessionOrchestrator,
    peer: &dyn PeerTransport,
    fallback_displays: &[DisplayInfo],
) -> Vec<DisplayInfo> {
    let mut latest = Vec::new();
    for step in 0..HEADLESS_DISPLAY_POLL_ATTEMPTS {
        if step > 0 {
            tokio::time::sleep(HEADLESS_DISPLAY_POLL_STEP).await;
        }
        if let Ok(found) = tokio::task::spawn_blocking(CaptureFactory::enumerate_displays).await
            && let Ok(list) = found
            && !list.is_empty()
        {
            latest = list;
            break;
        }
    }
    if latest.is_empty() {
        return fallback_displays.to_vec();
    }
    let descriptors = display_infos_to_descriptors(&latest);
    orchestrator.update_displays(descriptors.clone());
    let _ = tokio::time::timeout(
        Duration::from_secs(1),
        peer.send_control(&ControlMessage::DisplayTopology(descriptors)),
    )
    .await;
    latest
}

/// 仅在入站视频会话鉴权通过后核验是否存在活跃显示器；若为无头主机则自动挂载虚拟主屏并同步拓扑。
pub(super) async fn prepare_headless_display_after_auth(
    coordinator: &HeadlessDisplayCoordinator,
    orchestrator: &HostSessionOrchestrator,
    record: &mut nndesk_application::HostSessionRecord,
    effective_deps: &mut super::HostRuntimeDeps,
    peer: &dyn PeerTransport,
) {
    if !effective_deps.displays.is_empty() {
        return;
    }
    let live_before = tokio::task::spawn_blocking(CaptureFactory::enumerate_displays)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    if !live_before.is_empty() {
        effective_deps.displays = live_before;
        return;
    }
    match coordinator
        .ensure_display_after_auth(
            record.session_id,
            record.negotiated.width,
            record.negotiated.height,
            record.negotiated.target_fps,
            false,
        )
        .await
    {
        Ok(true) => {
            let latest =
                wait_and_publish_headless_displays(orchestrator, peer, &effective_deps.displays)
                    .await;
            if let Some(first) = latest.first() {
                record.negotiated.display_id = first.id;
                effective_deps.displays = latest;
            }
        }
        Ok(false) => {}
        Err(err) => {
            warn!(
                session_id = %record.session_id,
                "无头桌面宿主鉴权后自动挂载虚拟主屏失败：{err}"
            );
        }
    }
}
