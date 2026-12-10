//! 接收端 `8 MiB` 滑动窗口虚拟文件读取器与无锁解耦取消令牌。
//!
//! 设计约束：
//! - `VirtualStreamCancelHandle` 与读取游标状态彻底分离，Explorer `IStream::Drop`、STA 线程或会话关闭调用
//!   `cancel()` 时无需等待阻塞中的读取互斥锁，0ms 唤醒本地 `.await` 并向对端发出 `FileTransferFrame::Cancel`；
//! - 每个 `8 MiB` 窗口独立完成 BLAKE3 完整性校验，跨窗口自动无缝续接直至 `declared_size`；
//! - 支持 `seek_to` / `read_chunk_at` 偏移感知重定位（同 `offer_id` 二次粘贴从 `0` 重读或消费端跨偏移读取），
//!   重定位与读取器 `Drop` 均会对未完结窗口子流补发 `Cancel` 并关闭，绝不让远端继续空推带宽。
//!
//! @author kongweiguang

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
};

use nndesk_domain::TransferId;
use nndesk_protocol::{BulkChannelKind, BulkFrame, FileTransferFrame};
use tokio::sync::watch;

use crate::{
    error::AppError,
    ports::transport::{BulkStream, PeerTransport},
    tools::virtual_clip_tree::VIRTUAL_STREAM_WINDOW_BYTES,
};

/// 打开新 Plane 3 `FileTransfer` 批量子流的异步工厂闭包类型。
pub type VirtualStreamOpener = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<Arc<dyn BulkStream>, AppError>> + Send>>
        + Send
        + Sync,
>;

type ActiveCancelSlot = Arc<StdMutex<Option<(TransferId, Arc<dyn BulkStream>)>>>;

/// 与读取锁彻底解耦的无阻塞取消令牌：支持从同步回调或会话退出路径 0ms 触发。
#[derive(Clone)]
pub struct VirtualStreamCancelHandle {
    cancelled: Arc<AtomicBool>,
    cancel_tx: Arc<watch::Sender<bool>>,
    active_target: ActiveCancelSlot,
    runtime: Option<tokio::runtime::Handle>,
}

impl VirtualStreamCancelHandle {
    /// 查询该文件流是否已被取消。
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// 0ms 同步触发取消：置位原子标记、唤醒本地阻塞读取，并在后台立即向对端发送 `FileTransferFrame::Cancel`。
    pub fn cancel(&self) {
        if self.cancelled.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.cancel_tx.send_replace(true);
        let target = self
            .active_target
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some((transfer_id, stream)) = target {
            let handle = self
                .runtime
                .clone()
                .or_else(|| tokio::runtime::Handle::try_current().ok());
            if let Some(rt) = handle {
                rt.spawn(async move {
                    send_best_effort_cancel(&stream, transfer_id).await;
                });
            }
        }
    }
}

struct ActiveRangeWindow {
    stream: Arc<dyn BulkStream>,
    transfer_id: TransferId,
    window_end: u64,
    received_offset: u64,
    hasher: blake3::Hasher,
    pending: Vec<u8>,
    pending_pos: usize,
    window_done: bool,
}

/// 接收端 `8 MiB` 滑动窗口虚拟文件读取器：按需分段发起 `StreamRangeRequest`，每窗口独立校验 BLAKE3。
pub struct WindowedVirtualStreamReader {
    opener: VirtualStreamOpener,
    remote_path: String,
    declared_size: u64,
    window_bytes: u64,
    current_offset: u64,
    window: Option<ActiveRangeWindow>,
    cancel_rx: watch::Receiver<bool>,
    cancel_handle: VirtualStreamCancelHandle,
}

