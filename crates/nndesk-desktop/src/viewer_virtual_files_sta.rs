//! Windows 专用单线程套件（STA）OLE 虚拟文件剪贴板守护线程。
//!
//! 设计原因与约束：
//! - `place_virtual_files_on_clipboard` 返回的 `VirtualFileClipboardSession` 为 `!Send`，且必须由创建它的同一
//!   STA 线程持续泵送 Win32 消息循环以服务资源管理器的跨进程 COM `IDataObject` / `IStream::Read` 列集调用；
//! - 若直接挂载在 GPUI 主渲染线程，当资源管理器在 `Ctrl+V` 粘贴数十 GB 大文件时，频繁同步 COM 回调可能抖动 UI 帧率；
//! - 因此本模块惰性启动唯一命名的后台 STA 线程（`nndesk-vfile-ole-sta`），平常阻塞在 `GetMessageW` 保持 `0%` CPU，
//!   仅在收到 `PostThreadMessageW` 命令或 Explorer 粘贴请求时唤醒。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_infrastructure::platform::virtual_file_source::{
    VirtualFileChunkSource, VirtualFileDescriptor,
};

#[cfg(windows)]
mod imp {
    use std::{
        ptr::null_mut,
        sync::{Arc, OnceLock, mpsc as std_mpsc},
    };

    use crossbeam_channel::{Sender, unbounded};
    use nndesk_infrastructure::platform::{
        virtual_file_source::{VirtualFileChunkSource, VirtualFileDescriptor},
        win_virtual_file_drop::{VirtualFileClipboardSession, place_virtual_files_on_clipboard},
    };
    use tracing::warn;
    use windows_sys::Win32::{
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{
            DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
            TranslateMessage, WM_USER,
        },
    };

    const WM_VFILE_CLIPBOARD_CMD: u32 = WM_USER + 0x4E;

    enum StaClipboardCmd {
        Place {
            descriptors: Vec<VirtualFileDescriptor>,
            source: Arc<dyn VirtualFileChunkSource>,
        },
    }

    struct StaWorkerHandle {
        tx: Sender<StaClipboardCmd>,
        thread_id: u32,
    }

    static STA_WORKER: OnceLock<Option<StaWorkerHandle>> = OnceLock::new();

    fn ensure_sta_worker() -> Option<&'static StaWorkerHandle> {
        STA_WORKER
            .get_or_init(|| {
                let (cmd_tx, cmd_rx) = unbounded::<StaClipboardCmd>();
                let (tid_tx, tid_rx) = std_mpsc::sync_channel::<u32>(1);
                let spawned = std::thread::Builder::new()
                    .name("nndesk-vfile-ole-sta".to_owned())
                    .spawn(move || {
                        // SAFETY: 首次调用 `PeekMessageW` 为当前线程建立 Win32 消息队列，确保后续 `PostThreadMessageW` 100% 投递成功。
                        unsafe {
                            let mut init_msg: MSG = std::mem::zeroed();
                            PeekMessageW(&mut init_msg, null_mut(), 0, 0, PM_NOREMOVE);
                            let _ = tid_tx.send(GetCurrentThreadId());
                        }
                        run_sta_message_loop(cmd_rx);
                    });
                match spawned {
                    Ok(_) => tid_rx.recv().ok().map(|thread_id| StaWorkerHandle {
                        tx: cmd_tx,
                        thread_id,
                    }),
                    Err(err) => {
                        warn!("启动虚拟文件 OLE STA 剪贴板工作线程失败：{err}");
                        None
                    }
                }
            })
            .as_ref()
    }

    fn run_sta_message_loop(cmd_rx: crossbeam_channel::Receiver<StaClipboardCmd>) {
        let mut active_session: Option<VirtualFileClipboardSession> = None;
        loop {
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    StaClipboardCmd::Place {
                        descriptors,
                        source,
                    } => {
                        if let Some(mut prev) = active_session.take() {
                            let _ = prev.clear();
                        }
                        match place_virtual_files_on_clipboard(descriptors, source) {
                            Ok(session) => active_session = Some(session),
                            Err(err) => warn!("挂载远端虚拟文件至 Windows OLE 剪贴板失败：{err}"),
                        }
                    }
                }
            }

            // SAFETY: 当前线程为独立 Win32 STA 消息泵线程，`msg` 在栈上零初始化后供 `GetMessageW` 填充。
            unsafe {
                let mut msg: MSG = std::mem::zeroed();
                let ret = GetMessageW(&mut msg, null_mut(), 0, 0);
                if ret <= 0 {
                    break;
                }
                if msg.message == WM_VFILE_CLIPBOARD_CMD {
                    continue;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        drop(active_session);
    }

    pub(super) fn submit_to_sta_clipboard(
        descriptors: Vec<VirtualFileDescriptor>,
        source: Arc<dyn VirtualFileChunkSource>,
    ) {
        let Some(worker) = ensure_sta_worker() else {
            return;
        };
        if worker
            .tx
            .send(StaClipboardCmd::Place {
                descriptors,
                source,
            })
            .is_ok()
        {
            // SAFETY: `worker.thread_id` 已在线程启动握手阶段建立 Win32 消息队列，唤醒 `GetMessageW` 处理命令。
            unsafe {
                PostThreadMessageW(worker.thread_id, WM_VFILE_CLIPBOARD_CMD, 0, 0);
            }
        }
    }
}

