//! 文件传输实时追踪、取消、重试与 64 KiB 分块流式上传管理器（`TransferManager`）：
//! - 全程采用 64 KiB 分块流式读盘与增量 BLAKE3 哈希，彻底杜绝大文件上传整文件读入内存引发 OOM；
//! - 记录每条传输任务的起始时刻、实时吞吐率（`bytes / elapsed`）、传输路径类型、协同取消标志与源路径。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashMap},
    io::SeekFrom,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use chrono::Utc;
use nndesk_application::{
    AppError, BulkChannelKind, FileTransferService,
    ports::transport::{BulkStream, PeerTransport},
};
use nndesk_domain::{
    DeviceId, TransferDirection, TransferId, TransferState, TransferTask, TransferTaskSpec,
    TransportPathKind,
};
use nndesk_protocol::{BulkFrame, FileTransferFrame};
use nndesk_ui::TransferProgressItem;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tracing::warn;

/// 流式文件上传读盘、分块发送与增量 BLAKE3 计算的单块上限（64 KiB）。
pub const STREAMING_UPLOAD_CHUNK_BYTES: usize = 64 * 1024;

/// 单条文件上传任务的运行时追踪元数据（用于吞吐率计算、取消与失败重试）。
#[derive(Clone)]
struct TransferRuntimeMeta {
    device_id: Option<DeviceId>,
    endpoint_id: String,
    local_path: String,
    started_at: Instant,
    finished_throughput_bps: Option<u64>,
    path_kind: TransportPathKind,
    cancel_flag: Arc<AtomicBool>,
}

/// 桌面端文件传输运行时协调器（支持 64 KiB 流式上传 + 实时吞吐率 + 取消与失败重试）。
pub struct TransferManager {
    service: Arc<FileTransferService>,
    streaming_tasks: Mutex<BTreeMap<TransferId, TransferTask>>,
    meta: Mutex<HashMap<TransferId, TransferRuntimeMeta>>,
}

impl TransferManager {
    /// 绑定应用层 `FileTransferService` 创建传输管理器。
    pub fn new(service: Arc<FileTransferService>) -> Arc<Self> {
        Arc::new(Self {
            service,
            streaming_tasks: Mutex::new(BTreeMap::new()),
            meta: Mutex::new(HashMap::new()),
        })
    }

    /// 返回当前全部文件传输任务快照，附带真实计算吞吐率与传输路径标签。
    pub fn list_progress_items(&self) -> Vec<TransferProgressItem> {
        let mut merged: BTreeMap<TransferId, TransferTask> = self
            .service
            .list_tasks()
            .into_iter()
            .map(|task| (task.id, task))
            .collect();
        for (id, task) in self
            .streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
        {
            merged.insert(*id, task.clone());
        }

        let meta_guard = self.meta.lock().unwrap_or_else(|p| p.into_inner());
        merged
            .into_values()
            .map(|task| {
                let (throughput, path_kind) = match meta_guard.get(&task.id) {
                    Some(m) => {
                        let bps = m.finished_throughput_bps.unwrap_or_else(|| {
                            let elapsed = m.started_at.elapsed().as_secs_f64().max(0.05);
                            (task.transferred_bytes as f64 / elapsed) as u64
                        });
                        (bps, m.path_kind)
                    }
                    None => (0, TransportPathKind::DirectLan),
                };
                TransferProgressItem {
                    task,
                    throughput_bytes_per_sec: throughput,
                    path_kind,
                }
            })
            .collect()
    }

    /// 异步启动一批本地文件 64 KiB 流式上传任务，实时记录吞吐率并支持中途协同取消。
    pub fn spawn_uploads(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        transport: Arc<dyn PeerTransport>,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        local_paths: Vec<String>,
    ) {
        let mgr = Arc::clone(self);
        runtime_handle.spawn(async move {
            for local_path in local_paths {
                mgr.run_single_upload(
                    Arc::clone(&transport),
                    device_id,
                    endpoint_id.clone(),
                    local_path,
                )
                .await;
            }
        });
    }