impl WindowedVirtualStreamReader {
    /// 使用自定义子流打开器构造 `8 MiB` 滑动窗口读取器，并返回解耦的 `VirtualStreamCancelHandle`。
    pub fn new(
        opener: VirtualStreamOpener,
        remote_path: String,
        declared_size: u64,
        window_bytes: u64,
        runtime: Option<tokio::runtime::Handle>,
    ) -> (Self, VirtualStreamCancelHandle) {
        let (tx, rx) = watch::channel(false);
        let cancel_handle = VirtualStreamCancelHandle {
            cancelled: Arc::new(AtomicBool::new(false)),
            cancel_tx: Arc::new(tx),
            active_target: Arc::new(StdMutex::new(None)),
            runtime,
        };
        let reader = Self {
            opener,
            remote_path,
            declared_size,
            window_bytes: window_bytes.clamp(1024, VIRTUAL_STREAM_WINDOW_BYTES),
            current_offset: 0,
            window: None,
            cancel_rx: rx,
            cancel_handle: cancel_handle.clone(),
        };
        (reader, cancel_handle)
    }

    /// 面向 `PeerTransport` 的便捷构造器。
    pub fn for_transport(
        transport: Arc<dyn PeerTransport>,
        remote_path: String,
        declared_size: u64,
        runtime: Option<tokio::runtime::Handle>,
    ) -> (Self, VirtualStreamCancelHandle) {
        let opener: VirtualStreamOpener = Arc::new(move || {
            let peer = Arc::clone(&transport);
            Box::pin(async move {
                let boxed = peer.open_bulk_stream(BulkChannelKind::FileTransfer).await?;
                Ok(Arc::from(boxed))
            })
        });
        Self::new(
            opener,
            remote_path,
            declared_size,
            VIRTUAL_STREAM_WINDOW_BYTES,
            runtime,
        )
    }

    /// 返回当前已交付给消费端的字节偏移。
    pub fn position(&self) -> u64 {
        self.current_offset
    }

    /// 将读取游标重定位至 `offset`（允许等于 `declared_size` 表示 EOF）。
    ///
    /// 设计原因：同 `offer_id` 二次 `Ctrl+V` 会从 `0` 重读，消费端也可能跨偏移读取；偏移变化时先对尚未完结的
    /// 活动窗口子流优雅发送 `Cancel` 并关闭，再由下一次 `read_chunk` 按新偏移重新开窗；偏移未变时保留当前窗口零开销。
    pub async fn seek_to(&mut self, offset: u64) -> Result<(), AppError> {
        if self.cancel_handle.is_cancelled() {
            return Err(AppError::Cancelled("虚拟文件流已被取消".to_owned()));
        }
        if offset > self.declared_size {
            return Err(AppError::InvalidState(format!(
                "虚拟文件定位越界（请求 {offset}，文件长度 {}）",
                self.declared_size
            )));
        }
        if offset == self.current_offset {
            return Ok(());
        }
        if let Some((stream, transfer_id)) = self.detach_unfinished_window() {
            send_best_effort_cancel(&stream, transfer_id).await;
        }
        self.current_offset = offset;
        Ok(())
    }

    /// 偏移感知读取：供组合根直接桥接 `VirtualFileChunkSource::read_chunk(file_index, offset, max_len)`，
    /// `offset` 与当前游标不一致时自动 `seek_to` 取消旧窗口并按新偏移开窗。
    pub async fn read_chunk_at(
        &mut self,
        offset: u64,
        max_len: usize,
    ) -> Result<Vec<u8>, AppError> {
        self.seek_to(offset).await?;
        self.read_chunk(max_len).await
    }

