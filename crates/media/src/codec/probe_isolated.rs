//! 跨进程硬件编解码能力隔离探针（`--probe-codecs`）：
//!
//! 设计原因与取舍：
//! - Windows 显卡驱动（如 `amdxc64.dll` / `amdh265enc64.dll` / `mfx_mft_*`）在 MFT 激活、D3D11 绑定或
//!   格式协商时可能抛出原生 SEH 硬件异常（如 `0xC0000094` 整数除零、`0xC0000005` 访问违例），
//!   Rust 侧无法在同进程安全拦截；
//! - 本模块复用当前可执行文件自身（与 `--state-watchdog` 同构，零额外二进制分发成本），
//!   以 `CREATE_NO_WINDOW` 无窗子进程运行硬件探测并在子进程内调用 `SetErrorMode(SEM_NOGPFAULTERRORBOX)`
//!   抑制系统崩溃弹窗；父进程并行读取 stdout/stderr（防管道缓冲死锁）并设 6 秒超时上限；
//! - 若子进程崩溃或超时，父进程不受影响，记录退出码、最后阶段与零驱动加载 GPU 指纹至 `hw_codec_guard.json`，
//!   同步触发进程内硬件编解码熔断并安全降级为 OpenH264 软编解。
//!
//! @author kongweiguang

use std::{
    env,
    io::{self, Read, Write},
    path::Path,
    process::{Command, ExitCode, Stdio},
    thread,
    time::{Duration, Instant},
};

use tracing::{info, warn};

use crate::codec::{
    hw_guard::{
        HardwareCodecFaultRecord, HardwareCodecGuardState, clear_driver_fault_record,
        current_gpu_driver_fingerprint, current_unix_secs, describe_probe_exit_code,
        format_exit_code_hex, is_hardware_codec_disabled_by_cli, is_hardware_codec_disabled_by_env,
        is_hardware_codec_user_enabled, load_driver_fault_record, save_driver_fault_record,
        set_guard_state_snapshot, set_hardware_codec_driver_fault,
        should_reuse_driver_fault_record,
    },
    probe::{
        CodecProbeReport, probe_local_codecs_with_stages, software_only_codec_probe_report,
    },
};

/// 命令行首参标志：将当前二进制切换为短生命周期硬件编解码隔离探针子进程模式。
pub const CODEC_PROBE_CLI_FLAG: &str = "--probe-codecs";

/// 传递给探针子进程的防递归环境变量标识。
pub const CODEC_PROBE_CHILD_ENV_VAR: &str = "NNDESK_CODEC_PROBE_CHILD";

/// 探针子进程 stderr 阶段标记前缀（用于在硬件异常瞬间精准定位故障阶段）。
pub const CODEC_PROBE_STAGE_PREFIX: &str = "NNDESK_PROBE_STAGE:";

/// 隔离探针子进程默认超时预算（正常机器 30~200ms 完成，6s 兜底驱动卡死场景）。
pub const DEFAULT_CODEC_PROBE_TIMEOUT: Duration = Duration::from_secs(6);

/// 隔离硬件编解码探测结果，同时承载最终可用报告、护盾运行态及是否本次首次触发自动熔断。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IsolatedCodecProbeOutcome {
    pub report: CodecProbeReport,
    pub guard_state: HardwareCodecGuardState,
    /// `true` 表示本次启动/重测中刚捕获到新的显卡驱动异常并落盘熔断，供 UI 做单次温和提示。
    pub freshly_tripped_fault: bool,
}

/// 纯函数判断命令行参数是否命中 `<exe> --probe-codecs` 隔离探针子进程入口。
pub fn is_codec_probe_child_args<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut it = args.into_iter();
    let _exe = it.next();
    it.next()
        .is_some_and(|arg| arg.as_ref() == CODEC_PROBE_CLI_FLAG)
}

