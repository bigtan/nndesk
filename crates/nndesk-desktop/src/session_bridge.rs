//! 远程桌面会话窗口命令桥接实现（`DesktopSessionBridge`）：
//! 将 `nndesk-ui::SessionCommandBridge` 全部同步交互桥接到 `LiveViewerSession` 的真实异步用例，
//! 涵盖顺序化断开自动锁屏、统一文件传输追踪、窗口聚焦联动与如实能力反馈。
//!
//! @author kongweiguang

use std::{
    fs,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, ThreadId},
    time::Duration,
};

use chrono::Utc;
use crossbeam_channel::Sender;
use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use nndesk_application::{
    BulkChannelKind, ControlMessage, IdrReason, ReliableInputEvent, RemotePowerAction,
    ShutdownDeadline, ports::media::VirtualDisplaySpec,
};
use nndesk_domain::StreamProfile;
use nndesk_ui::{MacKeyMapping, SessionCommandBridge, SystemControlAck};
use tokio::sync::mpsc;
use tracing::warn;

use crate::{
    runtime::WindowCommand, transfer_manager::TransferManager, viewer_session::LiveViewerSession,
};

/// 单会话 FIFO 可靠输入队列深度上限：根治多线程 `tokio::spawn` 乱序卡键并防止极端拥塞下无界积压。
const RELIABLE_INPUT_QUEUE_CAPACITY: usize = 512;

/// Windows `ShowCursor` 幂等归零对齐循环上限，防止极端驱动状态导致无限循环。
#[cfg(windows)]
const MAX_SHOW_CURSOR_ITERS: u32 = 32;

/// 进程级当前要求隐藏本地系统光标的会话持有者计数：多会话并行时仅在 `0 <-> 1` 边缘切换系统光标。
static HIDDEN_CURSOR_OWNERS: AtomicUsize = AtomicUsize::new(0);

/// 记录当前进程已向操作系统实际下发的系统光标隐藏态，避免跨线程异步同步乱序导致重复调用或计数漂移。
static OS_CURSOR_HIDDEN_APPLIED: AtomicBool = AtomicBool::new(false);

/// 记录 GPUI 前台主线程 ID，用于在 Windows 跨线程 Drop 会话时将 `ShowCursor` 恢复投递回主线程执行。
static GUI_THREAD_ID: Mutex<Option<ThreadId>> = Mutex::new(None);

/// 记录当前线程为 GPUI 主 UI 线程（在 `run_native_windows` 入口调用）。
pub fn record_gui_thread() {
    *GUI_THREAD_ID.lock().unwrap_or_else(|p| p.into_inner()) = Some(thread::current().id());
}

/// 判断当前线程是否属于已登记的 GPUI 主 UI 线程；若尚未登记（如纯后台单元测试），默认返回 `true`。
pub fn is_gui_thread() -> bool {
    match *GUI_THREAD_ID.lock().unwrap_or_else(|p| p.into_inner()) {
        Some(gui_id) => thread::current().id() == gui_id,
        None => true,
    }
}

/// 返回当前进程级正在隐藏本地系统光标的活跃会话数量（用于状态校验与多会话回归测试）。
pub fn hidden_cursor_owner_count() -> usize {
    HIDDEN_CURSOR_OWNERS.load(Ordering::Acquire)
}

/// 在 GPUI 主线程依据进程级 `HIDDEN_CURSOR_OWNERS` 幂等对齐本地系统光标可见性。
pub fn sync_system_cursor_visibility() {
    let should_hide = HIDDEN_CURSOR_OWNERS.load(Ordering::Acquire) > 0;
    let prev_applied = OS_CURSOR_HIDDEN_APPLIED.swap(should_hide, Ordering::AcqRel);
    if prev_applied != should_hide {
        os_cursor::set_system_cursor_visible(!should_hide);
    }
}

/// 原子递减进程级光标隐藏持有者计数并返回递减前数值，使用饱和减法防止任何异常下溢。
fn decrement_hidden_cursor_owners() -> usize {
    HIDDEN_CURSOR_OWNERS
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            Some(current.saturating_sub(1))
        })
        .unwrap_or(0)
}

