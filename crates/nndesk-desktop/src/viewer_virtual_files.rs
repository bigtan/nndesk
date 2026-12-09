//! 跨机文件流式直粘（`RemoteFilesOffered` -> Plane 3 `64 KiB` 按需拉流）、`<=80ms` 粘贴前抢同步与窗口边缘原生 Drag-Out。
//!
//! 设计原因与约束：
//! - **零 `%TEMP%` 落盘**：`Plane3VirtualFileChunkSource` 实现 `@desktop-infra` 的 `VirtualFileChunkSource`，
//!   仅在本地 Explorer 执行 `Ctrl+V` 或边缘 `DoDragDrop` 释放到目标目录时才按需打开 Plane 3 `FileTransfer` 子流，
//!   以 `64 KiB` 分块流式拉取字节，内存峰值恒定 `< 128 KiB`；
//! - **取消即断流**：用户在资源管理器进度框点击取消时，`IStream` 释放自动触发 `cancel(file_index)`，立即向远端发送
//!   `FileTransferFrame::Cancel` 并关闭子流释放带宽；
//! - **`<=80ms` 粘贴前微超时抢同步**：会话内按下 `Ctrl+V`/`Cmd+V` 时先 O(1) 比对剪贴板序列号，未变则 `0ms` 直通，
//!   刚复制过新内容则在 `80ms`（`PRE_PASTE_SYNC_BUDGET`）预算内抢先把 `ClipboardUpdate` 排入 Plane 0 FIFO 队列前部。
//!
//! @author kongweiguang

#[path = "viewer_virtual_files_sta.rs"]
mod sta_worker;

pub use sta_worker::{
    build_virtual_descriptors, clear_offered_remote_files, mount_offered_remote_files,
};

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    time::Duration,
};

use nndesk_application::{
    BulkChannelKind,
    ports::transport::{BulkStream, PeerTransport},
};
use nndesk_domain::TransferId;
use nndesk_infrastructure::platform::virtual_file_source::{
    DEFAULT_VIRTUAL_FILE_CHUNK_BYTES, VirtualFileChunkSource, VirtualFileError,
};
use nndesk_protocol::{BulkFrame, FileTransferFrame, OfferedRemoteFile};
use tokio_util::sync::CancellationToken;

use crate::viewer_session::LiveViewerSession;

const CHUNK_PULL_TIMEOUT: Duration = Duration::from_secs(15);

/// 动态获取当前活跃会话 `PeerTransport` 的回调类型（使用弱引用避免 `Arc` 循环引用泄漏会话）。
pub type TransportProviderFn = Arc<dyn Fn() -> Option<Arc<dyn PeerTransport>> + Send + Sync>;

struct ActiveFilePullCursor {
    stream: Box<dyn BulkStream>,
    transfer_id: TransferId,
    declared_total_bytes: u64,
    received_end_offset: u64,
    inline_hasher: Option<blake3::Hasher>,
    next_offset: u64,
    pending_buf: Vec<u8>,
    pending_pos: usize,
    eof_reached: bool,
}

/// 基于 Plane 3 `FileTransferFrame::DownloadRequest` 的按需 `64 KiB` 流式虚拟文件数据源。
pub struct Plane3VirtualFileChunkSource {
    runtime: tokio::runtime::Handle,
    transport_provider: TransportProviderFn,
    files: Vec<OfferedRemoteFile>,
    cursors: Vec<Mutex<Option<ActiveFilePullCursor>>>,
    cancelled: Vec<AtomicBool>,
    cancel_tokens: Vec<CancellationToken>,
}

impl Plane3VirtualFileChunkSource {
    /// 使用指定 Tokio 运行时句柄、传输获取器与经过校验的远端文件清单构造流式数据源。
    pub fn new(
        runtime: tokio::runtime::Handle,
        transport_provider: TransportProviderFn,
        files: Vec<OfferedRemoteFile>,
    ) -> Self {
        let count = files.len();
        let mut cursors = Vec::with_capacity(count);
        let mut cancelled = Vec::with_capacity(count);
        let mut cancel_tokens = Vec::with_capacity(count);
        for _ in 0..count {
            cursors.push(Mutex::new(None));
            cancelled.push(AtomicBool::new(false));
            cancel_tokens.push(CancellationToken::new());
        }
        Self {
            runtime,
            transport_provider,
            files,
            cursors,
            cancelled,
            cancel_tokens,
        }
    }

