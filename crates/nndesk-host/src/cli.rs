//! `nndesk-host` 命令行参数解析与运行模式定义。
//!
//! 支持全部生产与运维模式：
//! - `--run-console`：前台调试与 Linux systemd 服务运行模式；
//! - `--run-service`：Windows SCM 服务控制分发模式；
//! - `--worker`：由 Session 0 服务派生在活跃控制台会话中的交互式采集/输入子进程模式；
//! - `--install-service` / `--uninstall-service`：Windows SCM 服务注册与卸载。
//!
//! @author kongweiguang

use std::path::PathBuf;

use nndesk_infrastructure::NNDESK_SERVICE_NAME;

/// 无头被控端进程运行模式。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HostRunMode {
    /// 前台控制台模式（调试或 Linux systemd 托管）。
    RunConsole,
    /// Windows SCM 服务分发模式（Session 0 监管器）。
    RunService,
    /// 交互式用户会话 Worker 模式（由 Session 0 服务拉起）。
    RunWorker {
        session_id: Option<u32>,
        desktop: Option<String>,
    },
    /// 向 Windows SCM 注册自启动宿主服务。
    InstallService,
    /// 停止并卸载已注册的 Windows 宿主服务。
    UninstallService,
    /// 输出命令行帮助信息。
    ShowHelp,
}

/// 经严格解析与校验后的 `nndesk-host` 启动配置。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostCliOptions {
    pub mode: HostRunMode,
    pub config_root: Option<PathBuf>,
    pub service_name: String,
    pub loopback_only: bool,
}

impl Default for HostCliOptions {
    fn default() -> Self {
        Self {
            mode: HostRunMode::RunConsole,
            config_root: None,
            service_name: NNDESK_SERVICE_NAME.to_owned(),
            loopback_only: false,
        }
    }
}

/// 解析命令行参数列表（不含 `argv[0]`），拒绝未知选项、重复互斥模式及非法会话编号。
pub fn parse_cli_args<I, S>(args: I) -> Result<HostCliOptions, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut mode: Option<HostRunMode> = None;
    let mut config_root: Option<PathBuf> = None;
    let mut service_name = NNDESK_SERVICE_NAME.to_owned();
    let mut loopback_only = false;
    let mut worker_session_id: Option<u32> = None;
    let mut worker_desktop: Option<String> = None;

    let mut iter = args.into_iter().map(|s| s.as_ref().to_owned());
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                set_exclusive_mode(&mut mode, HostRunMode::ShowHelp)?;
            }
            "--run-console" => {
                set_exclusive_mode(&mut mode, HostRunMode::RunConsole)?;
            }
            "--run-service" => {
                set_exclusive_mode(&mut mode, HostRunMode::RunService)?;
            }
            "--worker" => {
                set_exclusive_mode(
                    &mut mode,
                    HostRunMode::RunWorker {
                        session_id: None,
                        desktop: None,
                    },
                )?;
            }
            "--install-service" => {
                set_exclusive_mode(&mut mode, HostRunMode::InstallService)?;
            }
            "--uninstall-service" => {
                set_exclusive_mode(&mut mode, HostRunMode::UninstallService)?;
            }
            "--loopback-only" => {
                loopback_only = true;
            }
            "--config-root" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "参数 `--config-root` 缺少目录路径值".to_owned())?;
                if raw.trim().is_empty() {
                    return Err("参数 `--config-root` 的目录路径不能为空".to_owned());
                }
                config_root = Some(PathBuf::from(raw));
            }
            "--service-name" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "参数 `--service-name` 缺少服务名称值".to_owned())?;
                nndesk_infrastructure::validate_service_name(&raw)
                    .map_err(|err| format!("服务名称无效：{err}"))?;
                service_name = raw;
            }
            "--session-id" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "参数 `--session-id` 缺少会话编号".to_owned())?;
                let parsed = raw
                    .parse::<u32>()
                    .map_err(|_| format!("`--session-id` 必须为非负整数：{raw}"))?;
                worker_session_id = Some(parsed);
            }
            "--desktop" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "参数 `--desktop` 缺少桌面名称".to_owned())?;
                if raw.trim().is_empty() {
                    return Err("参数 `--desktop` 不能为空".to_owned());
                }
                worker_desktop = Some(raw);
            }
            other => {
                return Err(format!("未知命令行参数：{other}（使用 `--help` 查看用法）"));
            }
        }
    }

    let resolved_mode = match mode.unwrap_or(HostRunMode::RunConsole) {
        HostRunMode::RunWorker { .. } => HostRunMode::RunWorker {
            session_id: worker_session_id,
            desktop: worker_desktop,
        },
        other => {
            if worker_session_id.is_some() || worker_desktop.is_some() {
                return Err("`--session-id` 与 `--desktop` 仅可配合 `--worker` 使用".to_owned());
            }
            other
        }
    };

    Ok(HostCliOptions {
        mode: resolved_mode,
        config_root,
        service_name,
        loopback_only,
    })
}

/// 生成供 `--help` 输出的简洁中文使用说明。
pub fn format_usage() -> &'static str {
    "NNDesk 无头被控端与系统服务（nndesk-host）\n\
用法：\n\
  nndesk-host --run-console [--config-root <DIR>] [--loopback-only]\n\
  nndesk-host --run-service [--service-name <NAME>] [--config-root <DIR>]\n\
  nndesk-host --worker [--session-id <ID>] [--desktop <NAME>] [--config-root <DIR>]\n\
  nndesk-host --install-service [--service-name <NAME>] [--config-root <DIR>]\n\
  nndesk-host --uninstall-service [--service-name <NAME>]\n"
}

/// 确保一次启动只指定一种互斥运行模式，避免 `--run-console` 与 `--run-service` 混用。
fn set_exclusive_mode(slot: &mut Option<HostRunMode>, next: HostRunMode) -> Result<(), String> {
    if let Some(existing) = slot {
        return Err(format!(
            "检测到互斥的运行模式参数：已指定 {existing:?}，无法同时指定 {next:?}"
        ));
    }
    *slot = Some(next);
    Ok(())
}
