//! 主控制台「后台系统服务」桥接实现、非 GUI 线程异步等待与生产环境延迟自重启辅助模块（`ui_bridge` 子模块）：
//! - 0ms 读内存缓存的 `HostServiceStatusSnapshot`（不阻塞 GPUI 渲染线程）；
//! - 点击「启用系统服务」或「停用服务」经受控 UAC 白名单动作（`DriverSetupAction::InstallHostService` /
//!   `UninstallHostService`）调用 `nndesk-host.exe` 完成 SCM 注册或卸载，并回读 SCM 真实状态据实反馈；
//! - 生产环境下切换完成后通过绝对路径 PowerShell + 环境变量传参延迟重启当前 `nnDesk.exe`
//!   （完美兼容含空格路径且零命令注入风险），随后优雅退出当前实例以走唯一干净初始化路径。
//!
//! @author kongweiguang

use std::{
    future::Future,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use nndesk_domain::DeviceId;
use nndesk_infrastructure::{
    CONFIG_ROOT_ENV_VAR, DriverSetupAction, HostServiceRuntimeState, NNDESK_SERVICE_NAME,
    launch_elevated_host_driver_setup, query_windows_service_status,
};
use nndesk_ui::HostServiceStatusSnapshot;

use super::DesktopUiBridge;
use crate::{runtime::WindowCommand, session_bridge::is_real_gui_thread};

/// 在非 GPUI 主渲染线程（后台执行器或无头测试线程）有界等待 Tokio 异步任务完成，全模块严禁使用 `block_on`。
pub(crate) fn await_off_gui<T, Fut>(
    runtime_handle: &tokio::runtime::Handle,
    timeout: Duration,
    fut: Fut,
) -> Result<T, String>
where
    T: Send + 'static,
    Fut: Future<Output = Result<T, String>> + Send + 'static,
{
    if is_real_gui_thread() {
        return Err("内部安全拦截：禁止在 GPUI 主渲染线程同步等待网络或磁盘 I/O".to_owned());
    }
    let (tx, rx) = mpsc::sync_channel(1);
    runtime_handle.spawn(async move {
        let _ = tx.send(fut.await);
    });
    match rx.recv_timeout(timeout) {
        Ok(res) => res,
        Err(mpsc::RecvTimeoutError::Timeout) => Err("等待后台异步操作响应超时".to_owned()),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err("后台异步运行时已关闭".to_owned()),
    }
}

/// 纯函数：将基础设施层 `HostServiceRuntimeState` 与当前桌面委派状态映射为 UI 只读快照。
pub fn map_host_service_state_to_snapshot(
    state: HostServiceRuntimeState,
    delegated_active: bool,
) -> HostServiceStatusSnapshot {
    match state {
        HostServiceRuntimeState::Unsupported => HostServiceStatusSnapshot {
            supported: false,
            installed: false,
            running: false,
            delegated_active: false,
        },
        HostServiceRuntimeState::NotInstalled => HostServiceStatusSnapshot {
            supported: true,
            installed: false,
            running: false,
            delegated_active,
        },
        HostServiceRuntimeState::Stopped | HostServiceRuntimeState::StopPending => {
            HostServiceStatusSnapshot {
                supported: true,
                installed: true,
                running: false,
                delegated_active,
            }
        }
        HostServiceRuntimeState::Running | HostServiceRuntimeState::StartPending => {
            HostServiceStatusSnapshot {
                supported: true,
                installed: true,
                running: true,
                delegated_active,
            }
        }
    }
}

/// 探测本机 SCM 后台系统服务状态并投影为 `HostServiceStatusSnapshot`（无副作用只读查询）。
pub fn probe_host_service_snapshot(delegated_active: bool) -> HostServiceStatusSnapshot {
    if !cfg!(windows) {
        return HostServiceStatusSnapshot::default();
    }
    let state = query_windows_service_status(NNDESK_SERVICE_NAME)
        .unwrap_or(HostServiceRuntimeState::NotInstalled);
    map_host_service_state_to_snapshot(state, delegated_active)
}

impl DesktopUiBridge {
    /// 轮换本机临时验证码：服务委派模式下经命名管道通知系统服务轮换（GUI 主线程零阻塞投递），内嵌模式下本地同步轮换。
    pub(super) fn refresh_temporary_pin_impl(&self) -> Result<String, String> {
        if let Some(ref svc) = self.runtime.service_host {
            if is_real_gui_thread() {
                let svc_bg = Arc::clone(svc);
                self.runtime.runtime_handle.spawn(async move {
                    let _ = svc_bg.rotate_pin().await;
                });
                return Ok(svc.temporary_pin());
            }
            let svc_bg = Arc::clone(svc);
            return await_off_gui(
                &self.runtime.runtime_handle,
                Duration::from_secs(4),
                async move { svc_bg.rotate_pin().await },
            );
        }
        self.runtime.rotate_pin().map_err(|err| err.to_string())
    }

    /// 向主窗口事件循环投递打开指定设备端口映射抽屉指令。
    pub(super) fn open_port_forward_impl(&self, device_id: DeviceId) -> Result<(), String> {
        self.runtime
            .window_command_sender()
            .send(WindowCommand::OpenConsolePortForwardDrawer {
                device_id: Some(device_id),
            })
            .map_err(|err| format!("发送打开端口映射抽屉指令失败：{err}"))
    }

    /// 向主窗口事件循环投递打开指定设备独立文件传输窗口指令。
    pub(super) fn open_file_transfer_window_impl(&self, device_id: DeviceId) -> Result<(), String> {
        self.runtime
            .window_command_sender()
            .send(WindowCommand::OpenFileTransferWindow { device_id })
            .map_err(|err| format!("发送打开文件传输窗口指令失败：{err}"))
    }

    /// 0ms 读取内存缓存的 Windows 后台系统服务状态快照，并在生产环境下按 2s 节流后台静默刷新 SCM 状态，
    /// 确保用户在系统服务管理器外部启停服务时界面能实时同步而绝不阻塞 GPUI 主线程。
    pub(super) fn host_service_status_impl(&self) -> HostServiceStatusSnapshot {
        let cached = self
            .runtime
            .cached_host_service_status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if cfg!(windows) && !is_isolated_runtime() && cached.supported {
            let should_refresh = {
                let mut ts = self
                    .runtime
                    .host_service_status_refreshed_at
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if ts.elapsed() >= Duration::from_secs(2) {
                    *ts = Instant::now();
                    true
                } else {
                    false
                }
            };
            if should_refresh {
                let rt = Arc::clone(&self.runtime);
                self.runtime.runtime_handle.spawn(async move {
                    let delegated = rt.is_service_delegated();
                    if let Ok(fresh) =
                        tokio::task::spawn_blocking(move || probe_host_service_snapshot(delegated))
                            .await
                    {
                        let changed = {
                            let mut guard = rt
                                .cached_host_service_status
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            let diff = *guard != fresh;
                            *guard = fresh;
                            diff
                        };
                        if changed {
                            let _ = rt
                                .window_cmd_tx
                                .send(WindowCommand::RefreshConsoleSnapshots);
                        }
                    }
                });
            }
        }
        cached
    }

    /// 受控 UAC 提权安装并启动 Windows 后台系统服务，回读 SCM 确认运行后自动重启桌面端切入服务委派模式；
    /// 若服务已在运行而当前实例尚未切入委派态（如用户从外部启动了服务），免提权直接重启生效。
    pub(super) fn enable_host_service_impl(&self) -> Result<String, String> {
        let current = probe_host_service_snapshot(self.runtime.is_service_delegated());
        if current.running && !self.runtime.is_service_delegated() && !is_isolated_runtime() {
            *self
                .runtime
                .cached_host_service_status
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = current;
            if schedule_self_relaunch_and_quit(&self.runtime.window_cmd_tx) {
                return Ok("后台系统服务已就绪，正在重启应用切换至服务托管模式…".to_owned());
            }
        }
        launch_elevated_host_driver_setup(DriverSetupAction::InstallHostService)
            .map_err(|err| format!("启用后台系统服务失败：{err}"))?;
        let fresh = probe_host_service_snapshot(self.runtime.is_service_delegated());
        *self
            .runtime
            .cached_host_service_status
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = fresh.clone();

        if !fresh.running {
            return Err(
                "后台系统服务未能进入运行态，请检查系统事件日志或以管理员身份重试".to_owned(),
            );
        }
        if !self.runtime.is_service_delegated()
            && !is_isolated_runtime()
            && schedule_self_relaunch_and_quit(&self.runtime.window_cmd_tx)
        {
            return Ok("后台系统服务已启用，正在重启应用切换至服务托管模式…".to_owned());
        }
        Ok("后台系统服务已启用并运行".to_owned())
    }

    /// 受控 UAC 提权停用并卸载 Windows 后台系统服务，回读 SCM 确认已停止后自动重启桌面端切回普通单进程模式。
    pub(super) fn disable_host_service_impl(&self) -> Result<String, String> {
        launch_elevated_host_driver_setup(DriverSetupAction::UninstallHostService)
            .map_err(|err| format!("停用后台系统服务失败：{err}"))?;
        let fresh = probe_host_service_snapshot(self.runtime.is_service_delegated());
        *self
            .runtime
            .cached_host_service_status
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = fresh.clone();

        if fresh.running {
            return Err("后台系统服务仍在运行中，请稍后重试或检查权限状态".to_owned());
        }
        if self.runtime.is_service_delegated()
            && !is_isolated_runtime()
            && schedule_self_relaunch_and_quit(&self.runtime.window_cmd_tx)
        {
            return Ok("后台系统服务已停用，正在重启应用切换回普通模式…".to_owned());
        }
        Ok("后台系统服务已停用".to_owned())
    }
}

/// 判断当前进程是否通过 `NNDESK_CONFIG_ROOT` 运行在显式隔离目录模式（如双开测试或验收沙盒），
/// 隔离模式下禁止自动切入机器级 SCM 系统服务或拉起自重启。
pub(crate) fn is_isolated_runtime() -> bool {
    std::env::var_os(CONFIG_ROOT_ENV_VAR).is_some_and(|v| !v.is_empty())
}

/// 在 Windows 生产环境通过绝对路径 PowerShell 与环境变量传递目标可执行路径，延迟拉起新实例并请求当前实例优雅退出：
/// 彻底规避 `cmd.exe /C` 对含空格路径（如 `C:\Program Files\nnDesk\nnDesk.exe`）的引号转义失效及元字符注入风险。
pub(crate) fn schedule_self_relaunch_and_quit(
    window_cmd_tx: &crossbeam_channel::Sender<WindowCommand>,
) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::path::PathBuf;
        use std::process::{Command, Stdio};
        use tracing::{info, warn};

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;

        let Ok(exe_path) = std::env::current_exe() else {
            return false;
        };
        let system_root = std::env::var_os("SystemRoot")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let ps_exe = system_root
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");

        let current_pid = std::process::id().to_string();
        // 显式等待旧 PID 退出后再以可执行文件所在目录为工作目录拉起新实例，彻底消除 1.2s 盲睡导致的单实例竞态双杀。
        match Command::new(&ps_exe)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                "Wait-Process -Id ([int]$env:NNDESK_OLD_PID) -Timeout 12 -ErrorAction SilentlyContinue; $wd = Split-Path -Parent $env:NNDESK_RELAUNCH_EXE; Start-Process -FilePath $env:NNDESK_RELAUNCH_EXE -WorkingDirectory $wd",
            ])
            .env("NNDESK_OLD_PID", &current_pid)
            .env("NNDESK_RELAUNCH_EXE", &exe_path)
            .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(_) => {
                info!(exe = %exe_path.display(), "已安排桌面端延迟自重启以完成服务托管模式切换");
                let _ = window_cmd_tx.send(WindowCommand::QuitApplication);
                true
            }
            Err(err) => {
                warn!("安排桌面端自动重启失败，请手动重启 nnDesk：{err}");
                false
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = window_cmd_tx;
        false
    }
}