/// 单会话串行可靠输入泵投递条目（保序派发按键/点击/滚轮与 `ReleaseAllModifiers`）。
enum ReliableInputQueueItem {
    Input(ReliableInputEvent),
    ReleaseAllModifiers,
}

/// 实现 `SessionCommandBridge`，驱动单会话 FIFO 可靠输入泵、Datagram、文件上传、截屏、诊断导出与窗口联动。
pub struct DesktopSessionBridge {
    session: Arc<LiveViewerSession>,
    window_cmd_tx: Option<Sender<WindowCommand>>,
    transfer_manager: Option<Arc<TransferManager>>,
    reliable_input_tx: mpsc::Sender<ReliableInputQueueItem>,
    pending_release_all: Arc<AtomicBool>,
    local_cursor_hidden: AtomicBool,
    local_display_probed: AtomicBool,
}

impl DesktopSessionBridge {
    /// 绑定指定 `LiveViewerSession` 创建独立命令桥接句柄（常用于无窗口 E2E 测试）。
    pub fn new(session: Arc<LiveViewerSession>) -> Arc<Self> {
        Self::build(session, None, None)
    }

    /// 绑定桌面组合根窗口命令通道与文件传输追踪器，打通会话窗与主控台抽屉/速率联动。
    pub fn with_desktop_hooks(
        session: Arc<LiveViewerSession>,
        window_cmd_tx: Sender<WindowCommand>,
        transfer_manager: Arc<TransferManager>,
    ) -> Arc<Self> {
        Self::build(session, Some(window_cmd_tx), Some(transfer_manager))
    }

    /// 内部统一构造器：为当前会话拉起唯一有界 FIFO 可靠输入串行泵，100% 杜绝并发乱序卡键。
    fn build(
        session: Arc<LiveViewerSession>,
        window_cmd_tx: Option<Sender<WindowCommand>>,
        transfer_manager: Option<Arc<TransferManager>>,
    ) -> Arc<Self> {
        let (tx, mut rx) = mpsc::channel::<ReliableInputQueueItem>(RELIABLE_INPUT_QUEUE_CAPACITY);
        let pending_release_all = Arc::new(AtomicBool::new(false));
        let orch = Arc::clone(&session.orchestrator);
        let release_flag = Arc::clone(&pending_release_all);
        session.runtime.spawn(async move {
            while let Some(item) = rx.recv().await {
                match item {
                    ReliableInputQueueItem::Input(event) => {
                        if let Err(err) = orch.send_reliable_input(event).await {
                            warn!("串行 FIFO 泵发送可靠输入事件失败：{err}");
                        }
                    }
                    ReliableInputQueueItem::ReleaseAllModifiers => {
                        release_flag.store(false, Ordering::Release);
                        let _ = orch.release_all_modifiers().await;
                    }
                }
                if release_flag.swap(false, Ordering::AcqRel) {
                    let _ = orch.release_all_modifiers().await;
                }
            }
            if release_flag.swap(false, Ordering::AcqRel) {
                let _ = orch.release_all_modifiers().await;
            }
        });

        Arc::new(Self {
            session,
            window_cmd_tx,
            transfer_manager,
            reliable_input_tx: tx,
            pending_release_all,
            local_cursor_hidden: AtomicBool::new(false),
            local_display_probed: AtomicBool::new(false),
        })
    }

    /// 返回当前是否已由本会话隐藏本地系统光标（用于单元测试与状态校验）。
    pub fn is_local_cursor_hidden(&self) -> bool {
        self.local_cursor_hidden.load(Ordering::Acquire)
    }

    /// 若当前处于非 GPUI 主线程且持有窗口命令发送端，则投递 `SyncSystemCursorVisibility` 到主线程执行；
    /// 否则直接在当前线程幂等对齐系统光标可见性。
    fn apply_or_dispatch_cursor_visibility(&self) {
        if !is_gui_thread()
            && let Some(tx) = &self.window_cmd_tx
            && tx.send(WindowCommand::SyncSystemCursorVisibility).is_ok()
        {
            return;
        }
        sync_system_cursor_visibility();
    }

