//! NNDesk 桌面端可执行入口，委托给 `nndesk_desktop::run()` 完成全链路组合与事件循环。
//!
//! @author kongweiguang

#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

/// 启动 NNDesk 桌面客户端与内置 P2P 被控端组合根；首行接入状态自愈看门狗早退入口，
/// 随后幂等锁定 `PerMonitorV2` DPI 感知并支持 `--version`/`-V` 快速输出版本供安装冒烟验证。
fn main() {
    nndesk_infrastructure::run_state_watchdog_and_exit_if_matched();
    nndesk_infrastructure::enable_per_monitor_dpi_awareness();

    match std::env::args().nth(1).as_deref() {
        Some("--version" | "-V") => {
            println!("nnDesk {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some("--help" | "-h") => {
            println!(
                "nnDesk {} - 跨平台低延迟点对点远程桌面客户端与被控端\n\n用法:\n  nnDesk [选项]\n\n选项:\n  -V, --version    输出版本号并退出\n  -h, --help       输出帮助说明并退出",
                env!("CARGO_PKG_VERSION")
            );
            return;
        }
        _ => {}
    }
    nndesk_desktop::run();
}
