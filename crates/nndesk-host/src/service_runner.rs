//! 无头被控端运行模式分发器：衔接 CLI 选项、Windows SCM 服务、Session 0 监管器与信号优雅停机。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::{AppError, ShutdownDeadline, ports::media::VirtualDisplayPort};
use nndesk_infrastructure::{
    DataDirLayout, InfraError, ServiceDispatchHooks, SystemVirtualDisplayPort,
    WindowsServiceConfig, WindowsSessionSupervisorBackend, install_windows_service,
    run_windows_service_dispatcher, uninstall_windows_service, virtual_display_state_path,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::{
    cli::{HostCliOptions, HostRunMode, format_usage},
    headless_host::{HeadlessHostConfig, HeadlessHostRuntime},
    supervisor::{Session0Supervisor, SupervisorConfig},
};

const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(6);

/// RAII 虚拟显示器还原守卫：确保任何提前退出或 panic 展开路径都会强制调用 `restore_all()`。
pub struct VirtualDisplayRestoreGuard {
    virtual_display: Arc<dyn VirtualDisplayPort>,
}

impl VirtualDisplayRestoreGuard {
    /// 绑定需要兜底还原的虚拟显示器端口实例。
    pub fn new(virtual_display: Arc<dyn VirtualDisplayPort>) -> Self {
        Self { virtual_display }
    }
}

impl Drop for VirtualDisplayRestoreGuard {
    /// 离开作用域时强制尝试还原物理显示拓扑（幂等）。
    fn drop(&mut self) {
        if let Err(err) = self.virtual_display.restore_all() {
            warn!("退出守卫还原虚拟显示器拓扑失败：{err}");
        }
    }
}

/// 根据解析后的 CLI 参数执行对应的无头被控端运行或运维模式。
pub fn execute_cli(options: HostCliOptions) -> Result<(), AppError> {
    match options.mode {
        HostRunMode::ShowHelp => {
            println!("{}", format_usage());
            Ok(())
        }
        HostRunMode::InstallService => {
            let mut config = WindowsServiceConfig::for_current_exe(&options.service_name)?;
            config.config_root = options.config_root;
            install_windows_service(&config)?;
            info!(service = %config.service_name, "Windows 宿主服务已安装");
            Ok(())
        }
        HostRunMode::UninstallService => {
            uninstall_windows_service(&options.service_name)?;
            info!(service = %options.service_name, "Windows 宿主服务已卸载");
            Ok(())
        }
        HostRunMode::RunConsole => run_headless_until_signal(options, None, None),
        HostRunMode::RunWorker {
            session_id,
            desktop,
        } => {
            let cloned = HostCliOptions {
                mode: HostRunMode::RunConsole,
                ..options
            };
            run_headless_until_signal(cloned, session_id, desktop)
        }
        HostRunMode::RunService => run_windows_service_mode(options),
    }
}

/// 解析本次启动应使用的 `DataDirLayout`（优先 `--config-root`，其次 `NNDESK_CONFIG_ROOT` 与默认目录）。
pub fn resolve_layout(options: &HostCliOptions) -> Result<DataDirLayout, AppError> {
    match &options.config_root {
        Some(root) => Ok(DataDirLayout::from_root(root.clone())?),
        None => Ok(DataDirLayout::resolve_default()?),
    }
}

/// 在独立 Tokio 多线程运行时中运行无头被控端（`--run-console` / `--worker`），监听停机信号并有界回收。
fn run_headless_until_signal(
    options: HostCliOptions,
    worker_session_id: Option<u32>,
    worker_desktop: Option<String>,
) -> Result<(), AppError> {
    let layout = resolve_layout(&options)?;
    let rt = build_tokio_runtime()?;
    let vdisp_state_path = virtual_display_state_path(layout.root());
    let virtual_display: Arc<dyn VirtualDisplayPort> =
        Arc::new(SystemVirtualDisplayPort::with_state_file(vdisp_state_path));
    let _restore_guard = VirtualDisplayRestoreGuard::new(Arc::clone(&virtual_display));

    rt.block_on(async move {
        if let Some(sid) = worker_session_id {
            info!(
                session_id = sid,
                desktop = worker_desktop.as_deref().unwrap_or("winsta0\\default"),
                "交互式用户会话 Worker 进程启动"
            );
        }
        let mut cfg = HeadlessHostConfig::production(layout, options.loopback_only);
        cfg.virtual_display = Some(Arc::clone(&virtual_display));
        let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg).await?;

        wait_for_shutdown_signal().await;
        info!("收到停机信号，开始按 ShutdownDeadline 优雅回收无头被控端与物理显示拓扑");
        host.shutdown(ShutdownDeadline::from_timeout(DEFAULT_SHUTDOWN_TIMEOUT))
            .await
    })
}

