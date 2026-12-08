//! NNDesk 无头被控端与 Windows Session 0 系统服务可执行入口。
//!
//! @author kongweiguang

use std::process::ExitCode;

use tracing::error;
use tracing_subscriber::EnvFilter;

/// 锁定 Windows `PerMonitorV2` DPI 感知、支持 `--version`/`-V` 快速版本查询，并执行无头宿主或系统服务生命周期。
fn main() -> ExitCode {
    #[cfg(windows)]
    enable_per_monitor_v2_dpi_awareness();

    if matches!(std::env::args().nth(1).as_deref(), Some("--version" | "-V")) {
        println!("nndesk-host {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    init_tracing();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = match nndesk_host::parse_cli_args(args) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("参数解析失败：{err}\n\n{}", nndesk_host::format_usage());
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = nndesk_host::execute_cli(options) {
        error!("nndesk-host 退出：{err}");
        eprintln!("nndesk-host 启动或运行失败：{err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// 在查询屏幕尺寸或执行 `SendInput` 前幂等启用 `PerMonitorV2` DPI 感知，与 PE 内嵌 `app.manifest` 构成双重保险。
///
/// 设计原因、约束与取舍：
/// - `nndesk-host.exe --worker` 由 `NNDeskHostService` 在交互会话中无窗口启动，不经过 GPUI 窗口初始化；
/// - 必须保证进程处于 `PerMonitorV2` 物理像素空间，消除 125%/150%/200% 缩放屏下 `GetSystemMetrics(SM_*VIRTUALSCREEN)`
///   返回 96 DPI 虚拟化逻辑尺寸而导致的抓屏与远程点击偏移。
#[cfg(windows)]
fn enable_per_monitor_v2_dpi_awareness() {
    const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetProcessDpiAwarenessContext(value: isize) -> i32;
    }

    // SAFETY: `-4isize` 是 Win32 标准 `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` 伪句柄常量，进程入口调用无竞态。
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// 初始化默认 `info` 级别（支持 `RUST_LOG` 覆写）的结构化日志订阅器。
fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}
