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
    nndesk_infrastructure::enable_per_monitor_dpi_awareness();

    if matches!(std::env::args().nth(1).as_deref(), Some("--version" | "-V")) {
        println!("nnDesk {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    nndesk_desktop::run();
}