/// 从探针子进程 `stderr` 文本中提取最后一条 `NNDESK_PROBE_STAGE:<stage>` 阶段名。
pub fn parse_last_probe_stage(stderr_text: &str) -> String {
    stderr_text
        .lines()
        .rev()
        .find_map(|line| {
            line.trim()
                .strip_prefix(CODEC_PROBE_STAGE_PREFIX)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "startup_init".to_owned())
}

/// 供 `nndesk-desktop` / `nndesk-host` 的 `main.rs` 顶部调用的早退入口：
/// - 命中 `--probe-codecs` 时在当前隔离进程内完成硬件探测、将 JSON 输出至 stdout 并返回 `Some(ExitCode::SUCCESS)`；
/// - 常规启动时零开销返回 `None`。
pub fn maybe_run_codec_probe_child_from_args() -> Option<ExitCode> {
    if !is_codec_probe_child_args(env::args()) {
        return None;
    }
    suppress_native_crash_dialogs();
    // 子进程只负责探测真实硬件，清除可能残留的进程内熔断位；但若外部环境变量已显式禁用硬件编解码，
    // 仍必须严格短路返回纯软件报告，确保直接 CLI 调用也绝不触碰显卡驱动。
    set_hardware_codec_driver_fault(None);
    let report = if is_hardware_codec_disabled_by_env() {
        software_only_codec_probe_report()
    } else {
        probe_local_codecs_with_stages(|stage| {
            let mut err = io::stderr().lock();
            let _ = writeln!(err, "{CODEC_PROBE_STAGE_PREFIX}{stage}");
            let _ = err.flush();
        })
    };
    match serde_json::to_string(&report) {
        Ok(json) => {
            let mut out = io::stdout().lock();
            if out.write_all(json.as_bytes()).is_ok() && out.flush().is_ok() {
                Some(ExitCode::SUCCESS)
            } else {
                Some(ExitCode::FAILURE)
            }
        }
        Err(_) => Some(ExitCode::FAILURE),
    }
}

/// 供无返回值 `fn main()` 组合根一行接入的便捷入口：命中 `--probe-codecs` 时执行完探测后直接退出。
pub fn run_codec_probe_child_and_exit_if_matched() {
    if let Some(code) = maybe_run_codec_probe_child_from_args() {
        let raw = if code == ExitCode::SUCCESS { 0 } else { 1 };
        std::process::exit(raw);
    }
}

/// 在 Windows 探针子进程内关闭系统错误与 GP 故障弹窗，避免老驱动崩溃时 WER 挂起或弹窗打扰用户。
fn suppress_native_crash_dialogs() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Diagnostics::Debug::{
            SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode,
        };
        // SAFETY: 仅修改当前隔离探针子进程的错误提示模式，不影响父进程与其他进程。
        unsafe {
            let _ = SetErrorMode(
                SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX,
            );
        }
    }
}

/// 执行带全局策略裁决、GPU 驱动指纹熔断缓存与 Windows 子进程隔离的本机编解码探测（生产组合根首选入口）。
pub fn probe_local_codecs_isolated(
    state_dir: Option<&Path>,
    force_reprobe: bool,
) -> IsolatedCodecProbeOutcome {
    #[cfg(windows)]
    {
        let current_exe = env::current_exe().ok();
        probe_local_codecs_isolated_with_executable(
            current_exe.as_deref(),
            &[CODEC_PROBE_CLI_FLAG],
            state_dir,
            force_reprobe,
            DEFAULT_CODEC_PROBE_TIMEOUT,
        )
    }
    #[cfg(not(windows))]
    {
        probe_local_codecs_in_process_guarded(state_dir, force_reprobe)
    }
}

/// 非 Windows 平台默认进程内策略守卫探测（仍统一尊重 ENV / CLI / 用户偏好 / 熔断清除逻辑）。
#[cfg(not(windows))]
fn probe_local_codecs_in_process_guarded(
    state_dir: Option<&Path>,
    force_reprobe: bool,
) -> IsolatedCodecProbeOutcome {
    if let Some(early) = evaluate_policy_short_circuit(state_dir, force_reprobe) {
        return early;
    }
    if force_reprobe {
        set_hardware_codec_driver_fault(None);
        if let Some(dir) = state_dir {
            clear_driver_fault_record(dir);
        }
    }
    let report = probe_local_codecs_with_stages(|_| {});
    let guard_state = guard_state_from_report(&report);
    set_guard_state_snapshot(guard_state.clone());
    IsolatedCodecProbeOutcome {
        report,
        guard_state,
        freshly_tripped_fault: false,
    }
}

