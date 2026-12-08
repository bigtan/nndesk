//! NNDesk 桌面端应用内签名自更新管理器（`UpdateManager`）：
//! 负责编译期 Ed25519 公钥信任根校验、启动残留清理与延迟静默检查、
//! 后台清单拉取与验签、可取消的流式下载进度上报、隔离安全解压以及原子替换重启调度。
//!
//! 设计约束：
//! - 严格不在任何 `.await` 点跨协程持有 `std::sync::Mutex` 锁；
//! - 更新公钥通过编译期 `option_env!("NNDESK_UPDATE_PUBLIC_KEY_BASE64")` 注入，未注入时显式降级为
//!   `unavailable` 只读态，绝不伪造可用状态；
//! - 安装替换在后台阻塞线程中执行，失败时清空失效暂存载荷并切入 `UpdatePhase::Error` 反馈中文原因，绝不提前退出进程。
//!
//! @author kongweiguang

#[path = "update_manager_helpers.rs"]
mod helpers;

use std::{
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use chrono::Local;
use crossbeam_channel::Sender;
pub use helpers::{DownloadCancelHandle, apply_silent_check_release, is_silent_check_eligible};
use helpers::{
    MISSING_KEY_UNAVAILABLE_REASON, UpdateTrustConfig, build_initial_state, fetch_latest_release,
    phase_available,
};
use nndesk_application::{UpdatePhase, UpdateStatusSnapshot};
use nndesk_infrastructure::updater::{
    CurrentInstallKind, OFFICIAL_RELEASES_PAGE_URL, PreparedUpdatePayload, VerifiedUpdateRelease,
    apply_prepared_update_and_relaunch, build_updater_http_client, cleanup_stale_update_files,
    current_platform_key, detect_current_install_kind, download_and_verify_archive,
    open_url_in_browser, prepare_update_payload,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use crate::runtime::WindowCommand;

/// 编译期注入官方 Ed25519 更新签名公钥（Base64 编码 32 字节）所使用的环境变量名。
pub const UPDATE_PUBLIC_KEY_ENV: &str = "NNDESK_UPDATE_PUBLIC_KEY_BASE64";

/// 应用启动后首次后台静默检查更新的避让延迟（5 秒），避免与首屏渲染争抢资源。
pub const STARTUP_SILENT_CHECK_DELAY: Duration = Duration::from_secs(5);
/// 桌面端长期常驻托盘/后台时的周期性静默检查间隔（6 小时）。
pub const PERIODIC_SILENT_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const PROGRESS_NOTIFY_INTERVAL: Duration = Duration::from_millis(150);

/// 更新管理器内部状态机数据，仅在短临界区内读写，严禁跨 `.await` 持锁。
struct UpdateManagerState {
    snapshot: UpdateStatusSnapshot,
    available_release: Option<VerifiedUpdateRelease>,
    prepared_payload: Option<PreparedUpdatePayload>,
    download_cancel: Option<Arc<DownloadCancelHandle>>,
}

/// 桌面端应用内签名自更新管理器：向 `DesktopUiBridge` 提供纯同步查询与异步任务编排。
pub struct UpdateManager {
    updates_root: PathBuf,
    runtime_handle: tokio::runtime::Handle,
    window_cmd_tx: Sender<WindowCommand>,
    current_version: String,
    install_kind: CurrentInstallKind,
    trust_config: Option<UpdateTrustConfig>,
    background_cancel: CancellationToken,
    state: Mutex<UpdateManagerState>,
}

impl UpdateManager {
    /// 构造应用内更新管理器：探测运行态安装形态、解析编译期 Ed25519 公钥与平台键，
    /// 公钥未配置时进入不可用态，系统包管理器或只读挂载态进入只读提示态。
    pub fn new(
        updates_root: PathBuf,
        runtime_handle: tokio::runtime::Handle,
        window_cmd_tx: Sender<WindowCommand>,
    ) -> Arc<Self> {
        Self::new_with_public_key(
            updates_root,
            runtime_handle,
            window_cmd_tx,
            option_env!("NNDESK_UPDATE_PUBLIC_KEY_BASE64"),
        )
    }

    /// 按显式传入的 Base64 Ed25519 公钥构造更新管理器，供编译期环境注入与确定性集成测试共用同一信任根初始化路径。
    pub fn new_with_public_key(
        updates_root: PathBuf,
        runtime_handle: tokio::runtime::Handle,
        window_cmd_tx: Sender<WindowCommand>,
        raw_public_key: Option<&str>,
    ) -> Arc<Self> {
        let current_version = env!("CARGO_PKG_VERSION").to_owned();
        let install_kind = detect_current_install_kind();
        let (snapshot, trust_config) = build_initial_state(
            &current_version,
            raw_public_key,
            current_platform_key(),
            &install_kind,
        );
        Arc::new(Self {
            updates_root,
            runtime_handle,
            window_cmd_tx,
            current_version,
            install_kind,
            trust_config,
            background_cancel: CancellationToken::new(),
            state: Mutex::new(UpdateManagerState {
                snapshot,
                available_release: None,
                prepared_payload: None,
                download_cancel: None,
            }),
        })
    }

    /// 停止后台定时静默检查循环并取消在途更新包下载，供应用退出时无残留回收。
    pub fn shutdown(&self) {
        self.background_cancel.cancel();
        let _ = self.cancel_download();
    }

    /// 执行启动维护：清理历史 `.old` 备份与过期暂存目录，并在正式模式且已配置公钥时启动
    /// “延迟 5 秒首次静默检查 + 每 6 小时后台周期静默检查”循环。
    pub fn run_startup_maintenance(self: &Arc<Self>, enable_silent_check: bool) {
        cleanup_stale_update_files(&self.updates_root, std::env::current_exe().ok().as_deref());

        if !enable_silent_check {
            return;
        }
        let Some(trust) = self.trust_config.clone() else {
            return;
        };
        let current_version = self.current_version.clone();
        self.spawn_silent_check_loop_with(
            STARTUP_SILENT_CHECK_DELAY,
            PERIODIC_SILENT_CHECK_INTERVAL,
            move || {
                let trust = trust.clone();
                let current_version = current_version.clone();
                async move { fetch_latest_release(&trust, &current_version).await }
            },
        );
    }

    /// 启动受 `CancellationToken` 管控的后台静默更新检查循环：
    /// 首次等待 `initial_delay` 后执行检查，随后按 `periodic_interval` 固定间隔睡眠重检（避免系统休眠唤醒后并发突发请求）。
    pub fn spawn_silent_check_loop_with<F, Fut>(
        self: &Arc<Self>,
        initial_delay: Duration,
        periodic_interval: Duration,
        mut fetcher: F,
    ) where
        F: FnMut() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<Option<VerifiedUpdateRelease>, String>> + Send,
    {
        let manager = Arc::clone(self);
        let cancel = self.background_cancel.clone();
        self.runtime_handle.spawn(async move {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(initial_delay) => {}
            }
            manager.run_silent_check_iteration(&mut fetcher).await;

            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    () = tokio::time::sleep(periodic_interval) => {}
                }
                manager.run_silent_check_iteration(&mut fetcher).await;
            }
        });
    }

    /// 执行单轮无打扰后台静默探测：不切入 `Checking` 闪烁界面，网络异常仅记日志不打扰用户，发现更高版本时通知界面刷新。
    async fn run_silent_check_iteration<F, Fut>(&self, fetcher: &mut F)
    where
        F: FnMut() -> Fut + Send,
        Fut: std::future::Future<Output = Result<Option<VerifiedUpdateRelease>, String>> + Send,
    {
        if self.background_cancel.is_cancelled() {
            return;
        }
        {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if !state.snapshot.configured || !is_silent_check_eligible(&state.snapshot.phase) {
                return;
            }
        }

        match fetcher().await {
            Ok(Some(release)) => {
                if self.background_cancel.is_cancelled() {
                    return;
                }
                let release_ver = release.version.clone();
                let release_tag = release.release_tag.clone();
                let updated = {
                    let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    let state = &mut *guard;
                    apply_silent_check_release(
                        &mut state.snapshot.phase,
                        &mut state.available_release,
                        release,
                    )
                };
                if updated {
                    info!(
                        version = %release_ver,
                        release_tag = %release_tag,
                        "后台静默检查发现新版本"
                    );
                    self.notify_console_refresh();
                }
            }
            Ok(None) => {}
            Err(err) => {
                warn!("后台静默检查更新失败（保持原状态不打扰用户）：{err}");
            }
        }
    }

    /// 返回当前更新状态只读快照，供设置页与主控制台徽标轮询渲染。
    pub fn status_snapshot(&self) -> UpdateStatusSnapshot {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .snapshot
            .clone()
    }

    /// 触发一次异步签名清单检查：防重入，命中新版本切入 `Available`，已是最新切入 `UpToDate`，失败切入 `Error`。
    pub fn check_for_updates(self: &Arc<Self>) -> Result<(), String> {
        let Some(trust) = self.trust_config.clone() else {
            return Err(self.unavailable_reason_or_default());
        };

        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            match state.snapshot.phase {
                UpdatePhase::Checking => return Ok(()),
                UpdatePhase::Downloading { .. } => {
                    return Err("正在下载更新包，请等待下载完成或先取消下载".to_owned());
                }
                UpdatePhase::Installing { .. } => {
                    return Err("正在安装更新并准备重启，请稍候".to_owned());
                }
                _ => {
                    state.snapshot.phase = UpdatePhase::Checking;
                    state.available_release = None;
                    state.prepared_payload = None;
                }
            }
        }

        let manager = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let outcome = fetch_latest_release(&trust, &manager.current_version).await;
            {
                let mut state = manager.state.lock().unwrap_or_else(|p| p.into_inner());
                match outcome {
                    Ok(Some(release)) => {
                        info!(
                            version = %release.version,
                            release_tag = %release.release_tag,
                            "检查更新命中新版本"
                        );
                        state.snapshot.phase = phase_available(&release);
                        state.available_release = Some(release);
                        state.prepared_payload = None;
                    }
                    Ok(None) => {
                        let checked_at = Local::now().format("%H:%M:%S").to_string();
                        state.available_release = None;
                        state.prepared_payload = None;
                        state.snapshot.phase = UpdatePhase::UpToDate { checked_at };
                    }
                    Err(message) => {
                        warn!("检查应用更新失败：{message}");
                        state.snapshot.phase = UpdatePhase::Error { message };
                    }
                }
            }
            manager.notify_console_refresh();
        });
        Ok(())
    }

    /// 启动已命中版本的后台流式下载、SHA-256 校验与安装载荷预备，实时刷新字节进度并支持毫秒级取消。
    pub fn download_update(self: &Arc<Self>) -> Result<(), String> {
        if let Some(reason) = self.install_kind.manual_update_reason() {
            return Err(reason.to_owned());
        }

        let (release, cancel_handle) = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            match state.snapshot.phase {
                UpdatePhase::Downloading { .. } | UpdatePhase::ReadyToInstall { .. } => {
                    return Ok(());
                }
                UpdatePhase::Checking => {
                    return Err("正在检查更新，请稍后再下载".to_owned());
                }
                UpdatePhase::Installing { .. } => {
                    return Err("正在安装更新并准备重启，请稍候".to_owned());
                }
                _ => {}
            }

            let Some(release) = state.available_release.clone() else {
                return Err("当前暂无可下载的新版本，请先检查更新".to_owned());
            };
            let cancel_handle = DownloadCancelHandle::new();
            state.download_cancel = Some(Arc::clone(&cancel_handle));
            state.prepared_payload = None;
            state.snapshot.phase = UpdatePhase::Downloading {
                version: release.version.clone(),
                received_bytes: 0,
                total_bytes: release.size_bytes,
            };
            (release, cancel_handle)
        };

        let manager = Arc::clone(self);
        let run_staging_root = self
            .updates_root
            .join("staging")
            .join(format!("run-{}", Uuid::new_v4()));
        self.runtime_handle.spawn(async move {
            if cancel_handle.is_cancelled() {
                return;
            }
            let client = match build_updater_http_client(true) {
                Ok(client) => client,
                Err(err) => {
                    manager.finish_download_error(&cancel_handle, &release, err.to_string());
                    return;
                }
            };

            let progress_manager = Arc::clone(&manager);
            let progress_handle = Arc::clone(&cancel_handle);
            let progress_version = release.version.clone();
            let mut last_notify = Instant::now()
                .checked_sub(PROGRESS_NOTIFY_INTERVAL)
                .unwrap_or_else(Instant::now);
            let download_fut = download_and_verify_archive(
                &client,
                &release,
                &run_staging_root,
                Arc::clone(&cancel_handle.flag),
                move |received_bytes, total_bytes| {
                    let updated = {
                        let mut state = progress_manager
                            .state
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        if is_active_download(&state, &progress_handle)
                            && matches!(state.snapshot.phase, UpdatePhase::Downloading { .. })
                        {
                            state.snapshot.phase = UpdatePhase::Downloading {
                                version: progress_version.clone(),
                                received_bytes,
                                total_bytes,
                            };
                            true
                        } else {
                            false
                        }
                    };
                    if updated
                        && (received_bytes >= total_bytes
                            || last_notify.elapsed() >= PROGRESS_NOTIFY_INTERVAL)
                    {
                        last_notify = Instant::now();
                        progress_manager.notify_console_refresh();
                    }
                },
            );

            // 监听电平触发取消令牌：即使在进入 select! 前已取消也立即命中，避免干等 60s 读取超时。
            let download_res = tokio::select! {
                biased;
                () = cancel_handle.cancelled() => {
                    let _ = fs::remove_dir_all(&run_staging_root);
                    manager.restore_available_after_cancel(&cancel_handle, &release);
                    return;
                }
                res = download_fut => res,
            };

            let (_staging_dir, archive_path) = match download_res {
                Ok(paths) => paths,
                Err(err) => {
                    let _ = fs::remove_dir_all(&run_staging_root);
                    manager.finish_download_error(&cancel_handle, &release, err.to_string());
                    return;
                }
            };

            if cancel_handle.is_cancelled() {
                let _ = fs::remove_dir_all(&run_staging_root);
                manager.restore_available_after_cancel(&cancel_handle, &release);
                return;
            }

            let release_for_prepare = release.clone();
            let staging_dir_for_prepare = run_staging_root.clone();
            let prepare_res = tokio::task::spawn_blocking(move || {
                prepare_update_payload(
                    &archive_path,
                    &release_for_prepare,
                    &staging_dir_for_prepare,
                )
            })
            .await;

            match prepare_res {
                Ok(Ok(payload)) => {
                    if cancel_handle.is_cancelled() {
                        let _ = fs::remove_dir_all(&run_staging_root);
                        manager.restore_available_after_cancel(&cancel_handle, &release);
                        return;
                    }
                    let committed = {
                        let mut state = manager.state.lock().unwrap_or_else(|p| p.into_inner());
                        if is_active_download(&state, &cancel_handle) {
                            info!(
                                version = %payload.version(),
                                release_tag = %payload.release_tag(),
                                "更新包下载校验与安装预检完成，等待用户确认重启安装"
                            );
                            state.download_cancel = None;
                            state.snapshot.phase = UpdatePhase::ReadyToInstall {
                                version: payload.version().to_owned(),
                                release_tag: payload.release_tag().to_owned(),
                                notes: release.notes.clone(),
                            };
                            state.prepared_payload = Some(payload);
                            true
                        } else {
                            false
                        }
                    };
                    if committed {
                        manager.notify_console_refresh();
                    } else {
                        let _ = fs::remove_dir_all(&run_staging_root);
                    }
                }
                Ok(Err(err)) => {
                    let _ = fs::remove_dir_all(&run_staging_root);
                    manager.finish_download_error(&cancel_handle, &release, err.to_string());
                }
                Err(join_err) => {
                    let _ = fs::remove_dir_all(&run_staging_root);
                    manager.finish_download_error(
                        &cancel_handle,
                        &release,
                        format!("校验更新包后台任务异常终止：{join_err}"),
                    );
                }
            }
        });
        Ok(())
    }

    /// 立即置位并唤醒取消信号，毫秒级中断挂起中的网络流并同步恢复至 `Available` 状态。
    pub fn cancel_download(&self) -> Result<(), String> {
        let notify_refresh = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(cancel_handle) = state.download_cancel.take() {
                cancel_handle.trigger();
                if let Some(release) = state.available_release.clone()
                    && matches!(state.snapshot.phase, UpdatePhase::Downloading { .. })
                {
                    info!(version = %release.version, "用户已取消更新包下载，立即恢复为可下载状态");
                    state.prepared_payload = None;
                    state.snapshot.phase = phase_available(&release);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if notify_refresh {
            self.notify_console_refresh();
        }
        Ok(())
    }

    /// 在后台阻塞线程池中应用已校验更新载荷，完成后通知主窗口优雅退出；
    /// 避免 macOS/Linux 大文件替换阻塞 UI 线程，失败时恢复错误反馈且绝不提前退出进程。
    pub fn install_and_restart(self: &Arc<Self>) -> Result<(), String> {
        if let Some(reason) = self.install_kind.manual_update_reason() {
            return Err(reason.to_owned());
        }

        let current_exe = std::env::current_exe().map_err(|err| {
            format!("无法获取当前程序可执行文件路径，请前往发布页手动更新：{err}")
        })?;

        let payload = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            match state.snapshot.phase {
                UpdatePhase::Installing { .. } => return Ok(()),
                UpdatePhase::ReadyToInstall { .. } => {}
                _ => {
                    return Err("当前暂无已就绪的更新包，请先完成下载与校验".to_owned());
                }
            }
            let Some(payload) = state.prepared_payload.clone() else {
                return Err("当前暂无已就绪的更新包，请先完成下载与校验".to_owned());
            };
            state.snapshot.phase = UpdatePhase::Installing {
                version: payload.version().to_owned(),
            };
            payload
        };

        let manager = Arc::clone(self);
        let install_kind = self.install_kind.clone();
        let updates_root = self.updates_root.clone();
        let version = payload.version().to_owned();
        let payload_staging_dir = payload.staging_dir().to_path_buf();
        self.runtime_handle.spawn(async move {
            let apply_res = tokio::task::spawn_blocking(move || {
                apply_prepared_update_and_relaunch(
                    &payload,
                    &current_exe,
                    &install_kind,
                    &updates_root,
                )
            })
            .await;

            // 仅在安装交接失败时回收暂存目录；若已成功交接仅退出通知失败，绝不删掉后台脚本正在使用的安装器。
            let (err_message, should_cleanup_staging) = match apply_res {
                Ok(Ok(())) => {
                    info!(
                        version = %version,
                        "更新替换与新版重启调度成功，正在请求应用主循环优雅退出"
                    );
                    match manager.window_cmd_tx.send(WindowCommand::QuitApplication) {
                        Ok(()) => return,
                        Err(err) => {
                            warn!("通知应用主循环优雅退出失败：{err}");
                            (
                                format!("已准备更新但通知应用退出失败，请手动重启 nnDesk：{err}"),
                                false,
                            )
                        }
                    }
                }
                Ok(Err(err)) => {
                    warn!("应用更新包并拉起新版失败：{err}");
                    (err.to_string(), true)
                }
                Err(join_err) => {
                    warn!("执行更新安装后台任务异常终止：{join_err}");
                    (format!("执行更新安装任务异常终止：{join_err}"), true)
                }
            };

            if should_cleanup_staging {
                let _ = fs::remove_dir_all(&payload_staging_dir);
            }
            {
                let mut state = manager.state.lock().unwrap_or_else(|p| p.into_inner());
                state.prepared_payload = None;
                state.snapshot.phase = UpdatePhase::Error {
                    message: err_message,
                };
            }
            manager.notify_console_refresh();
        });
        Ok(())
    }

    /// 调用系统默认浏览器打开官方 GitHub Releases 页面作为手动更新兜底入口。
    pub fn open_releases_page(&self) -> Result<(), String> {
        open_url_in_browser(OFFICIAL_RELEASES_PAGE_URL).map_err(|err| err.to_string())
    }

    /// 推送主控制台状态快照刷新命令，使更新进度与阶段切换实时落到界面。
    fn notify_console_refresh(&self) {
        let _ = self
            .window_cmd_tx
            .send(WindowCommand::RefreshConsoleSnapshots);
    }

    /// 读取不可用态提示文案，确保未配置公钥或非支持平台时向 UI 返回明确中文说明。
    fn unavailable_reason_or_default(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .snapshot
            .unavailable_reason
            .clone()
            .unwrap_or_else(|| MISSING_KEY_UNAVAILABLE_REASON.to_owned())
    }

    /// 依据活跃世代令牌与取消标记区分旧任务残留、主动取消与真实错误，更新内部状态机。
    fn finish_download_error(
        &self,
        cancel_handle: &Arc<DownloadCancelHandle>,
        release: &VerifiedUpdateRelease,
        message: String,
    ) {
        if cancel_handle.is_cancelled() {
            self.restore_available_after_cancel(cancel_handle, release);
            return;
        }
        let updated = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if !is_active_download(&state, cancel_handle) {
                return;
            }
            warn!(version = %release.version, "更新包下载或校验失败：{message}");
            state.download_cancel = None;
            state.prepared_payload = None;
            state.available_release = Some(release.clone());
            state.snapshot.phase = UpdatePhase::Error { message };
            true
        };
        if updated {
            self.notify_console_refresh();
        }
    }

    /// 用户取消下载后清除对应活跃句柄并恢复到可再次下载的 `Available` 状态（绝不覆写新一轮下载）。
    fn restore_available_after_cancel(
        &self,
        cancel_handle: &Arc<DownloadCancelHandle>,
        release: &VerifiedUpdateRelease,
    ) {
        let updated = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if !is_active_download(&state, cancel_handle) {
                return;
            }
            info!(version = %release.version, "用户已取消更新包下载，恢复为可下载状态");
            state.download_cancel = None;
            state.prepared_payload = None;
            state.available_release = Some(release.clone());
            state.snapshot.phase = phase_available(release);
            true
        };
        if updated {
            self.notify_console_refresh();
        }
    }
}

/// 校验指定取消句柄是否仍为当前活跃下载任务，防止取消后立刻重下时旧任务收尾覆盖新状态。
fn is_active_download(state: &UpdateManagerState, handle: &Arc<DownloadCancelHandle>) -> bool {
    state
        .download_cancel
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, handle))
}
