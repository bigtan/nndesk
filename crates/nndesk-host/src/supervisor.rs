//! Windows Session 0 交互式 Worker 进程监管器：监控控制台会话切换、UAC/锁屏安全桌面与崩溃看门狗。
//!
//! 核心职责：
//! - 周期轮询并支持外部事件唤醒（`SCM SERVICE_CONTROL_SESSIONCHANGE`）；
//! - 检测活跃控制台会话（`WTSGetActiveConsoleSessionId`）切换，自动终止旧会话 Worker 并在新会话派生；
//! - 检测 UAC / 锁屏安全桌面（`DesktopKind::SecureWinlogon`）状态跃迁，按需重建兼容安全桌面的 Worker；
//! - 监控子进程意外退出，立即触发 `virtual_display.restore_all()` 防物理屏黑屏，并按指数退避自动拉起；
//! - 收到停机信号时在 `ShutdownDeadline` 内优雅终止 Worker 并强制执行 `virtual_display.restore_all()`。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nndesk_application::{AppError, ShutdownDeadline, ports::media::VirtualDisplayPort};
use nndesk_infrastructure::{
    ManagedWorkerProcess, SessionSnapshot, SessionSupervisorBackend, WINDOWS_DEFAULT_DESKTOP,
    WINDOWS_WINLOGON_DESKTOP,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Session 0 监管器调优参数。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SupervisorConfig {
    pub poll_interval: Duration,
    pub worker_stop_timeout: Duration,
    pub initial_restart_backoff: Duration,
    pub max_restart_backoff: Duration,
    pub shutdown_budget: Duration,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(500),
            worker_stop_timeout: Duration::from_secs(3),
            initial_restart_backoff: Duration::from_millis(250),
            max_restart_backoff: Duration::from_secs(5),
            shutdown_budget: Duration::from_secs(5),
        }
    }
}

/// Session 0 监管器运行指标快照，便于诊断日志与集成测试精确断言状态跃迁。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SupervisorMetricsSnapshot {
    pub worker_spawns: u64,
    pub crash_restarts: u64,
    pub session_switches: u64,
    pub secure_desktop_transitions: u64,
    pub virtual_display_restores: u64,
}

/// 原子累加指标内部容器。
#[derive(Default)]
struct SupervisorMetrics {
    worker_spawns: AtomicU64,
    crash_restarts: AtomicU64,
    session_switches: AtomicU64,
    secure_desktop_transitions: AtomicU64,
    virtual_display_restores: AtomicU64,
}

impl SupervisorMetrics {
    fn snapshot(&self) -> SupervisorMetricsSnapshot {
        SupervisorMetricsSnapshot {
            worker_spawns: self.worker_spawns.load(Ordering::Relaxed),
            crash_restarts: self.crash_restarts.load(Ordering::Relaxed),
            session_switches: self.session_switches.load(Ordering::Relaxed),
            secure_desktop_transitions: self.secure_desktop_transitions.load(Ordering::Relaxed),
            virtual_display_restores: self.virtual_display_restores.load(Ordering::Relaxed),
        }
    }
}

/// Session 0 守护监管器，负责跨用户会话托管交互式 `--worker` 子进程与虚拟屏看门狗回滚。
pub struct Session0Supervisor {
    backend: Arc<dyn SessionSupervisorBackend>,
    virtual_display: Arc<dyn VirtualDisplayPort>,
    config: SupervisorConfig,
    wake_notify: Arc<Notify>,
    metrics: Arc<SupervisorMetrics>,
}

impl Session0Supervisor {
    /// 构造 Session 0 监管器，注入平台后端、虚拟显示器端口与运行参数。
    pub fn new(
        backend: Arc<dyn SessionSupervisorBackend>,
        virtual_display: Arc<dyn VirtualDisplayPort>,
        config: SupervisorConfig,
    ) -> Self {
        Self {
            backend,
            virtual_display,
            config,
            wake_notify: Arc::new(Notify::new()),
            metrics: Arc::new(SupervisorMetrics::default()),
        }
    }