    /// 绑定活跃 `LiveViewerSession`（内部仅持有 `Weak` 弱引用）构造虚拟文件数据源。
    pub fn for_session(session: &Arc<LiveViewerSession>, files: Vec<OfferedRemoteFile>) -> Self {
        let weak = Arc::downgrade(session);
        let provider: TransportProviderFn =
            Arc::new(move || weak.upgrade().and_then(|s| s.active_transport()));
        Self::new(session.runtime.clone(), provider, files)
    }

    /// 在有界超时内拉取分块并支持 `cancel_tokens[file_index]` 0ms 即时唤醒中止；超时时强制 `abort()` 后台任务避免子流泄漏。
    fn run_blocking_pull<T, Fut>(&self, file_index: usize, fut: Fut) -> Result<T, VirtualFileError>
    where
        T: Send + 'static,
        Fut: std::future::Future<Output = Result<T, VirtualFileError>> + Send + 'static,
    {
        let (tx, rx) = std_mpsc::sync_channel(1);
        let cancel_tok = self.cancel_tokens[file_index].clone();
        let handle = self.runtime.spawn(async move {
            let res = tokio::select! {
                _ = cancel_tok.cancelled() => Err(VirtualFileError::Cancelled { file_index }),
                out = fut => out,
            };
            let _ = tx.send(res);
        });
        match rx.recv_timeout(CHUNK_PULL_TIMEOUT) {
            Ok(res) => res,
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                handle.abort();
                Err(VirtualFileError::TimedOut {
                    file_index,
                    reason: "等待远端 Plane 3 文件分块超过 15 秒".to_owned(),
                })
            }
            Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                handle.abort();
                Err(VirtualFileError::Disconnected {
                    file_index,
                    reason: "本地异步运行时已退出".to_owned(),
                })
            }
        }
    }
}

async fn open_pull_cursor_at(
    transport: Arc<dyn PeerTransport>,
    file_index: usize,
    remote_path: String,
    expected_size_bytes: u64,
    offset: u64,
) -> Result<ActiveFilePullCursor, VirtualFileError> {
    let stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await
        .map_err(|err| VirtualFileError::Disconnected {
            file_index,
            reason: err.to_string(),
        })?;
    let req_id = TransferId::default();
    stream
        .send_frame(&BulkFrame::FileTransfer(
            FileTransferFrame::DownloadRequest {
                transfer_id: req_id,
                remote_path,
                resume_offset: offset,
            },
        ))
        .await
        .map_err(|err| VirtualFileError::Disconnected {
            file_index,
            reason: err.to_string(),
        })?;

    let (offer_id, declared_total_bytes) =
        match stream
            .recv_frame()
            .await
            .map_err(|err| VirtualFileError::Disconnected {
                file_index,
                reason: err.to_string(),
            })? {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
                transfer_id,
                total_bytes,
                ..
            })) => (transfer_id, total_bytes),
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
                return Err(VirtualFileError::RemoteIo { file_index, reason });
            }
            other => {
                return Err(VirtualFileError::RemoteIo {
                    file_index,
                    reason: format!("下载握手期望 Offer，收到 {other:?}"),
                });
            }
        };

    if expected_size_bytes > 0 && declared_total_bytes != expected_size_bytes {
        let _ = stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Cancel {
                transfer_id: offer_id,
                reason: "远端文件大小在复制后发生变化".to_owned(),
            }))
            .await;
        let _ = stream.close().await;
        return Err(VirtualFileError::RemoteIo {
            file_index,
            reason: format!(
                "远端文件大小在复制后发生变化（声明 {expected_size_bytes} 字节，当前 {declared_total_bytes} 字节），已中止以保证完整性校验"
            ),
        });
    }

    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id: offer_id,
            resume_offset: offset,
        }))
        .await
        .map_err(|err| VirtualFileError::Disconnected {
            file_index,
            reason: err.to_string(),
        })?;

    Ok(ActiveFilePullCursor {
        stream,
        transfer_id: offer_id,
        declared_total_bytes,
        received_end_offset: offset,
        inline_hasher: (offset == 0).then(blake3::Hasher::new),
        next_offset: offset,
        pending_buf: Vec::new(),
        pending_pos: 0,
        eof_reached: false,
    })
}