    /// 读取下一块不超过 `max_len` 的字节（跨 `8 MiB` 窗口边界时自动无缝续窗，到达文件末尾返回空切片）。
    pub async fn read_chunk(&mut self, max_len: usize) -> Result<Vec<u8>, AppError> {
        if self.cancel_handle.is_cancelled() {
            return Err(AppError::Cancelled("虚拟文件流已被取消".to_owned()));
        }
        if max_len == 0 || self.current_offset >= self.declared_size {
            return Ok(Vec::new());
        }

        loop {
            if self.window.is_none() {
                if self.current_offset >= self.declared_size {
                    return Ok(Vec::new());
                }
                self.window = Some(self.open_next_window().await?);
            }

            let win = self.window.as_mut().expect("active window");
            if win.pending_pos >= win.pending.len()
                && !win.window_done
                && let Err(err) =
                    Self::pull_window_frame(win, &mut self.cancel_rx, &self.cancel_handle).await
            {
                self.clear_active_window();
                return Err(err);
            }

            let win = self.window.as_mut().expect("active window");
            let avail = win.pending.len().saturating_sub(win.pending_pos);
            if avail > 0 {
                let take = avail.min(max_len);
                let out = win.pending[win.pending_pos..win.pending_pos + take].to_vec();
                win.pending_pos += take;
                self.current_offset = self.current_offset.saturating_add(take as u64);

                if self.current_offset == win.window_end
                    && !win.window_done
                    && let Err(err) =
                        Self::pull_window_frame(win, &mut self.cancel_rx, &self.cancel_handle).await
                {
                    self.clear_active_window();
                    return Err(err);
                }
                if self
                    .window
                    .as_ref()
                    .is_some_and(|w| w.window_done && w.pending_pos >= w.pending.len())
                {
                    self.clear_active_window();
                }
                return Ok(out);
            }

            self.clear_active_window();
            if self.current_offset >= self.declared_size {
                return Ok(Vec::new());
            }
        }
    }

    /// 清理当前窗口游标并解除取消槽位对已结束子流的引用。
    fn clear_active_window(&mut self) {
        *self
            .cancel_handle
            .active_target
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.window = None;
    }

    /// 摘除当前活动窗口并清空取消槽位；若窗口尚未收到 `Complete`，返回其子流与传输 ID 供调用方补发取消。
    fn detach_unfinished_window(&mut self) -> Option<(Arc<dyn BulkStream>, TransferId)> {
        let win = self.window.take();
        *self
            .cancel_handle
            .active_target
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        win.filter(|w| !w.window_done)
            .map(|w| (w.stream, w.transfer_id))
    }