/// 将一批远端虚拟文件非阻塞提交给后台 STA 线程注册到系统剪贴板（非 Windows 平台安全跳过，由边缘拖出承诺文件承接）。
pub(crate) fn submit_virtual_clipboard_files(
    descriptors: Vec<VirtualFileDescriptor>,
    source: Arc<dyn VirtualFileChunkSource>,
) {
    #[cfg(windows)]
    {
        imp::submit_to_sta_clipboard(descriptors, source);
    }
    #[cfg(not(windows))]
    {
        let _ = (descriptors, source);
    }
}

impl crate::session_bridge::DesktopSessionBridge {
    /// 会话内按下 `Ctrl+V` / `Cmd+V` 时的 `<=80ms` 微超时剪贴板抢同步。
    pub(crate) fn pre_paste_clipboard_sync_impl(&self) {
        use nndesk_application::ControlMessage;
        use nndesk_infrastructure::platform::clipboard_privacy::PRE_PASTE_SYNC_BUDGET;
        use std::{
            sync::{atomic::Ordering, mpsc as std_mpsc},
            time::Duration,
        };

        if !self.session.clipboard_sync.load(Ordering::Relaxed) {
            return;
        }
        let Some(clip) = self.session.clipboard.clone() else {
            return;
        };
        let Some(transport) = self.session.active_transport() else {
            return;
        };
        let last_synced = self
            .session
            .last_synced_clipboard_seq
            .load(Ordering::Acquire);
        let current_seq = clip.change_sequence();
        if let Some(seq) = current_seq
            && seq != 0
            && seq == last_synced
        {
            return;
        }

        let (tx, rx) = std_mpsc::sync_channel(1);
        let session = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            let read_budget = PRE_PASTE_SYNC_BUDGET.saturating_sub(Duration::from_millis(5));
            if let Ok(Ok(Some(payload))) =
                tokio::time::timeout(read_budget, clip.poll_changed()).await
            {
                let msg = ControlMessage::ClipboardUpdate(payload);
                let enqueued = session
                    .current_iroh_transport()
                    .is_some_and(|iroh| iroh.try_enqueue_control(msg.clone()));
                if !enqueued {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(20),
                        transport.send_control(&msg),
                    )
                    .await;
                }
                if let Some(seq) = current_seq {
                    session
                        .last_synced_clipboard_seq
                        .store(seq, Ordering::Release);
                }
            } else if let Some(seq) = current_seq {
                session
                    .last_synced_clipboard_seq
                    .store(seq, Ordering::Release);
            }
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(PRE_PASTE_SYNC_BUDGET);
    }

    /// 返回当前会话是否缓存有可供边缘拖出的远端剪贴板文件。
    pub(crate) fn has_offered_remote_files_impl(&self) -> bool {
        self.session
            .offered_remote_files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|(_, files)| !files.is_empty())
    }

    /// 触发窗口边缘原生文件 Drag-Out（Windows STA `DoDragDrop` 零临时文件拉流；macOS/Linux 流式承诺写入下载目录）。
    pub(crate) fn begin_edge_file_drag_out_impl(&self) -> Result<(), String> {
        let offered = self
            .session
            .offered_remote_files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|(_, files)| files.clone())
            .unwrap_or_default();
        let (descriptors, valid_offers) = super::build_virtual_descriptors(offered);
        if descriptors.is_empty() {
            return Ok(());
        }
        let source: Arc<dyn VirtualFileChunkSource> = Arc::new(
            super::Plane3VirtualFileChunkSource::for_session(&self.session, valid_offers),
        );

        #[cfg(windows)]
        {
            use nndesk_infrastructure::platform::win_virtual_file_drop::begin_virtual_file_drag_out;
            begin_virtual_file_drag_out(descriptors, source, None)
                .map(|_| ())
                .map_err(|err| format!("启动虚拟文件边缘拖出失败：{err}"))
        }
        #[cfg(not(windows))]
        {
            let dest_dir = dirs::download_dir()
                .or_else(dirs::desktop_dir)
                .ok_or_else(|| "无法解析本机下载或桌面目录".to_owned())?;
            std::thread::spawn(move || {
                for (idx, desc) in descriptors.iter().enumerate() {
                    if let Err(err) =
                        nndesk_infrastructure::platform::mac_file_promise_drop::write_promised_file(
                            &dest_dir,
                            idx,
                            desc,
                            Arc::clone(&source),
                        )
                    {
                        tracing::warn!(file = %desc.name, "流式承诺落盘远端文件失败：{err}");
                    }
                }
            });
            Ok(())
        }
    }
}