async fn verify_complete_frame(
    cursor: &mut ActiveFilePullCursor,
    file_index: usize,
    transfer_id: TransferId,
    blake3_hash: [u8; 32],
) -> Result<(), VirtualFileError> {
    if cursor.received_end_offset != cursor.declared_total_bytes {
        let _ = cursor.stream.close().await;
        return Err(VirtualFileError::RemoteIo {
            file_index,
            reason: format!(
                "远端文件字节数不完整（期望 {}，实际 {}）",
                cursor.declared_total_bytes, cursor.received_end_offset
            ),
        });
    }
    if let Some(ref hasher) = cursor.inline_hasher {
        let actual_hash = *hasher.finalize().as_bytes();
        if actual_hash != blake3_hash {
            let reason = "远端虚拟文件 BLAKE3 完整性校验不匹配，已拒绝落盘".to_owned();
            let _ = cursor
                .stream
                .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                    transfer_id,
                    reason: reason.clone(),
                }))
                .await;
            let _ = cursor.stream.close().await;
            return Err(VirtualFileError::RemoteIo { file_index, reason });
        }
    }
    cursor.eof_reached = true;
    let _ = cursor
        .stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Ack {
            transfer_id,
            next_offset: cursor.received_end_offset,
        }))
        .await;
    let _ = cursor.stream.close().await;
    Ok(())
}

async fn consume_expected_complete(
    cursor: &mut ActiveFilePullCursor,
    file_index: usize,
) -> Result<(), VirtualFileError> {
    match cursor
        .stream
        .recv_frame()
        .await
        .map_err(|err| VirtualFileError::Disconnected {
            file_index,
            reason: err.to_string(),
        })? {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Complete {
            transfer_id,
            blake3_hash,
        })) if transfer_id == cursor.transfer_id => {
            verify_complete_frame(cursor, file_index, transfer_id, blake3_hash).await
        }
        Some(BulkFrame::FileTransfer(
            FileTransferFrame::Reject { reason, .. } | FileTransferFrame::Cancel { reason, .. },
        )) => {
            let _ = cursor.stream.close().await;
            Err(VirtualFileError::RemoteIo { file_index, reason })
        }
        None => Err(VirtualFileError::Disconnected {
            file_index,
            reason: "远端在尾包校验前断开了文件传输子流".to_owned(),
        }),
        other => {
            let _ = cursor.stream.close().await;
            Err(VirtualFileError::RemoteIo {
                file_index,
                reason: format!("下载尾包期望 Complete，收到 {other:?}"),
            })
        }
    }
}

async fn pull_from_cursor(
    mut cursor: ActiveFilePullCursor,
    file_index: usize,
    cap_len: usize,
) -> Result<(Vec<u8>, Option<ActiveFilePullCursor>), VirtualFileError> {
    if cursor.pending_pos >= cursor.pending_buf.len() && !cursor.eof_reached {
        cursor.pending_buf.clear();
        cursor.pending_pos = 0;
        match cursor
            .stream
            .recv_frame()
            .await
            .map_err(|err| VirtualFileError::Disconnected {
                file_index,
                reason: err.to_string(),
            })? {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id,
                offset,
                data,
            })) if transfer_id == cursor.transfer_id => {
                if offset != cursor.next_offset {
                    return Err(VirtualFileError::RemoteIo {
                        file_index,
                        reason: format!(
                            "收到非连续下载分块（期望偏移 {}，实际 {}）",
                            cursor.next_offset, offset
                        ),
                    });
                }
                let end = offset.checked_add(data.len() as u64).ok_or_else(|| {
                    VirtualFileError::RemoteIo {
                        file_index,
                        reason: "下载分块字节偏移溢出".to_owned(),
                    }
                })?;
                if end > cursor.declared_total_bytes {
                    return Err(VirtualFileError::RemoteIo {
                        file_index,
                        reason: format!(
                            "下载分块超出声明总长度（声明 {}，收到 {}）",
                            cursor.declared_total_bytes, end
                        ),
                    });
                }
                if let Some(ref mut hasher) = cursor.inline_hasher {
                    hasher.update(&data);
                }
                cursor.received_end_offset = end;
                cursor.pending_buf = data;
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Complete {
                transfer_id,
                blake3_hash,
            })) if transfer_id == cursor.transfer_id => {
                verify_complete_frame(&mut cursor, file_index, transfer_id, blake3_hash).await?;
            }
            Some(BulkFrame::FileTransfer(
                FileTransferFrame::Reject { reason, .. } | FileTransferFrame::Cancel { reason, .. },
            )) => {
                let _ = cursor.stream.close().await;
                return Err(VirtualFileError::RemoteIo { file_index, reason });
            }
            None => {
                return Err(VirtualFileError::Disconnected {
                    file_index,
                    reason: "远端在发送 Complete 前关闭了文件传输子流".to_owned(),
                });
            }
            other => {
                return Err(VirtualFileError::RemoteIo {
                    file_index,
                    reason: format!("下载流收到非预期协议帧：{other:?}"),
                });
            }
        }
    }

    let available = cursor.pending_buf.len().saturating_sub(cursor.pending_pos);
    if available == 0 {
        return Ok((Vec::new(), None));
    }
    let take = available.min(cap_len);
    let out = cursor.pending_buf[cursor.pending_pos..cursor.pending_pos + take].to_vec();
    cursor.pending_pos += take;
    cursor.next_offset = cursor.next_offset.saturating_add(take as u64);

    // 交付最后一块字节前必须消费并校验尾包 Complete.blake3_hash，杜绝 Explorer 读满即停跳过校验或泄漏子流。
    if cursor.next_offset >= cursor.declared_total_bytes && !cursor.eof_reached {
        consume_expected_complete(&mut cursor, file_index).await?;
    }

    let keep = if cursor.eof_reached && cursor.pending_pos >= cursor.pending_buf.len() {
        None
    } else {
        Some(cursor)
    };
    Ok((out, keep))
}