    /// 归还当前会话持有的进程级光标隐藏计数，并在计数归零时触发系统光标恢复。
    fn release_hidden_cursor_owner(&self) {
        let prev_owners = decrement_hidden_cursor_owners();
        if prev_owners == 1 {
            self.apply_or_dispatch_cursor_visibility();
        }
    }

    /// 异步派发一条不阻塞 GPUI 前台渲染线程的控制指令，并在失败时写入诊断日志。
    fn spawn_control(&self, message: ControlMessage, label: &'static str) -> Result<(), String> {
        let transport = self
            .session
            .active_transport()
            .ok_or_else(|| "当前会话尚未建立连接".to_owned())?;
        self.session.runtime.spawn(async move {
            if let Err(err) = transport.send_control(&message).await {
                warn!(action = label, "发送会话控制消息失败：{err}");
            }
        });
        Ok(())
    }
}

impl Drop for DesktopSessionBridge {
    /// 销毁会话桥接时归还进程级光标隐藏引用计数；若在非 GPUI 主线程使计数归零，则通过 `window_cmd_tx`
    /// 投递 `WindowCommand::SyncSystemCursorVisibility` 回到主线程执行 `ShowCursor` 恢复，根治跨线程隐身。
    fn drop(&mut self) {
        if self.local_cursor_hidden.swap(false, Ordering::AcqRel) {
            self.release_hidden_cursor_owner();
        }
    }
}

impl SessionCommandBridge for DesktopSessionBridge {
    fn send_reliable_input(&self, event: ReliableInputEvent) -> Result<(), String> {
        self.reliable_input_tx
            .try_send(ReliableInputQueueItem::Input(event))
            .map_err(|_| "可靠输入发送队列已满或会话已关闭".to_owned())
    }

    fn send_mouse_move(&self, display_id: u16, x_norm: u16, y_norm: u16) -> Result<(), String> {
        let orch = Arc::clone(&self.session.orchestrator);
        self.session.runtime.spawn(async move {
            let _ = orch.send_mouse_move(display_id, x_norm, y_norm).await;
        });
        Ok(())
    }

    fn send_mouse_relative(&self, dx: i16, dy: i16) -> Result<(), String> {
        let orch = Arc::clone(&self.session.orchestrator);
        self.session.runtime.spawn(async move {
            let _ = orch.send_mouse_relative(dx, dy).await;
        });
        Ok(())
    }

    fn release_all_modifiers(&self) -> Result<(), String> {
        match self
            .reliable_input_tx
            .try_send(ReliableInputQueueItem::ReleaseAllModifiers)
        {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                // 队列满时通过原子标记保障防卡键指令绝不丢失。
                self.pending_release_all.store(true, Ordering::Release);
                Ok(())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err("可靠输入发送通道已关闭".to_owned()),
        }
    }

    fn switch_display(&self, display_id: u16) -> Result<(), String> {
        let orch = Arc::clone(&self.session.orchestrator);
        self.session.runtime.spawn(async move {
            if let Err(err) = orch.switch_display(display_id).await {
                warn!(display_id, "切换远端显示器失败：{err}");
            }
        });
        Ok(())
    }

