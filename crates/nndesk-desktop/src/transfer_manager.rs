//! 文件传输实时追踪、取消与重试管理器（`TransferManager`）：
//! 包装 `FileTransferService`，记录每条传输任务的起始时刻、实时吞吐率（`bytes / elapsed`）、
//! 传输路径类型、协同取消标志与源文件路径，彻底消除假速率与不可取消/不可重试问题。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use nndesk_application::{
    BulkChannelKind, FileTransferService, SendBytesOptions, ports::transport::PeerTransport,
};
use nndesk_domain::{DeviceId, TransferId, TransferState, TransportPathKind};
use nndesk_ui::TransferProgressItem;
use tracing::warn;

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

/// 桌面端文件传输运行时协调器。
pub struct TransferManager {
    service: Arc<FileTransferService>,
    meta: Mutex<HashMap<TransferId, TransferRuntimeMeta>>,
}

impl TransferManager {
    /// 绑定应用层 `FileTransferService` 创建传输管理器。
    pub fn new(service: Arc<FileTransferService>) -> Arc<Self> {
        Arc::new(Self {
            service,
            meta: Mutex::new(HashMap::new()),
        })
    }

    /// 返回当前全部文件传输任务快照，附带真实计算吞吐率与传输路径标签。
    pub fn list_progress_items(&self) -> Vec<TransferProgressItem> {
        let tasks = self.service.list_tasks();
        let meta_guard = self.meta.lock().unwrap_or_else(|p| p.into_inner());
        tasks
            .into_iter()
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

    /// 异步启动一批本地文件上传任务，实时记录吞吐率并支持中途协同取消。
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
            .service
            .get_task(transfer_id)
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

    /// 执行单个本地文件读取、Plane 3 开流、可取消 BLAKE3 分块上传与最终速率定格。
    async fn run_single_upload(
        self: &Arc<Self>,
        transport: Arc<dyn PeerTransport>,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        local_path: String,
    ) {
        let data = match tokio::fs::read(&local_path).await {
            Ok(bytes) => bytes,
            Err(err) => {
                warn!(path = %local_path, "读取待上传本地文件失败：{err}");
                return;
            }
        };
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

        let res = self
            .service
            .send_bytes_with_cancel(
                &*stream,
                SendBytesOptions {
                    file_name: file_name.clone(),
                    local_path,
                    remote_path: format!("/incoming/{file_name}"),
                    chunk_size: None,
                    cancel_flag,
                },
                &data,
                Some(Box::new(move |task_id| {
                    *recorded_id_cb.lock().unwrap_or_else(|p| p.into_inner()) = Some(task_id);
                    mgr_for_cb
                        .meta
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(task_id, meta_template);
                })),
            )
            .await;

        let _ = stream.close().await;
        if let Some(tid) = *recorded_id.lock().unwrap_or_else(|p| p.into_inner()) {
            let elapsed = started_at.elapsed().as_secs_f64().max(0.05);
            let final_bytes = match &res {
                Ok(task) => task.transferred_bytes,
                Err(_) => self
                    .service
                    .get_task(tid)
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
