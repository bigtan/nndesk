//! 文件传输用例编排服务：通过 Plane 3 低优先级流分块续传，并强制完成 BLAKE3 摘要终验。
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

/// 文件传输编排服务：管理任务列表、分块发送、接收重组与 BLAKE3 完整性校验闭环。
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

    /// 通过 `BulkStream` 发送内存载荷（或由调用方流式提供的文件分片）并等待对端接受与 BLAKE3 终验。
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
        let task_id = task.id;
        self.store_task(task.clone());

        stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
                transfer_id: task_id,
                file_name,
                remote_path,
                total_bytes: data.len() as u64,
                chunk_size,
                blake3_hash,
            }))
            .await?;

        let resume_offset = match stream.recv_frame().await? {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Accept {
                transfer_id,
                resume_offset,
            })) if transfer_id == task_id => resume_offset.min(data.len() as u64),
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
                task.mark_failed(reason.clone(), Utc::now())?;
                self.store_task(task);
                return Err(AppError::PermissionDenied(format!(
                    "对端拒绝接收文件：{reason}"
                )));
            }
            other => {
                let reason = format!("文件传输握手收到非预期响应：{other:?}");
                task.mark_failed(reason.clone(), Utc::now())?;
                self.store_task(task);
                return Err(AppError::Transport(reason));
            }
        };

        task.transition_to(TransferState::InProgress, Utc::now())?;
        if resume_offset > 0 {
            task.record_progress(resume_offset, Utc::now())?;
        }
        self.store_task(task.clone());

        let mut offset = resume_offset as usize;
        let step = chunk_size as usize;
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

        task.finish_verification(blake3_hash, Utc::now())?;
        self.store_task(task.clone());
        Ok(task)
    }

    /// 接收端处理单条文件传输流：接收 Offer → 回复 Accept → 组装分块 → 独立重算 BLAKE3 校验完整性。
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
                    if offset != buffer.len() as u64 {
                        task.mark_failed("收到乱序或不连续文件分块", Utc::now())?;
                        self.store_task(task);
                        return Err(AppError::Transport("收到乱序或不连续文件分块".to_owned()));
                    }
                    buffer.extend_from_slice(&data);
                    task.record_progress(buffer.len() as u64, Utc::now())?;
                    self.store_task(task.clone());
                }
                BulkFrame::FileTransfer(FileTransferFrame::Complete {
                    transfer_id: id, ..
                }) if id == transfer_id => {
                    task.transition_to(TransferState::Verifying, Utc::now())?;
                    let actual_hash = compute_blake3(&buffer);
                    let verify_result = task.finish_verification(actual_hash, Utc::now());
                    self.store_task(task.clone());
                    verify_result?;
                    return Ok((task, buffer));
                }
                BulkFrame::FileTransfer(FileTransferFrame::Cancel { reason, .. }) => {
                    task.transition_to(TransferState::Cancelled, Utc::now())?;
                    self.store_task(task);
                    return Err(AppError::Cancelled(reason));
                }
                other => {
                    task.mark_failed(format!("收到非预期传输帧：{other:?}"), Utc::now())?;
                    self.store_task(task);
                    return Err(AppError::Transport(format!("收到非预期传输帧：{other:?}")));
                }
            }
        }

        task.mark_failed("文件传输流在完成前意外中断", Utc::now())?;
        self.store_task(task);
        Err(AppError::Transport("文件传输流在完成前意外中断".to_owned()))
    }

    /// 覆盖写入任务表快照。
    fn store_task(&self, task: TransferTask) {
        let mut guard = self.tasks.lock().expect("transfer tasks mutex poisoned");
        guard.insert(task.id, task);
    }
}