    fn request_virtual_display(&self, spec: VirtualDisplaySpec) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::RequestVirtualDisplay {
                width: spec.width,
                height: spec.height,
                refresh_hz: spec.refresh_hz,
                make_primary: spec.make_primary,
            },
            "request_virtual_display",
        )
    }

    fn restore_physical_displays(&self) -> Result<(), String> {
        self.spawn_control(ControlMessage::RestoreDisplays, "restore_physical_displays")
    }

    fn update_profile(&self, profile: StreamProfile) -> Result<(), String> {
        profile.validate().map_err(|err| err.to_string())?;
        self.session.remember_profile(profile.clone());
        let orch = Arc::clone(&self.session.orchestrator);
        self.session.runtime.spawn(async move {
            if let Err(err) = orch.update_profile_hot(profile).await {
                warn!("热切换串流画质档位失败：{err}");
            }
        });
        Ok(())
    }

    fn request_idr(&self, reason: IdrReason) -> Result<(), String> {
        let orch = Arc::clone(&self.session.orchestrator);
        self.session.runtime.spawn(async move {
            if let Err(err) = orch.request_idr(reason).await {
                warn!("请求远端 IDR 关键帧失败：{err}");
            }
        });
        Ok(())
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::PrivacyScreen { enabled },
            "set_privacy_screen",
        )
    }

    fn set_lock_remote_input(&self, locked: bool) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::LockRemoteInput { locked },
            "set_lock_remote_input",
        )
    }

    fn set_host_muted(&self, muted: bool) -> Result<(), String> {
        let transport = self
            .session
            .active_transport()
            .ok_or_else(|| "当前会话尚未建立连接".to_owned())?;
        self.session.begin_host_mute_request(muted);
        let session = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = transport
                .send_control(&ControlMessage::MuteHostAudio { muted })
                .await
            {
                warn!(action = "set_host_muted", "发送会话控制消息失败：{err}");
                session.apply_host_mute_ack(false);
            }
        });
        Ok(())
    }

    fn set_mic_passthrough(&self, enabled: bool) -> Result<(), String> {
        if enabled {
            self.session.mic_passthrough.store(false, Ordering::Relaxed);
            return Err("当前版本暂未建立反向麦克风采集流，已保持关闭状态".to_owned());
        }
        self.session.mic_passthrough.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn set_always_on_top(&self, enabled: bool) -> Result<(), String> {
        if enabled {
            return Err("当前 GPUI 窗口后端暂不支持运行期动态切换置顶状态".to_owned());
        }
        Ok(())
    }

    fn send_power_action(&self, action: RemotePowerAction) -> Result<(), String> {
        self.spawn_control(ControlMessage::PowerAction(action), "send_power_action")
    }

    fn capture_screenshot(&self) -> Result<String, String> {
        let frame = self
            .session
            .last_frame_snapshot()
            .ok_or_else(|| "尚未收到可截取的远端桌面画面".to_owned())?;
        let dir = self.session.diagnostics_dir.join("screenshots");
        fs::create_dir_all(&dir).map_err(|err| format!("创建截屏目录失败：{err}"))?;
        let filename = format!("nndesk-{}.png", Utc::now().format("%Y%m%d-%H%M%S"));
        let path = dir.join(&filename);
        let mut rgba = Vec::with_capacity((frame.width * frame.height * 4) as usize);
        let stride = frame.stride as usize;
        let row_bytes = (frame.width * 4) as usize;
        for row in 0..frame.height as usize {
            let start = row * stride;
            let end = start + row_bytes;
            if end > frame.data.len() {
                return Err("当前画面缓冲区长度不足，无法编码 PNG".to_owned());
            }
            for px in frame.data[start..end].as_chunks::<4>().0 {
                rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        }
        let mut png_bytes = Vec::new();
        PngEncoder::new(&mut png_bytes)
            .write_image(&rgba, frame.width, frame.height, ExtendedColorType::Rgba8)
            .map_err(|err| format!("编码 PNG 截屏失败：{err}"))?;
        fs::write(&path, &png_bytes).map_err(|err| format!("保存截屏文件失败：{err}"))?;
        Ok(format!("截屏已保存至 {}", path.display()))
    }

    fn export_diagnostics(&self) -> Result<String, String> {
        let dir = self.session.diagnostics_dir.join("diagnostics");
        fs::create_dir_all(&dir).map_err(|err| format!("创建诊断目录失败：{err}"))?;
        let snap = self.session.snapshot();
        let report = serde_json::json!({
            "exported_at": Utc::now().to_rfc3339(),
            "device_name": self.session.device_name,
            "session_id": snap.session_id.to_string(),
            "generation": snap.generation.0,
            "phase": format!("{:?}", snap.phase),
            "access_mode": format!("{:?}", snap.access_mode),
            "telemetry": snap.telemetry,
            "displays": snap.displays,
            "last_error": snap.last_error,
        });
        let path = dir.join(format!(
            "nndesk-diag-{}.json",
            Utc::now().format("%Y%m%d-%H%M%S")
        ));
        let content = serde_json::to_string_pretty(&report)
            .map_err(|err| format!("序列化诊断报告失败：{err}"))?;
        fs::write(&path, content).map_err(|err| format!("写入诊断报告失败：{err}"))?;
        Ok(format!("诊断日志已导出至 {}", path.display()))
    }

    fn upload_dropped_files(&self, paths: Vec<String>) -> Result<(), String> {
        if paths.is_empty() {
            return Err("未提供待上传的本地文件路径".to_owned());
        }
        let transport = self
            .session
            .active_transport()
            .ok_or_else(|| "会话未连接，无法上传文件".to_owned())?;
        if let Some(mgr) = &self.transfer_manager {
            let endpoint_id = self.session.snapshot().target_endpoint.as_str().to_owned();
            mgr.spawn_uploads(
                &self.session.runtime,
                transport,
                self.session.device_id(),
                endpoint_id,
                paths,
            );
            return Ok(());
        }

        self.session.runtime.spawn(async move {
            let cancel_flag = Arc::new(AtomicBool::new(false));
            for local_path in paths {
                let file_name = Path::new(&local_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("upload.bin")
                    .to_owned();
                if let Ok(stream) = transport
                    .open_bulk_stream(BulkChannelKind::FileTransfer)
                    .await
                {
                    let _ = crate::transfer_manager::upload_file_streaming(
                        &*stream,
                        Path::new(&local_path),
                        file_name,
                        &cancel_flag,
                        |_| {},
                    )
                    .await;
                    let _ = stream.close().await;
                }
            }
        });
        Ok(())
    }

    fn open_file_transfer(&self) -> Result<(), String> {
        if let Some(tx) = &self.window_cmd_tx {
            let _ = tx.send(WindowCommand::OpenConsoleFileDrawer {
                device_id: self.session.device_id(),
            });
            return Ok(());
        }
        Err("当前会话未挂载主控制台窗口".to_owned())
    }

    fn open_port_forward(&self) -> Result<(), String> {
        if let Some(tx) = &self.window_cmd_tx {
            let _ = tx.send(WindowCommand::OpenConsolePortForwardDrawer {
                device_id: self.session.device_id(),
            });
            return Ok(());
        }
        Err("当前会话未挂载主控制台窗口".to_owned())
    }

    fn open_remote_terminal(&self) -> Result<(), String> {
        Err("当前桌面版暂未内置交互式终端窗口，可使用 Plane 3 TCP 端口映射连接远端 SSH".to_owned())
    }

    fn reconnect(&self) -> Result<(), String> {
        let session = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(25));
            if let Err(err) = session
                .reconnect_and_restart("user requested reconnect", deadline)
                .await
            {
                warn!("主控端手动重连失败：{err}");
            }
        });
        Ok(())
    }

    fn disconnect(&self, reason: &str) -> Result<(), String> {
        let session = Arc::clone(&self.session);
        let reason = reason.to_owned();
        self.session.runtime.spawn(async move {
            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(4));
            if let Err(err) = session.disconnect_and_stop(&reason, deadline).await {
                warn!("主控端优雅断开失败：{err}");
            }
        });
        Ok(())
    }

    /// 顺序执行“先发送锁屏指令并等待写完，再执行优雅断开”，彻底消除先关流导致锁屏丢失的竞态。
    fn disconnect_with_auto_lock(&self, lock_before_disconnect: bool) -> Result<(), String> {
        let session = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if lock_before_disconnect && let Some(transport) = session.active_transport() {
                let _ = tokio::time::timeout(
                    Duration::from_millis(1500),
                    transport
                        .send_control(&ControlMessage::PowerAction(RemotePowerAction::LockScreen)),
                )
                .await;
            }
            let reason = if lock_before_disconnect {
                "用户断开会话并自动锁屏"
            } else {
                "用户主动退出远控"
            };
            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(4));
            if let Err(err) = session.disconnect_and_stop(reason, deadline).await {
                warn!("主控端自动锁屏并断开失败：{err}");
            }
        });
        Ok(())
    }

    fn local_display_spec(&self) -> Option<VirtualDisplaySpec> {
        if let Some(spec) = self.session.local_display_spec() {
            return Some(spec);
        }
        if self.local_display_probed.swap(true, Ordering::AcqRel) {
            return None;
        }
        let displays = nndesk_media::CaptureFactory::enumerate_displays().ok()?;
        let primary = displays
            .iter()
            .find(|d| d.is_primary)
            .or_else(|| displays.first())?;
        if primary.width == 0 || primary.height == 0 {
            return None;
        }
        let spec = VirtualDisplaySpec {
            width: primary.width,
            height: primary.height,
            refresh_hz: primary.refresh_hz.max(30),
            make_primary: true,
        };
        // 首次探测后写回会话缓存，避免后续 UI 渲染或热路径反复触发硬件显示器枚举。
        self.session.set_local_display_spec(Some(spec));
        Some(spec)
    }

    fn mac_key_mapping(&self) -> MacKeyMapping {
        self.session.mac_key_mapping()
    }

    fn set_local_cursor_hidden(&self, hidden: bool) {
        let prev = self.local_cursor_hidden.swap(hidden, Ordering::AcqRel);
        if prev == hidden {
            return;
        }
        if hidden {
            let prev_owners = HIDDEN_CURSOR_OWNERS.fetch_add(1, Ordering::AcqRel);
            if prev_owners == 0 {
                self.apply_or_dispatch_cursor_visibility();
            }
        } else {
            self.release_hidden_cursor_owner();
        }
    }

    fn poll_system_control_acks(&self) -> Vec<SystemControlAck> {
        self.session.drain_system_control_acks()
    }
}

