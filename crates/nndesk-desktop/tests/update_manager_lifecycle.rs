//! `UpdateManager` 生命周期与取消令牌外置回归测试：
//! 验证 `DownloadCancelHandle` 电平触发绝不丢唤醒，以及 `install_and_restart` 阶段守卫与取消幂等性。
//!
//! @author kongweiguang

use std::time::Duration;

use crossbeam_channel::unbounded;
use nndesk_desktop::update_manager::{DownloadCancelHandle, UpdateManager};

#[tokio::test]
async fn download_cancel_handle_is_level_triggered_without_lost_wakeup() {
    // 先触发取消再进入 await，必须立即就绪而绝不挂起等待。
    let pre_triggered = DownloadCancelHandle::new();
    pre_triggered.trigger();
    assert!(pre_triggered.is_cancelled());
    tokio::time::timeout(Duration::from_millis(200), pre_triggered.cancelled())
        .await
        .expect("pre-triggered cancel handle must resolve immediately");

    // 先进入 await 再从另一任务触发取消，同样必须立即唤醒。
    let live = DownloadCancelHandle::new();
    let live_clone = live.clone();
    let waker = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(15)).await;
        live_clone.trigger();
    });
    tokio::time::timeout(Duration::from_secs(1), live.cancelled())
        .await
        .expect("live cancel handle must wake on trigger");
    waker.await.expect("waker join");
    assert!(live.is_cancelled());
}

#[tokio::test]
async fn update_manager_guards_install_before_ready_and_keeps_cancel_idempotent() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (tx, rx) = unbounded();
    let manager = UpdateManager::new(
        temp.path().join("updates"),
        tokio::runtime::Handle::current(),
        tx,
    );

    // 未进入 ReadyToInstall 前严禁触发安装或发送退出指令。
    assert!(manager.install_and_restart().is_err());
    assert!(
        rx.try_recv().is_err(),
        "拒绝安装时不得发送 QuitApplication 或无关窗口指令"
    );

    // 空闲态调用取消下载必须安全幂等。
    manager
        .cancel_download()
        .expect("idle cancel_download must be idempotent");
}
