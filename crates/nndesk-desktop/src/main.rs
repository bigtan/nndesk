//! NNDesk 桌面端可执行入口，委托给 `nndesk_desktop::run()` 完成全链路组合与事件循环。
//!
//! @author kongweiguang

#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

/// 启动 NNDesk 桌面客户端与内置 P2P 被控端组合根；在进程入口幂等锁定 `PerMonitorV2` DPI 感知，
/// 并支持 `--version`/`-V` 快速输出版本供安装冒烟验证。
fn main() {
    #[cfg(windows)]
    enable_per_monitor_v2_dpi_awareness();

    if matches!(std::env::args().nth(1).as_deref(), Some("--version" | "-V")) {
        println!("nnDesk {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    nndesk_desktop::run();
}

/// 在创建任何线程或窗口前幂等设置进程为 `PerMonitorV2` DPI 感知，作为 PE 内嵌清单的运行时双重保险。
///
/// 设计原因、约束与取舍：
/// - 若进程已由内嵌 `app.manifest` 激活 `PerMonitorV2`，Win32 `SetProcessDpiAwarenessContext` 幂等安全返回；
/// - 若在特殊开发加载器或未带清单的调试环境下启动，可在首次调用 `GetSystemMetrics` / GPUI 建窗前解除 96 DPI 虚拟化。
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