    /// 取消进行中的文件传输：置位协同取消标志中断分块循环，并立即更新任务状态为 `Cancelled`。
    pub fn cancel_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        if let Some(meta) = self
            .meta
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&transfer_id)
        {
            meta.cancel_flag.store(true, Ordering::Release);
        }
        {
            let mut guard = self
                .streaming_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(task) = guard.get_mut(&transfer_id) {
                if matches!(
                    task.state,
                    TransferState::Completed | TransferState::Cancelled | TransferState::Failed
                ) {
                    return Err("传输任务已处于终态，无法取消".to_owned());
                }
                task.transition_to(TransferState::Cancelled, Utc::now())
                    .map_err(|err| err.to_string())?;
                return Ok(());
            }
        }
        self.service
            .mark_cancelled(transfer_id)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    /// 查询可重试失败/取消任务对应的目标端点、设备 ID 与本地文件路径。
    pub fn retry_target(
        &self,
        transfer_id: TransferId,
    ) -> Result<(Option<DeviceId>, String, String), String> {
        let task = self
            .streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&transfer_id)
            .cloned()
            .or_else(|| self.service.get_task(transfer_id))
            .ok_or_else(|| "未找到需要重试的文件传输任务".to_owned())?;
        if !matches!(task.state, TransferState::Failed | TransferState::Cancelled) {
            return Err("仅失败或已取消的文件传输任务支持重试".to_owned());
        }
        let guard = self.meta.lock().unwrap_or_else(|p| p.into_inner());
        let meta = guard
            .get(&transfer_id)
            .ok_or_else(|| "该任务缺少原始本地文件路径与对端会话信息，请重新选择文件".to_owned())?;
        Ok((
            meta.device_id,
            meta.endpoint_id.clone(),
            meta.local_path.clone(),
        ))
    }

    /// 更新或写入一条流式上传任务的内存快照，供抽屉实时展示进度。
    fn store_streaming_task(&self, task: TransferTask) {
        self.streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(task.id, task);
    }

    /// 执行单个本地文件 64 KiB 流式增量哈希、Plane 3 开流、可取消分块上传与最终速率定格。
    async fn run_single_upload(
        self: &Arc<Self>,
        transport: Arc<dyn PeerTransport>,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        local_path: String,
    ) {
        let file_name = Path::new(&local_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("upload.bin")
            .to_owned();
        let stream = match transport
            .open_bulk_stream(BulkChannelKind::FileTransfer)
            .await
        {
            Ok(s) => s,
            Err(err) => {
                warn!(path = %local_path, "打开 Plane 3 文件传输批量流失败：{err}");
                return;
            }
        };

        let started_at = Instant::now();
        let path_kind = transport.stats().path_kind;
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let mgr_for_cb = Arc::clone(self);
        let meta_template = TransferRuntimeMeta {
            device_id,
            endpoint_id,
            local_path: local_path.clone(),
            started_at,
            finished_throughput_bps: None,
            path_kind,
            cancel_flag: Arc::clone(&cancel_flag),
        };
        let recorded_id = Arc::new(Mutex::new(None::<TransferId>));
        let recorded_id_cb = Arc::clone(&recorded_id);
        let mgr_progress = Arc::clone(self);

        let res = upload_file_streaming(
            &*stream,
            Path::new(&local_path),
            file_name,
            &cancel_flag,
            move |task| {
                let mut rec = recorded_id_cb.lock().unwrap_or_else(|p| p.into_inner());
                if rec.is_none() {
                    *rec = Some(task.id);
                    mgr_for_cb
                        .meta
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(task.id, meta_template.clone());
                }
                mgr_progress.store_streaming_task(task);
            },
        )
        .await;

        let _ = stream.close().await;
        if let Some(tid) = *recorded_id.lock().unwrap_or_else(|p| p.into_inner()) {
            let elapsed = started_at.elapsed().as_secs_f64().max(0.05);
            let final_bytes = match &res {
                Ok(task) => task.transferred_bytes,
                Err(_) => self
                    .streaming_tasks
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&tid)
                    .map(|t| t.transferred_bytes)
                    .unwrap_or(0),
            };
            if let Some(entry) = self
                .meta
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get_mut(&tid)
            {
                entry.finished_throughput_bps = Some((final_bytes as f64 / elapsed) as u64);
            }
        }
    }
}

