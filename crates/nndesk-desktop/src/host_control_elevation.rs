//! 桌面内嵌被控端物理分辨率不匹配提示与远程高权限系统服务启用执行器（`host_control_os` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{ControlMessage, SystemControlKind, ports::transport::PeerTransport};
use nndesk_infrastructure::{
    DriverSetupAction, HostServiceRuntimeState, InfraError, NNDESK_SERVICE_NAME,
    PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE, launch_elevated_host_driver_setup,
    query_windows_service_status,
};
use tracing::warn;

use super::{
    run_blocking_bounded,
    topology::{enumerate_displays_blocking, switch_runner_and_broadcast_topology},
};
use crate::host_control::{ControlRxContext, restore_power_guard_bounded, send_system_control_ack};

/// 远程请求 UAC 提权安装并启动系统服务的有界等待上限（预留被控端用户阅读并点击 UAC 弹窗的时间，同时防止永久挂起）。
const ELEVATION_CONTROL_OP_TIMEOUT: Duration = Duration::from_secs(90);

/// 当物理屏不支持请求分辨率且被控端未启用虚拟屏驱动导致超级屏回退亦不可用时，返回给终端用户的统一中文提示（严禁裸露内部英文标识）。
pub const PHYSICAL_DISPLAY_FALLBACK_USER_HINT: &str =
    "被控端物理屏不支持该分辨率，请在被控端「设置 → 驱动」启用虚拟屏驱动后使用超高分或窗口自适应";

/// 判断 `set_display_mode` 错误消息是否命中物理屏分辨率上限/模式不匹配标记（`physical_display_mode_mismatch`）。
///
/// 设计原因：基础设施层在物理屏 EDID 不含请求分辨率时通过该特征码通知组合根自动回退至独占超级屏，组合根必须拦截消费而绝不原样透传给 UI。
pub fn is_physical_display_mode_mismatch(error_message: &str) -> bool {
    error_message.contains(PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE)
}

/// 按“先探测 SCM 服务运行态，未运行时再经受控白名单触发 UAC 安装并回读核验”的闭环执行远程高权限服务启用。
///
/// 设计原因与取舍：
/// - 抽离平台判断、SCM 查询与受控 UAC 拉起闭包，使外置测试可确定性覆盖全部分支，而绝不在自动化测试中弹出真实系统 UAC 窗口；
/// - 生产环境固定绑定 `NNDESK_SERVICE_NAME` 与 `DriverSetupAction::InstallHostService` 白名单枚举，杜绝任何外部参数注入。
pub fn execute_input_elevation_with<Q, L>(
    is_windows: bool,
    mut query_status: Q,
    launch_setup: L,
) -> Result<String, String>
where
    Q: FnMut() -> Result<HostServiceRuntimeState, InfraError>,
    L: FnOnce() -> Result<(), InfraError>,
{
    if !is_windows {
        return Err("被控端当前非 Windows 平台，暂不支持启用 Windows 高权限系统服务".to_owned());
    }

    if matches!(
        query_status(),
        Ok(HostServiceRuntimeState::Running | HostServiceRuntimeState::StartPending)
    ) {
        return Ok(
            "被控端后台系统服务已在运行，重连会话或重启被控端 nnDesk 后即可操控高权限窗口"
                .to_owned(),
        );
    }

    launch_setup().map_err(|err| format!("启用被控端高权限系统服务未完成：{err}"))?;

    match query_status() {
        Ok(HostServiceRuntimeState::Running | HostServiceRuntimeState::StartPending) => Ok(
            "被控端后台系统服务已安装并启动，重连会话或重启被控端 nnDesk 后即可操控高权限窗口"
                .to_owned(),
        ),
        Ok(other) => Err(format!(
            "被控端系统服务安装已执行，但当前服务状态仍为 {other:?}，请在被控端检查权限或服务日志"
        )),
        Err(err) => Err(format!("被控端系统服务安装后回读状态失败：{err}")),
    }
}

/// RAII 并发防重入守卫：确保被控端单会话同时最多只拉起一个 UAC 提权流程，任务结束或取消时自动归零。
struct ElevationInProgressGuard(Arc<AtomicBool>);