    /// 返回外部事件唤醒器（供 SCM `SERVICE_CONTROL_SESSIONCHANGE` 立即触发一次会话同步）。
    pub fn wake_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.wake_notify)
    }

    /// 读取当前累计运行指标快照。
    pub fn metrics(&self) -> SupervisorMetricsSnapshot {
        self.metrics.snapshot()
    }

    /// 运行监管主循环直到 `cancel` 触发；退出前严格在 `ShutdownDeadline` 内终止 Worker 并还原物理显示拓扑。
    pub async fn run(&self, cancel: CancellationToken) -> Result<(), AppError> {
        let mut active_worker: Option<Box<dyn ManagedWorkerProcess>> = None;
        let mut last_snapshot: Option<SessionSnapshot> = None;
        let mut current_backoff = self.config.initial_restart_backoff;

        loop {
            if cancel.is_cancelled() {
                break;
            }

            let snapshot = self.backend.query_session();
            let step_wait = self
                .reconcile_once(
                    &snapshot,
                    &mut last_snapshot,
                    &mut active_worker,
                    &mut current_backoff,
                )
                .await;

            // 先启用 Notify 监听再进入 select，避免 SCM 异步会话通知在边界丢失。
            let notified = self.wake_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = &mut notified => {}
                _ = tokio::time::sleep(step_wait) => {}
            }
        }

        // 停机阶段：有界终止活跃 Worker 并强制执行虚拟显示器拓扑还原，绝不让物理屏留黑。
        let deadline = ShutdownDeadline::from_timeout(self.config.shutdown_budget);
        if let Some(mut worker) = active_worker.take() {
            let stop_budget = deadline.remaining().min(self.config.worker_stop_timeout);
            if let Err(err) = worker.terminate(stop_budget) {
                warn!(pid = worker.pid(), "停止交互式 Worker 进程失败：{err}");
            }
        }
        self.restore_virtual_displays_best_effort("服务停止");
        Ok(())
    }

    /// 执行单轮状态对账：处理会话断开、会话切换、安全桌面跃迁、Worker 崩溃重建与健康保活。
    async fn reconcile_once(
        &self,
        snapshot: &SessionSnapshot,
        last_snapshot: &mut Option<SessionSnapshot>,
        active_worker: &mut Option<Box<dyn ManagedWorkerProcess>>,
        current_backoff: &mut Duration,
    ) -> Duration {
        // 1. 记录安全桌面（UAC / 锁屏）跃迁事件。
        let prev_secure = last_snapshot
            .as_ref()
            .is_some_and(|prev| prev.desktop.is_secure() || prev.session_locked);
        let curr_secure = snapshot.desktop.is_secure() || snapshot.session_locked;
        if last_snapshot.is_some() && prev_secure != curr_secure {
            self.metrics
                .secure_desktop_transitions
                .fetch_add(1, Ordering::Relaxed);
            info!(
                session_id = ?snapshot.active_console_session_id,
                desktop = ?snapshot.desktop,
                locked = snapshot.session_locked,
                "检测到 Windows 安全桌面（UAC/锁屏）状态变化"
            );
        }

        let prev_session = last_snapshot
            .as_ref()
            .and_then(|prev| prev.active_console_session_id);
        *last_snapshot = Some(snapshot.clone());

        // 2. 当前无活跃控制台会话时停止旧 Worker 并还原虚拟屏。
        let Some(target_session_id) = snapshot.active_console_session_id else {
            if let Some(mut worker) = active_worker.take() {
                info!(
                    pid = worker.pid(),
                    session_id = worker.session_id(),
                    "活跃控制台会话已断开，回收交互式 Worker"
                );
                let _ = worker.terminate(self.config.worker_stop_timeout);
                self.restore_virtual_displays_best_effort("控制台会话断开");
            }
            return self.config.poll_interval;
        };

        // 3. 若活跃控制台会话 ID 切换，立即销毁旧会话 Worker 并在新会话重建。
        if let Some(worker) = active_worker.as_ref()
            && worker.session_id() != target_session_id
        {
            self.metrics
                .session_switches
                .fetch_add(1, Ordering::Relaxed);
            info!(
                old_session = worker.session_id(),
                new_session = target_session_id,
                "检测到控制台会话切换，重建交互式 Worker"
            );
            if let Some(mut old) = active_worker.take() {
                let _ = old.terminate(self.config.worker_stop_timeout);
            }
            self.restore_virtual_displays_best_effort("控制台会话切换");
            *current_backoff = self.config.initial_restart_backoff;
        } else if prev_session.is_some() && prev_session != Some(target_session_id) {
            self.metrics
                .session_switches
                .fetch_add(1, Ordering::Relaxed);
        }

        // 4. 根据是否处于安全桌面（UAC/锁屏）决定目标桌面；若桌面状态跃迁或目标桌面不匹配则主动重建 Worker。
        let target_desktop = if curr_secure {
            WINDOWS_WINLOGON_DESKTOP
        } else {
            WINDOWS_DEFAULT_DESKTOP
        };
        if let Some(worker) = active_worker.as_ref() {
            if worker.is_alive() {
                if prev_secure != curr_secure
                    || !worker.desktop().eq_ignore_ascii_case(target_desktop)
                {
                    info!(
                        pid = worker.pid(),
                        session_id = target_session_id,
                        current_desktop = worker.desktop(),
                        target_desktop,
                        desktop = ?snapshot.desktop,
                        "安全桌面（UAC/锁屏）切换，主动重建交互式 Worker 以绑定目标桌面"
                    );
                    if let Some(mut old) = active_worker.take() {
                        let _ = old.terminate(self.config.worker_stop_timeout);
                    }
                    *current_backoff = self.config.initial_restart_backoff;
                } else {
                    *current_backoff = self.config.initial_restart_backoff;
                    return self.config.poll_interval;
                }
            } else {
                warn!(
                    pid = worker.pid(),
                    session_id = worker.session_id(),
                    "交互式 Worker 异常退出，触发虚拟屏还原看门狗并准备重建"
                );
                let _ = active_worker.take();
                self.metrics.crash_restarts.fetch_add(1, Ordering::Relaxed);
                self.restore_virtual_displays_best_effort("Worker 异常退出");
            }
        }

        // 5. 按当前桌面安全态派生新 Worker（安全桌面绑定 `winsta0\\winlogon`，交互桌面绑定 `winsta0\\default`）。
        match self.backend.spawn_worker(target_session_id, target_desktop) {
            Ok(spawned) => {
                self.metrics.worker_spawns.fetch_add(1, Ordering::Relaxed);
                info!(
                    pid = spawned.pid(),
                    session_id = spawned.session_id(),
                    desktop = spawned.desktop(),
                    "已派生交互式采集/输入 Worker 进程"
                );
                *active_worker = Some(spawned);
                *current_backoff = self.config.initial_restart_backoff;
                self.config.poll_interval
            }
            Err(err) => {
                warn!(
                    session_id = target_session_id,
                    backoff_ms = current_backoff.as_millis(),
                    "派生交互式 Worker 失败，将按指数退避重试：{err}"
                );
                let wait = *current_backoff;
                let doubled = current_backoff
                    .checked_mul(2)
                    .unwrap_or(self.config.max_restart_backoff);
                *current_backoff = doubled.min(self.config.max_restart_backoff);
                wait
            }
        }
    }

    /// 尽力调用 `virtual_display.restore_all()` 并累计还原指标；失败仅记告警不阻断停机或重试。
    fn restore_virtual_displays_best_effort(&self, reason: &'static str) {
        self.metrics
            .virtual_display_restores
            .fetch_add(1, Ordering::Relaxed);
        if let Err(err) = self.virtual_display.restore_all() {
            warn!(reason, "执行虚拟显示器物理拓扑还原失败：{err}");
        }
    }
}