impl VirtualFileChunkSource for Plane3VirtualFileChunkSource {
    fn read_chunk(
        &self,
        file_index: usize,
        offset: u64,
        max_len: usize,
    ) -> Result<Vec<u8>, VirtualFileError> {
        let total_files = self.files.len();
        let Some(meta) = self.files.get(file_index) else {
            return Err(VirtualFileError::InvalidFileIndex {
                file_index,
                total_files,
            });
        };
        if self.cancelled[file_index].load(Ordering::Acquire) {
            return Err(VirtualFileError::Cancelled { file_index });
        }
        if max_len == 0 || offset >= meta.size_bytes {
            return Ok(Vec::new());
        }
        let cap_len = max_len.min(DEFAULT_VIRTUAL_FILE_CHUNK_BYTES);
        // 严禁跨 15 秒阻塞拉流持有游标互斥锁，确保 `cancel(file_index)` 0ms 立即唤醒中止。
        let existing = self.cursors[file_index]
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        let remote_path = meta.remote_path.clone();
        let expected_size_bytes = meta.size_bytes;
        let transport_provider = Arc::clone(&self.transport_provider);

        let (bytes, next_cursor) = self.run_blocking_pull(file_index, async move {
            let cursor = match existing {
                Some(c) if c.next_offset == offset => c,
                Some(stale) => {
                    let _ = stale.stream.close().await;
                    let transport =
                        (transport_provider)().ok_or_else(|| VirtualFileError::Disconnected {
                            file_index,
                            reason: "远控会话已断开".to_owned(),
                        })?;
                    open_pull_cursor_at(
                        transport,
                        file_index,
                        remote_path,
                        expected_size_bytes,
                        offset,
                    )
                    .await?
                }
                None => {
                    let transport =
                        (transport_provider)().ok_or_else(|| VirtualFileError::Disconnected {
                            file_index,
                            reason: "远控会话已断开".to_owned(),
                        })?;
                    open_pull_cursor_at(
                        transport,
                        file_index,
                        remote_path,
                        expected_size_bytes,
                        offset,
                    )
                    .await?
                }
            };
            pull_from_cursor(cursor, file_index, cap_len).await
        })?;

        if !self.cancelled[file_index].load(Ordering::Acquire) {
            let mut slot = self.cursors[file_index]
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !self.cancelled[file_index].load(Ordering::Acquire) {
                *slot = next_cursor;
                return Ok(bytes);
            }
        }
        if let Some(c) = next_cursor {
            self.runtime.spawn(async move {
                let _ = c.stream.close().await;
            });
        }
        Err(VirtualFileError::Cancelled { file_index })
    }

    fn cancel(&self, file_index: usize) {
        let Some(flag) = self.cancelled.get(file_index) else {
            return;
        };
        flag.store(true, Ordering::Release);
        if let Some(tok) = self.cancel_tokens.get(file_index) {
            tok.cancel();
        }
        let taken = self
            .cursors
            .get(file_index)
            .and_then(|m| m.lock().unwrap_or_else(|p| p.into_inner()).take());
        if let Some(cursor) = taken {
            self.runtime.spawn(async move {
                let _ = cursor
                    .stream
                    .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Cancel {
                        transfer_id: cursor.transfer_id,
                        reason: "本地取消虚拟文件流式拉取".to_owned(),
                    }))
                    .await;
                let _ = cursor.stream.close().await;
            });
        }
    }
}