impl Drop for ElevationInProgressGuard {
    /// 退出提权任务时释放进行中原子位，允许后续重试。
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 异步派发 `ControlMessage::RequestInputElevation`（仅限 `FullControl` 会话）：
/// 在有界阻塞任务中检测 `NNDeskHostService` 状态并按需拉起受控 UAC 服务安装，完成后回发 `InputElevationRequired` 回执。
pub(crate) fn spawn_request_input_elevation_op(ctx: Arc<ControlRxContext>) {
    if ctx.elevation_in_progress.swap(true, Ordering::AcqRel) {
        tokio::spawn(async move {
            send_system_control_ack(
                &ctx.peer_ctrl,
                SystemControlKind::InputElevationRequired,
                false,
                Some(
                    "被控端正在等待启用高权限系统服务的管理员权限确认（UAC），请先在被控端完成确认"
                        .to_owned(),
                ),
            )
            .await;
        });
        return;
    }

    let flag_guard = ElevationInProgressGuard(Arc::clone(&ctx.elevation_in_progress));
    tokio::spawn(async move {
        let _hold = flag_guard;
        let blocking = tokio::task::spawn_blocking(|| {
            execute_input_elevation_with(
                cfg!(windows),
                || query_windows_service_status(NNDESK_SERVICE_NAME),
                || launch_elevated_host_driver_setup(DriverSetupAction::InstallHostService),
            )
        });

        let outcome = tokio::select! {
            _ = ctx.cancel_ctrl.cancelled() => return,
            timed = tokio::time::timeout(ELEVATION_CONTROL_OP_TIMEOUT, blocking) => match timed {
                Ok(Ok(res)) => res,
                Ok(Err(join_err)) => Err(format!("启用被控端高权限系统服务任务异常：{join_err}")),
                Err(_) => Err(
                    "等待被控端启用高权限系统服务的管理员权限确认（UAC）超时（90s）".to_owned(),
                ),
            }
        };

        match outcome {
            Ok(detail) => {
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    SystemControlKind::InputElevationRequired,
                    true,
                    Some(detail),
                )
                .await;
            }
            Err(reason) => {
                warn!(session_id = %ctx.session_id, "远程请求启用高权限系统服务未成功：{reason}");
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    SystemControlKind::InputElevationRequired,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 异步派发 `ListDisplayModes`。
pub(crate) fn spawn_list_display_modes_op(ctx: Arc<ControlRxContext>, display_id: u16) {
    tokio::spawn(async move {
        let sys = Arc::clone(&ctx.system_control);
        let modes = match run_blocking_bounded("枚举显示器分辨率档位", move || {
            sys.list_display_modes(display_id)
        })
        .await
        {
            Ok(list) => list,
            Err(reason) => {
                warn!(session_id = %ctx.session_id, display_id, "{reason}");
                Vec::new()
            }
        };
        let _ = ctx
            .peer_ctrl
            .send_control(&ControlMessage::DisplayModesList { display_id, modes })
            .await;
    });
}

/// 异步派发 `SetDisplayScale` / `SetDisplayDpiScale`。
pub(crate) fn spawn_set_display_scale_op(
    ctx: Arc<ControlRxContext>,
    display_id: u16,
    scale_percent: u16,
) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let sys = Arc::clone(&ctx.system_control);
        match run_blocking_bounded("调整系统 DPI 缩放", move || {
            sys.set_display_scale(display_id, scale_percent)
        })
        .await
        {
            Ok(()) => {
                ctx.power_guard.mark_display_mode_modified(true);
                if ctx.cancel_ctrl.is_cancelled() {
                    restore_power_guard_bounded(ctx.power_guard.clone()).await;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
                let refreshed = enumerate_displays_blocking().await;
                switch_runner_and_broadcast_topology(
                    &ctx,
                    None,
                    refreshed,
                    SystemControlKind::DisplayScale,
                )
                .await;
            }
            Err(reason) => {
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    SystemControlKind::DisplayScale,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 异步派发 `ListInstalledApps`。
pub(crate) fn spawn_list_installed_apps_op(ctx: Arc<ControlRxContext>) {
    tokio::spawn(async move {
        let sys = Arc::clone(&ctx.system_control);
        let apps =
            match run_blocking_bounded("枚举已安装应用", move || sys.list_installed_apps()).await
            {
                Ok(list) => list,
                Err(reason) => {
                    warn!(session_id = %ctx.session_id, "{reason}");
                    Vec::new()
                }
            };
        let _ = ctx
            .peer_ctrl
            .send_control(&ControlMessage::InstalledAppsList { apps })
            .await;
    });
}