/// 以 Windows SCM Session 0 服务模式启动：拉起 `Session0Supervisor` 并桥接停机与会话切换控制码。
fn run_windows_service_mode(options: HostCliOptions) -> Result<(), AppError> {
    let layout = resolve_layout(&options)?;
    let exe_path = std::env::current_exe()
        .map_err(|err| AppError::from(InfraError::storage_io("获取服务可执行路径", err)))?;
    // 显式透传解析后的 `--config-root`，确保 SYSTEM 下的父服务与交互用户下的子 Worker 共享同一数据目录与虚拟屏恢复文件。
    let mut base_worker_args = vec![
        "--config-root".to_owned(),
        layout.root().to_string_lossy().into_owned(),
    ];
    if options.loopback_only {
        base_worker_args.push("--loopback-only".to_owned());
    }

    let backend = Arc::new(WindowsSessionSupervisorBackend::new(
        exe_path,
        base_worker_args,
    ));
    let vdisp_state_path = virtual_display_state_path(layout.root());
    let virtual_display: Arc<dyn VirtualDisplayPort> =
        Arc::new(SystemVirtualDisplayPort::with_state_file(vdisp_state_path));
    let supervisor = Arc::new(Session0Supervisor::new(
        backend,
        Arc::clone(&virtual_display),
        SupervisorConfig::default(),
    ));

    let stop_cancel = CancellationToken::new();
    let stop_trigger = stop_cancel.clone();
    let wake_handle = supervisor.wake_handle();
    let supervisor_for_body = Arc::clone(&supervisor);
    let vdisp_for_body = Arc::clone(&virtual_display);

    let hooks = ServiceDispatchHooks {
        on_stop: Arc::new(move || {
            stop_trigger.cancel();
        }),
        on_session_change: Arc::new(move |event_type| {
            info!(
                event_type,
                "SCM 上报控制台会话变更，立即唤醒 Session 0 监管器"
            );
            wake_handle.notify_one();
        }),
        run_body: Box::new(move || {
            let _restore_guard = VirtualDisplayRestoreGuard::new(vdisp_for_body);
            let rt = build_tokio_runtime().map_err(|err| InfraError::InvalidInput {
                field: "tokio_runtime",
                reason: err.to_string(),
            })?;
            rt.block_on(async move { supervisor_for_body.run(stop_cancel).await })
                .map_err(|err| InfraError::InvalidInput {
                    field: "session0_supervisor",
                    reason: err.to_string(),
                })
        }),
    };

    run_windows_service_dispatcher(&options.service_name, hooks).map_err(|err| {
        error!("Windows SCM 服务运行异常：{err}");
        AppError::from(err)
    })
}

/// 构造无头被控端多线程 Tokio 运行时。
fn build_tokio_runtime() -> Result<tokio::runtime::Runtime, AppError> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("nndesk-host")
        .build()
        .map_err(|err| AppError::Internal(format!("初始化 Tokio 运行时失败：{err}")))
}

/// 等待操作系统停机信号（跨平台 Ctrl+C，Unix 额外监听 `SIGTERM`）。
async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