/// 使用显式指定的探针子进程可执行文件与参数执行完整跨进程隔离探测（供 Windows 生产路径与跨平台故障仿真测试共用）。
///
/// 闭环语义：
/// 1. 优先校验 `NNDESK_DISABLE_HW_CODEC` / `--disable-hw-codec` / 用户关闭开关 -> 0ms 返回软编解；
/// 2. 非强制重测时校验 `hw_codec_guard.json`：若 GPU 驱动指纹一致则 0ms 复用熔断，指纹变化（用户已更新驱动）则自动失效重测；
/// 3. 拉起无窗口隔离探针子进程并设超时上限：成功即清除旧熔断并返回实测报告，崩溃/超时则原子落盘熔断并置位进程级护盾，安全降级 OpenH264。
pub fn probe_local_codecs_isolated_with_executable(
    executable: Option<&Path>,
    probe_args: &[&str],
    state_dir: Option<&Path>,
    force_reprobe: bool,
    timeout: Duration,
) -> IsolatedCodecProbeOutcome {
    if let Some(early) = evaluate_policy_short_circuit(state_dir, force_reprobe) {
        return early;
    }

    if force_reprobe {
        set_hardware_codec_driver_fault(None);
        if let Some(dir) = state_dir {
            clear_driver_fault_record(dir);
        }
    }

    // 防止误在探针子进程内嵌套拉起子进程导致无限递归。
    if env::var_os(CODEC_PROBE_CHILD_ENV_VAR).is_some() {
        let report = probe_local_codecs_with_stages(|_| {});
        let guard_state = guard_state_from_report(&report);
        set_guard_state_snapshot(guard_state.clone());
        return IsolatedCodecProbeOutcome {
            report,
            guard_state,
            freshly_tripped_fault: false,
        };
    }

    let Some(exe) = executable else {
        warn!("无法定位当前可执行文件路径，回退软件编解码兜底以保障稳定启动");
        let report = software_only_codec_probe_report();
        let guard_state = HardwareCodecGuardState::SoftwareOnlyNoHardware;
        set_guard_state_snapshot(guard_state.clone());
        return IsolatedCodecProbeOutcome {
            report,
            guard_state,
            freshly_tripped_fault: false,
        };
    };

    match run_probe_subprocess(exe, probe_args, timeout) {
        Ok(report) => {
            set_hardware_codec_driver_fault(None);
            if let Some(dir) = state_dir {
                clear_driver_fault_record(dir);
            }
            let guard_state = guard_state_from_report(&report);
            set_guard_state_snapshot(guard_state.clone());
            info!(
                hw_encoder = report.has_hardware_encoder(),
                hw_decoder = report.has_hardware_decoder(),
                "跨进程硬件编解码隔离探针完成"
            );
            IsolatedCodecProbeOutcome {
                report,
                guard_state,
                freshly_tripped_fault: false,
            }
        }
        Err(failure) => {
            let fingerprint = current_gpu_driver_fingerprint();
            let fault = HardwareCodecFaultRecord {
                exit_code: failure.exit_code,
                exit_code_hex: failure.exit_code.map(format_exit_code_hex),
                stage: failure.stage,
                reason: failure.reason,
                gpu_fingerprint: fingerprint,
                recorded_at_unix: current_unix_secs(),
            };
            warn!(
                exit_code = ?fault.exit_code_hex,
                stage = %fault.stage,
                reason = %fault.reason,
                "硬件编解码隔离探针异常中止，已自动熔断并降级至 OpenH264 软件编解码"
            );
            set_hardware_codec_driver_fault(Some(fault.clone()));
            if let Some(dir) = state_dir
                && let Err(err) = save_driver_fault_record(dir, &fault)
            {
                warn!("持久化显卡驱动异常熔断记录失败（进程内护盾仍已生效）：{err}");
            }
            let guard_state = HardwareCodecGuardState::TrippedByDriverFault(fault);
            IsolatedCodecProbeOutcome {
                report: software_only_codec_probe_report(),
                guard_state,
                freshly_tripped_fault: true,
            }
        }
    }
}

