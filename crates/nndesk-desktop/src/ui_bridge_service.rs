//! 主控制台「后台系统服务」桥接实现（`ui_bridge` 子模块）：
//! - 0ms 读内存缓存的 `HostServiceStatusSnapshot`（不阻塞 GPUI 渲染线程）；
//! - 点击「启用系统服务」或「停用服务」经受控 UAC 白名单动作（`DriverSetupAction::InstallHostService` /
//!   `UninstallHostService`）调用 `nndesk-host.exe` 完成 SCM 注册或卸载；
//! - 生产环境下切换完成后自动拉起延迟重启新实例并优雅退出当前实例，确保模式切换只走唯一清晰初始化路径。
//!
//! @author kongweiguang

use nndesk_infrastructure::{
    CONFIG_ROOT_ENV_VAR, DriverSetupAction, HostServiceRuntimeState, NNDESK_SERVICE_NAME,
    launch_elevated_host_driver_setup, query_windows_service_status,
};
use nndesk_ui::HostServiceStatusSnapshot;
use tracing::{info, warn};

use super::DesktopUiBridge;
use crate::runtime::WindowCommand;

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
    /// 0ms 读取内存缓存的 Windows 后台系统服务状态快照（并在后台静默刷新一次缓存）。
    pub(super) fn host_service_status_impl(&self) -> HostServiceStatusSnapshot {
        self.runtime
            .cached_host_service_status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 受控 UAC 提权安装并启动 Windows 后台系统服务，成功后自动重启桌面端切入服务委派模式。
    pub(super) fn enable_host_service_impl(&self) -> Result<String, String> {
        launch_elevated_host_driver_setup(DriverSetupAction::InstallHostService)
            .map_err(|err| format!("启用后台系统服务失败：{err}"))?;
        let fresh = probe_host_service_snapshot(self.runtime.is_service_delegated());
        *self
            .runtime
            .cached_host_service_status
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = fresh.clone();

        if fresh.running && !self.runtime.is_service_delegated() && !is_isolated_runtime() {
            if schedule_self_relaunch_and_quit(&self.runtime.window_cmd_tx) {
                return Ok("后台系统服务已启用，正在重启应用切换至服务托管模式…".to_owned());
            }
        }
        Ok("后台系统服务已启用并运行".to_owned())
    }

    /// 受控 UAC 提权停用并卸载 Windows 后台系统服务，成功后自动重启桌面端切回普通单进程模式。
    pub(super) fn disable_host_service_impl(&self) -> Result<String, String> {
        launch_elevated_host_driver_setup(DriverSetupAction::UninstallHostService)
            .map_err(|err| format!("停用后台系统服务失败：{err}"))?;
        let fresh = probe_host_service_snapshot(self.runtime.is_service_delegated());
        *self
            .runtime
            .cached_host_service_status
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = fresh.clone();

        if !fresh.running && self.runtime.is_service_delegated() && !is_isolated_runtime() {
            if schedule_self_relaunch_and_quit(&self.runtime.window_cmd_tx) {
                return Ok("后台系统服务已停用，正在重启应用切换回普通模式…".to_owned());
            }
        }
        Ok("后台系统服务已停用".to_owned())
    }
}

fn is_isolated_runtime() -> bool {
    std::env::var_os(CONFIG_ROOT_ENV_VAR).is_some_and(|v| !v.is_empty())
}

/// 在 Windows 生产环境派生隐藏的延迟自启动子进程（等待原进程释放单实例锁后重新拉起 `nnDesk.exe`）并请求优雅退出。
fn schedule_self_relaunch_and_quit(
    window_cmd_tx: &crossbeam_channel::Sender<WindowCommand>,
) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;

        let Ok(exe_path) = std::env::current_exe() else {
            return false;
        };
        let exe_str = exe_path.to_string_lossy().replace('"', "");
        let cmd_script = format!("ping 127.0.0.1 -n 2 >NUL && start \"\" \"{exe_str}\"");
        match Command::new("cmd.exe")
            .args(["/C", &cmd_script])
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