/// 64 KiB 分块流式上传本地文件：
/// 1. 第一遍以固定 64 KiB 缓冲增量计算 BLAKE3（恒定 O(1) 堆内存，可中途取消）；
/// 2. 发送 `FileTransferFrame::Offer` 并等待 `Accept`（支持 `resume_offset` 定位）；
/// 3. 第二遍按 64 KiB 顺序读盘并逐块发送 `Chunk`，实时回调进度；
/// 4. 发送 `Complete` 并严格等待对端 BLAKE3 校验通过后的最终 `Ack`。
pub async fn upload_file_streaming<F>(
    stream: &dyn BulkStream,
    local_path: &Path,
    file_name: String,
    cancel_flag: &AtomicBool,
    mut on_task_update: F,
) -> Result<TransferTask, AppError>
where
    F: FnMut(TransferTask),
{
    let mut file = tokio::fs::File::open(local_path)
        .await
        .map_err(|err| AppError::Storage(format!("打开待上传文件失败：{err}")))?;
    let total_bytes = file
        .metadata()
        .await
        .map_err(|err| AppError::Storage(format!("读取待上传文件元数据失败：{err}")))?
        .len();

    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; STREAMING_UPLOAD_CHUNK_BYTES];
    loop {
        if cancel_flag.load(Ordering::Acquire) {
            return Err(AppError::Cancelled(
                "计算校验摘要阶段取消了文件传输".to_owned(),
            ));
        }
        let n = file
            .read(&mut buf)
            .await
            .map_err(|err| AppError::Storage(format!("流式读取待上传文件失败：{err}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let blake3_hash = *hasher.finalize().as_bytes();

    let mut task = TransferTask::new(
        TransferTaskSpec {
            direction: TransferDirection::Upload,
            file_name: file_name.clone(),
            local_path: local_path.to_string_lossy().into_owned(),
            remote_path: format!("/incoming/{file_name}"),
            total_bytes,
            chunk_size: STREAMING_UPLOAD_CHUNK_BYTES as u32,
            expected_blake3: Some(blake3_hash),
        },
        Utc::now(),
    )?;
    on_task_update(task.clone());

    let outcome = run_streaming_upload_loop(
        stream,
        &mut file,
        &mut task,
        blake3_hash,
        cancel_flag,
        &mut buf,
        &mut on_task_update,
    )
    .await;

    if let Err(err) = outcome {
        if matches!(err, AppError::Cancelled(_)) {
            let _ = task.transition_to(TransferState::Cancelled, Utc::now());
        } else {
            let _ = task.mark_failed(err.to_string(), Utc::now());
        }
        on_task_update(task);
        return Err(err);
    }

    Ok(task)
}

/// 执行流式上传协议状态机（`Offer` → `Accept` → 64 KiB `Chunk` 循环 → `Complete` → `Ack`）。
async fn run_streaming_upload_loop<F>(
    stream: &dyn BulkStream,
    file: &mut tokio::fs::File,
    task: &mut TransferTask,
    blake3_hash: [u8; 32],
    cancel_flag: &AtomicBool,
    buf: &mut [u8],
    on_task_update: &mut F,
) -> Result<(), AppError>
where
    F: FnMut(TransferTask),
{
    let task_id = task.id;
    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id: task_id,
            file_name: task.file_name.clone(),
            remote_path: task.remote_path.clone(),
            total_bytes: task.total_bytes,
            chunk_size: task.chunk_size,
            blake3_hash,
        }))
        .await?;

    let resume_offset = match stream.recv_frame().await? {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id,
            resume_offset,
        })) if transfer_id == task_id => resume_offset.min(task.total_bytes),
        Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
            return Err(AppError::PermissionDenied(format!(
                "对端拒绝接收文件：{reason}"
            )));
        }
        other => {
            return Err(AppError::Transport(format!(
                "文件传输握手收到非预期响应：{other:?}"
            )));
        }
    };

    task.transition_to(TransferState::InProgress, Utc::now())?;
    if resume_offset > 0 {
        task.record_progress(resume_offset, Utc::now())?;
    }
    on_task_update(task.clone());

    file.seek(SeekFrom::Start(resume_offset))
        .await
        .map_err(|err| AppError::Storage(format!("定位文件续传偏移失败：{err}")))?;

    let mut offset = resume_offset;
    while offset < task.total_bytes {
        if cancel_flag.load(Ordering::Acquire) {
            let reason = "用户取消了文件传输".to_owned();
            let _ = stream
                .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Cancel {
                    transfer_id: task_id,
                    reason: reason.clone(),
                }))
                .await;
            return Err(AppError::Cancelled(reason));
        }
        let remaining = (task.total_bytes - offset).min(buf.len() as u64) as usize;
        let read_n = file
            .read(&mut buf[..remaining])
            .await
            .map_err(|err| AppError::Storage(format!("分块读取待上传文件失败：{err}")))?;
        if read_n == 0 {
            return Err(AppError::Storage(
                "待上传文件在发送途中被截断，已中止传输".to_owned(),
            ));
        }
        stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id: task_id,
                offset,
                data: buf[..read_n].to_vec(),
            }))
            .await?;
        offset = offset.saturating_add(read_n as u64);
        task.record_progress(offset, Utc::now())?;
        on_task_update(task.clone());
    }

    task.transition_to(TransferState::Verifying, Utc::now())?;
    on_task_update(task.clone());

    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
            transfer_id: task_id,
            blake3_hash,
        }))
        .await?;

    match stream.recv_frame().await? {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Ack {
            transfer_id,
            next_offset,
        })) if transfer_id == task_id && next_offset >= task.total_bytes => {
            task.finish_verification(blake3_hash, Utc::now())?;
            on_task_update(task.clone());
            Ok(())
        }
        Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => Err(
            AppError::Transport(format!("对端 BLAKE3 校验失败并拒收：{reason}")),
        ),
        other => Err(AppError::Transport(format!(
            "等待文件完成确认收到非预期帧：{other:?}"
        ))),
    }
}
