//! 文件传输用例编排服务：通过 Plane 3 低优先级流分块续传，强制接收端 BLAKE3 实测回执确认后才标记完成。
//!
//! @author kongweiguang

use std::{collections::BTreeMap, sync::Mutex};

use chrono::Utc;
use nndesk_domain::{
    DEFAULT_TRANSFER_CHUNK_SIZE, TransferDirection, TransferId, TransferState, TransferTask,
    TransferTaskSpec,
};
use nndesk_protocol::{BulkFrame, FileTransferFrame, bulk::compute_blake3};

use crate::{error::AppError, ports::transport::BulkStream};

/// 文件传输编排服务：管理任务列表、分块发送、接收重组与双向 BLAKE3 完整性校验闭环。
#[derive(Default)]
pub struct FileTransferService {
    tasks: Mutex<BTreeMap<TransferId, TransferTask>>,
}

impl FileTransferService {
    /// 创建空的文件传输编排服务。
    pub fn new() -> Self {
        Self::default()
    }

    /// 列出全部文件传输任务快照，供主控制台右侧文件传输抽屉展示。
    pub fn list_tasks(&self) -> Vec<TransferTask> {
        let guard = self.tasks.lock().expect("transfer tasks mutex poisoned");
        guard.values().cloned().collect()
    }

    /// 查询单个传输任务状态。
    pub fn get_task(&self, id: TransferId) -> Option<TransferTask> {
        let guard = self.tasks.lock().expect("transfer tasks mutex poisoned");
        guard.get(&id).cloned()
    }

    /// 通过 `BulkStream` 分块发送载荷并等待对端完成 BLAKE3 校验后的最终 `Ack`，任何故障均落入 `Failed` 终态。
    pub async fn send_bytes(
        &self,
        stream: &dyn BulkStream,
        file_name: String,
        local_path: String,
        remote_path: String,
        data: &[u8],
        chunk_size: Option<u32>,
    ) -> Result<TransferTask, AppError> {
        let chunk_size = chunk_size.unwrap_or(DEFAULT_TRANSFER_CHUNK_SIZE);
        let blake3_hash = compute_blake3(data);
        let now = Utc::now();
        let mut task = TransferTask::new(
            TransferTaskSpec {
                direction: TransferDirection::Upload,
                file_name: file_name.clone(),
                local_path,
                remote_path: remote_path.clone(),
                total_bytes: data.len() as u64,
                chunk_size,
                expected_blake3: Some(blake3_hash),
            },
            now,
        )?;
        self.store_task(task.clone());

        let result = self.run_send_loop(stream, &mut task, data).await;

        if let Err(err) = result {
            self.fail_and_persist(&mut task, err.to_string());
            return Err(err);
        }
        Ok(task)
    }