/// 跨平台本地系统光标显隐薄封装（由进程级引用计数与主线程归零同步保护，杜绝多会话或跨线程计数失衡）。
mod os_cursor {
    #[cfg(windows)]
    use super::MAX_SHOW_CURSOR_ITERS;

    /// 切换本地系统光标可见性（Windows 有界 `ShowCursor` 幂等归零对齐 / macOS `CGDisplayHideCursor`/`ShowCursor`）。
    pub(super) fn set_system_cursor_visible(visible: bool) {
        #[cfg(windows)]
        {
            #[link(name = "user32")]
            unsafe extern "system" {
                fn ShowCursor(b_show: i32) -> i32;
            }
            // SAFETY: `ShowCursor` 仅接收布尔整型，在有界循环内将 Win32 线程光标显示计数幂等对齐到 `< 0` 或 `>= 0`。
            unsafe {
                if visible {
                    for _ in 0..MAX_SHOW_CURSOR_ITERS {
                        if ShowCursor(1) >= 0 {
                            break;
                        }
                    }
                } else {
                    for _ in 0..MAX_SHOW_CURSOR_ITERS {
                        if ShowCursor(0) < 0 {
                            break;
                        }
                    }
                }
            }
        }
        #[cfg(target_os = "macos")]
        {
            const K_CG_NULL_DIRECT_DISPLAY: u32 = 0;
            #[link(name = "CoreGraphics", kind = "framework")]
            unsafe extern "C" {
                fn CGDisplayHideCursor(display: u32) -> i32;
                fn CGDisplayShowCursor(display: u32) -> i32;
            }
            // SAFETY: `CGDisplayHideCursor`/`CGDisplayShowCursor` 在边缘切换与 Drop 中严格配对。
            unsafe {
                if visible {
                    let _ = CGDisplayShowCursor(K_CG_NULL_DIRECT_DISPLAY);
                } else {
                    let _ = CGDisplayHideCursor(K_CG_NULL_DIRECT_DISPLAY);
                }
            }
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = visible;
        }
    }
}