/// 统一执行外部禁用、用户关闭与同指纹历史熔断短路判定；命中时 0ms 返回软编解结果，无需启动子进程。
fn evaluate_policy_short_circuit(
    state_dir: Option<&Path>,
    force_reprobe: bool,
) -> Option<IsolatedCodecProbeOutcome> {
    if is_hardware_codec_disabled_by_env() {
        let guard_state = HardwareCodecGuardState::DisabledByEnv;
        set_guard_state_snapshot(guard_state.clone());
        return Some(IsolatedCodecProbeOutcome {
            report: software_only_codec_probe_report(),
            guard_state,
            freshly_tripped_fault: false,
        });
    }
    if is_hardware_codec_disabled_by_cli() {
        let guard_state = HardwareCodecGuardState::DisabledByCli;
        set_guard_state_snapshot(guard_state.clone());
        return Some(IsolatedCodecProbeOutcome {
            report: software_only_codec_probe_report(),
            guard_state,
            freshly_tripped_fault: false,
        });
    }
    if !is_hardware_codec_user_enabled() {
        let guard_state = HardwareCodecGuardState::DisabledByUser;
        set_guard_state_snapshot(guard_state.clone());
        return Some(IsolatedCodecProbeOutcome {
            report: software_only_codec_probe_report(),
            guard_state,
            freshly_tripped_fault: false,
        });
    }

    if !force_reprobe
        && let Some(dir) = state_dir
        && let Some(saved) = load_driver_fault_record(dir)
    {
        let current_fp = current_gpu_driver_fingerprint();
        if should_reuse_driver_fault_record(&saved, &current_fp) {
            warn!(
                exit_code = ?saved.exit_code_hex,
                stage = %saved.stage,
                "命中同版本显卡驱动历史异常熔断记录，跳过硬件探测并安全使用 OpenH264 软件编解码"
            );
            set_hardware_codec_driver_fault(Some(saved.clone()));
            return Some(IsolatedCodecProbeOutcome {
                report: software_only_codec_probe_report(),
                guard_state: HardwareCodecGuardState::TrippedByDriverFault(saved),
                freshly_tripped_fault: false,
            });
        }
        info!("检测到本机显卡驱动版本指纹已变化，自动解除历史熔断并重新隔离探测硬件编解码能力");
        clear_driver_fault_record(dir);
        set_hardware_codec_driver_fault(None);
    }

    None
}

/// 根据探针返回的报告推导当前护盾运行态。
fn guard_state_from_report(report: &CodecProbeReport) -> HardwareCodecGuardState {
    let hw_encoder = report.has_hardware_encoder();
    let hw_decoder = report.has_hardware_decoder();
    if hw_encoder || hw_decoder {
        HardwareCodecGuardState::Active {
            hw_encoder,
            hw_decoder,
        }
    } else {
        HardwareCodecGuardState::SoftwareOnlyNoHardware
    }
}

struct SubprocessProbeFailure {
    exit_code: Option<i32>,
    stage: String,
    reason: String,
}

/// 启动隔离探针子进程，并行排空 stdout/stderr 管道防死锁，并在超时后强制回收。
fn run_probe_subprocess(
    exe: &Path,
    probe_args: &[&str],
    timeout: Duration,
) -> Result<CodecProbeReport, SubprocessProbeFailure> {
    let mut cmd = Command::new(exe);
    cmd.args(probe_args)
        .env(CODEC_PROBE_CHILD_ENV_VAR, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|err| SubprocessProbeFailure {
        exit_code: None,
        stage: "spawn_probe_child".to_owned(),
        reason: format!("启动硬件编解码探针子进程失败：{err}"),
    })?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let stdout_bytes = stdout_reader.join().unwrap_or_default();
    let stderr_bytes = stderr_reader.join().unwrap_or_default();
    let stderr_text = String::from_utf8_lossy(&stderr_bytes);
    let last_stage = parse_last_probe_stage(&stderr_text);

    let Some(status) = status else {
        return Err(SubprocessProbeFailure {
            exit_code: None,
            stage: last_stage,
            reason: format!(
                "硬件编解码探测在 {}s 内未响应（疑似显卡驱动卡死）",
                timeout.as_secs().max(1)
            ),
        });
    };

    if !status.success() {
        let code = status.code();
        let detail = code.map_or_else(
            || "进程被信号异常终止".to_owned(),
            describe_probe_exit_code,
        );
        return Err(SubprocessProbeFailure {
            exit_code: code,
            stage: last_stage,
            reason: format!("硬件编解码探测异常退出：{detail}"),
        });
    }

    serde_json::from_slice::<CodecProbeReport>(&stdout_bytes).map_err(|err| SubprocessProbeFailure {
        exit_code: status.code(),
        stage: last_stage,
        reason: format!("解析硬件编解码探测结果失败：{err}"),
    })
}