    /// 打开下一条 Plane 3 批量子流并发送 `StreamRangeRequest` 发起新 `8 MiB` 滑动窗口握手。
    async fn open_next_window(&mut self) -> Result<ActiveRangeWindow, AppError> {
        let req_bytes = (self.declared_size - self.current_offset).min(self.window_bytes);
        let stream = tokio::select! {
            biased;
            _ = wait_watch_true(&mut self.cancel_rx) => return Err(AppError::Cancelled("打开窗口流前已取消".to_owned())),
            res = (self.opener)() => res?,
        };
        let transfer_id = TransferId::new();
        *self
            .cancel_handle
            .active_target
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some((transfer_id, Arc::clone(&stream)));

        stream
            .send_frame(&BulkFrame::FileTransfer(
                FileTransferFrame::StreamRangeRequest {
                    transfer_id,
                    remote_path: self.remote_path.clone(),
                    offset: self.current_offset,
                    max_bytes: req_bytes,
                },
            ))
            .await?;

        let frame = tokio::select! {
            biased;
            _ = wait_watch_true(&mut self.cancel_rx) => {
                send_best_effort_cancel(&stream, transfer_id).await;
                return Err(AppError::Cancelled("等待窗口 Offer 时已取消".to_owned()));
            }
            res = stream.recv_frame() => res?,
        };

        match frame {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
                transfer_id: id,
                total_bytes,
                ..
            })) if id == transfer_id => {
                if total_bytes != self.declared_size {
                    send_best_effort_cancel(&stream, transfer_id).await;
                    return Err(AppError::Transport(format!(
                        "远端虚拟文件长度已变化（期望 {}，当前 {}）",
                        self.declared_size, total_bytes
                    )));
                }
                Ok(ActiveRangeWindow {
                    stream,
                    transfer_id,
                    window_end: self.current_offset + req_bytes,
                    received_offset: self.current_offset,
                    hasher: blake3::Hasher::new(),
                    pending: Vec::new(),
                    pending_pos: 0,
                    window_done: false,
                })
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
                Err(AppError::PermissionDenied(reason))
            }
            other => Err(AppError::Transport(format!(
                "窗口握手期望 Offer，收到 {other:?}"
            ))),
        }
    }

    /// 从当前窗口流拉取下一帧 `Chunk` 或 `Complete`，执行连续偏移与窗口级 BLAKE3 校验。
    async fn pull_window_frame(
        win: &mut ActiveRangeWindow,
        cancel_rx: &mut watch::Receiver<bool>,
        cancel_handle: &VirtualStreamCancelHandle,
    ) -> Result<(), AppError> {
        win.pending.clear();
        win.pending_pos = 0;
        let frame = tokio::select! {
            biased;
            _ = wait_watch_true(cancel_rx) => {
                send_best_effort_cancel(&win.stream, win.transfer_id).await;
                return Err(AppError::Cancelled("拉取窗口分块时已取消".to_owned()));
            }
            res = win.stream.recv_frame() => res?,
        };
        if cancel_handle.is_cancelled() {
            send_best_effort_cancel(&win.stream, win.transfer_id).await;
            return Err(AppError::Cancelled("虚拟文件流已取消".to_owned()));
        }

        match frame {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id,
                offset,
                data,
            })) if transfer_id == win.transfer_id => {
                let end = offset.checked_add(data.len() as u64);
                if offset != win.received_offset || end.is_none_or(|e| e > win.window_end) {
                    send_best_effort_cancel(&win.stream, win.transfer_id).await;
                    return Err(AppError::Transport(
                        "收到越界或乱序的窗口数据分块".to_owned(),
                    ));
                }
                win.hasher.update(&data);
                win.received_offset = end.expect("checked");
                win.pending = data;
                Ok(())
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Complete {
                transfer_id,
                blake3_hash,
            })) if transfer_id == win.transfer_id => {
                if win.received_offset != win.window_end
                    || *win.hasher.finalize().as_bytes() != blake3_hash
                {
                    let _ = win
                        .stream
                        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                            transfer_id,
                            reason: "窗口长度或 BLAKE3 完整性校验失败".to_owned(),
                        }))
                        .await;
                    let _ = win.stream.close().await;
                    return Err(AppError::Transport(
                        "窗口长度或 BLAKE3 完整性校验不匹配".to_owned(),
                    ));
                }
                win.window_done = true;
                let _ = win
                    .stream
                    .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Ack {
                        transfer_id,
                        next_offset: win.window_end,
                    }))
                    .await;
                let _ = win.stream.close().await;
                Ok(())
            }
            Some(BulkFrame::FileTransfer(
                FileTransferFrame::Cancel { reason, .. } | FileTransferFrame::Reject { reason, .. },
            )) => Err(AppError::Cancelled(reason)),
            other => Err(AppError::Transport(format!(
                "窗口拉流收到非预期帧：{other:?}"
            ))),
        }
    }
}

impl Drop for WindowedVirtualStreamReader {
    /// 读取器提前释放（Explorer 释放 `IStream`、同 `offer_id` 二次粘贴替换旧读取器等）时，
    /// 若仍有未完结活动窗口，在后台运行时补发 `Cancel` 并关闭子流，避免远端继续推流占用带宽与文件句柄。
    fn drop(&mut self) {
        let Some((stream, transfer_id)) = self.detach_unfinished_window() else {
            return;
        };
        let runtime = self
            .cancel_handle
            .runtime
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok());
        if let Some(rt) = runtime {
            rt.spawn(async move {
                send_best_effort_cancel(&stream, transfer_id).await;
            });
        }
    }
}

/// 异步等待 `watch::Receiver<bool>` 进入 `true` 取消态；通道关闭且未取消时挂起避免误唤醒。
pub(crate) async fn wait_watch_true(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

/// 尽最大努力向对端发送 `FileTransferFrame::Cancel` 并关闭当前窗口批量子流。
async fn send_best_effort_cancel(stream: &Arc<dyn BulkStream>, transfer_id: TransferId) {
    let _ = stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Cancel {
            transfer_id,
            reason: "消费端取消虚拟文件窗口拉流".to_owned(),
        }))
        .await;
    let _ = stream.close().await;
}