    /// 接收端处理单条文件传输流：先验偏移与长度边界再写入缓冲区，独立重算 BLAKE3 并回发最终 `Ack`/`Reject`。
    pub async fn receive_bytes(
        &self,
        stream: &dyn BulkStream,
        local_save_path: String,
    ) -> Result<(TransferTask, Vec<u8>), AppError> {
        let (transfer_id, file_name, remote_path, total_bytes, chunk_size, expected_hash) =
            match stream.recv_frame().await? {
                Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
                    transfer_id,
                    file_name,
                    remote_path,
                    total_bytes,
                    chunk_size,
                    blake3_hash,
                })) => (
                    transfer_id,
                    file_name,
                    remote_path,
                    total_bytes,
                    chunk_size,
                    blake3_hash,
                ),
                other => {
                    return Err(AppError::Transport(format!(
                        "期望 FileTransferFrame::Offer，收到 {other:?}"
                    )));
                }
            };

        let mut task = TransferTask::new(
            TransferTaskSpec {
                direction: TransferDirection::Download,
                file_name,
                local_path: local_save_path,
                remote_path,
                total_bytes,
                chunk_size,
                expected_blake3: Some(expected_hash),
            },
            Utc::now(),
        )?;
        task.id = transfer_id;
        task.transition_to(TransferState::InProgress, Utc::now())?;
        self.store_task(task.clone());

        let result = self
            .run_receive_loop(stream, &mut task, transfer_id, total_bytes)
            .await;

        match result {
            Ok(buffer) => Ok((task, buffer)),
            Err(err) => {
                self.fail_and_persist(&mut task, err.to_string());
                Err(err)
            }
        }
    }

    /// 执行发送端握手、分块传输与等待接收端校验回执的内部闭环。
    async fn run_send_loop(
        &self,
        stream: &dyn BulkStream,
        task: &mut TransferTask,
        data: &[u8],
    ) -> Result<(), AppError> {
        let task_id = task.id;
        let blake3_hash = task
            .expected_blake3
            .ok_or_else(|| AppError::Internal("上传任务缺少 BLAKE3 期望摘要".to_owned()))?;
        stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
                transfer_id: task_id,
                file_name: task.file_name.clone(),
                remote_path: task.remote_path.clone(),
                total_bytes: data.len() as u64,
                chunk_size: task.chunk_size,
                blake3_hash,
            }))
            .await?;

        let resume_offset = match stream.recv_frame().await? {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Accept {
                transfer_id,
                resume_offset,
            })) if transfer_id == task_id => resume_offset.min(data.len() as u64),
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
        self.store_task(task.clone());

        let mut offset = resume_offset as usize;
        let step = task.chunk_size as usize;
        while offset < data.len() {
            let end = (offset + step).min(data.len());
            stream
                .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                    transfer_id: task_id,
                    offset: offset as u64,
                    data: data[offset..end].to_vec(),
                }))
                .await?;
            offset = end;
            task.record_progress(offset as u64, Utc::now())?;
            self.store_task(task.clone());
        }

        task.transition_to(TransferState::Verifying, Utc::now())?;
        self.store_task(task.clone());

        stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
                transfer_id: task_id,
                blake3_hash,
            }))
            .await?;

        // 严格等待接收端独立完成 BLAKE3 校验并回发最终 Ack，绝不伪造发送端成功态。
        match stream.recv_frame().await? {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Ack {
                transfer_id,
                next_offset,
            })) if transfer_id == task_id && next_offset == data.len() as u64 => {
                task.finish_verification(blake3_hash, Utc::now())?;
                self.store_task(task.clone());
                Ok(())
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject {
                transfer_id,
                reason,
            })) if transfer_id == task_id => {
                Err(AppError::Transport(format!("接收端校验失败：{reason}")))
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Cancel {
                transfer_id,
                reason,
            })) if transfer_id == task_id => {
                let _ = task.transition_to(TransferState::Cancelled, Utc::now());
                self.store_task(task.clone());
                Err(AppError::Cancelled(reason))
            }
            other => Err(AppError::Transport(format!(
                "等待接收端终验确认收到非预期帧：{other:?}"
            ))),
        }
    }

    /// 执行接收端响应、边界预检、分块组装与 BLAKE3 终验回执的内部闭环。
    async fn run_receive_loop(
        &self,
        stream: &dyn BulkStream,
        task: &mut TransferTask,
        transfer_id: TransferId,
        total_bytes: u64,
    ) -> Result<Vec<u8>, AppError> {
        stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Accept {
                transfer_id,
                resume_offset: 0,
            }))
            .await?;

        let mut buffer = Vec::with_capacity(total_bytes.min(16 * 1024 * 1024) as usize);
        while let Some(frame) = stream.recv_frame().await? {
            match frame {
                BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                    transfer_id: id,
                    offset,
                    data,
                }) if id == transfer_id => {
                    let expected_offset = buffer.len() as u64;
                    let end_offset = offset.checked_add(data.len() as u64);
                    if offset != expected_offset || end_offset.is_none_or(|end| end > total_bytes) {
                        let reason = "收到乱序或超出声明总长度的非法文件分块".to_owned();
                        let _ = stream
                            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                                transfer_id,
                                reason: reason.clone(),
                            }))
                            .await;
                        return Err(AppError::Transport(reason));
                    }
                    // 仅在严格通过偏移和总长度校验后才拷贝数据，避免恶意超大块撑爆内存。
                    buffer.extend_from_slice(&data);
                    task.record_progress(buffer.len() as u64, Utc::now())?;
                    self.store_task(task.clone());
                }
                BulkFrame::FileTransfer(FileTransferFrame::Complete {
                    transfer_id: id, ..
                }) if id == transfer_id => {
                    task.transition_to(TransferState::Verifying, Utc::now())?;
                    let actual_hash = compute_blake3(&buffer);
                    if let Err(err) = task.finish_verification(actual_hash, Utc::now()) {
                        self.store_task(task.clone());
                        let _ = stream
                            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                                transfer_id,
                                reason: err.to_string(),
                            }))
                            .await;
                        return Err(AppError::Domain(err));
                    }
                    stream
                        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Ack {
                            transfer_id,
                            next_offset: total_bytes,
                        }))
                        .await?;
                    self.store_task(task.clone());
                    return Ok(buffer);
                }
                BulkFrame::FileTransfer(FileTransferFrame::Cancel { reason, .. }) => {
                    let _ = task.transition_to(TransferState::Cancelled, Utc::now());
                    self.store_task(task.clone());
                    return Err(AppError::Cancelled(reason));
                }
                other => {
                    return Err(AppError::Transport(format!("收到非预期传输帧：{other:?}")));
                }
            }
        }

        Err(AppError::Transport("文件传输流在完成前意外中断".to_owned()))
    }

    /// 统一将尚未进入终态的失败任务落库为 `Failed`，杜绝异常路径遗留僵尸任务。
    fn fail_and_persist(&self, task: &mut TransferTask, reason: String) {
        if !matches!(
            task.state,
            TransferState::Completed | TransferState::Cancelled | TransferState::Failed
        ) {
            let _ = task.mark_failed(reason, Utc::now());
        }
        self.store_task(task.clone());
    }

    /// 覆盖写入任务表快照。
    fn store_task(&self, task: TransferTask) {
        let mut guard = self.tasks.lock().expect("transfer tasks mutex poisoned");
        guard.insert(task.id, task);
    }
}
