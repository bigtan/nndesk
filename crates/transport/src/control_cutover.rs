//! 主控制流上的切换栅栏、累计确认与有界重放。@author kongweiguang

use crate::control_plane::ControlPlane;
use nndesk_application::AppError;
use nndesk_protocol::{ControlMessage, P2pUpgradeMessage as Signal, encode_control_frame};
use std::collections::VecDeque;

pub(crate) struct DirectWriter {
    nonce: u64,
    stream: noq::SendStream,
    connection: noq::Connection,
    acknowledged: u64,
    pending: VecDeque<Vec<u8>>,
    bytes: usize,
}

/// 保留错误原因供会话层决定是否关闭主连接。
fn failed(err: impl std::fmt::Display) -> AppError {
    AppError::Transport(err.to_string())
}

impl ControlPlane {
    /// 主流写锁也是业务顺序锁，标记与新写端的发布之间没有可插入业务帧的空隙。
    pub(crate) async fn cutover(
        &self,
        nonce: u64,
        epoch: u32,
        stream: noq::SendStream,
        connection: noq::Connection,
    ) -> Result<(), AppError> {
        let mut primary = self.send.lock().await;
        let marker = ControlMessage::P2pUpgradeSignal(Signal::DirectSwitchReady {
            session_nonce: nonce,
            switch_epoch: epoch,
        });
        primary
            .as_mut()
            .ok_or_else(|| failed("主控制流未建立"))?
            .write_all(&encode_control_frame(&marker)?)
            .await
            .map_err(failed)?;
        *self.direct.lock().await = Some(DirectWriter {
            nonce,
            stream,
            connection,
            acknowledged: 0,
            pending: VecDeque::new(),
            bytes: 0,
        });
        Ok(())
    }

    /// 只有同轮且落在已发送范围内的累计确认可以释放重放缓冲。
    pub(crate) async fn receipt(&self, nonce: u64, delivered: u64) {
        if let Some(writer) = self.direct.lock().await.as_mut()
            && writer.nonce == nonce
            && delivered <= writer.acknowledged + writer.pending.len() as u64
        {
            while writer.acknowledged < delivered {
                writer.bytes -= writer.pending.pop_front().expect("确认范围已校验").len();
                writer.acknowledged += 1;
            }
        }
    }

    /// 先声明重放起点，再按原写入顺序恢复所有未确认消息。
    async fn replay(primary: &mut noq::SendStream, writer: DirectWriter) -> Result<(), AppError> {
        let resume = Signal::ResumePrimary {
            session_nonce: writer.nonce,
            acknowledged: writer.acknowledged,
        };
        primary
            .write_all(&encode_control_frame(&ControlMessage::P2pUpgradeSignal(
                resume,
            ))?)
            .await
            .map_err(failed)?;
        for frame in writer.pending {
            primary.write_all(&frame).await.map_err(failed)?;
        }
        Ok(())
    }

    /// 旧轮的关闭事件不能撤销下一轮已发布的写端。
    pub(crate) async fn failback(&self, nonce: u64) -> Result<(), AppError> {
        let mut primary = self.send.lock().await;
        let mut direct = self.direct.lock().await;
        if direct.as_ref().is_some_and(|writer| writer.nonce == nonce) {
            Self::replay(
                primary.as_mut().ok_or_else(|| failed("主流已关闭"))?,
                direct.take().expect("已匹配轮次"),
            )
            .await?;
        }
        Ok(())
    }

    /// 保存完整帧后才写入可撤销的链路，写半帧时仍可在主流从帧头重放。
    pub(crate) async fn write(&self, msg: &ControlMessage) -> Result<(), AppError> {
        if !self.wait_ready().await? {
            return Err(failed("主控制流已关闭"));
        }
        let encoded = encode_control_frame(msg)?;
        let mut guard = self.send.lock().await;
        let primary = guard.as_mut().ok_or_else(|| failed("主流不可用"))?;
        if matches!(msg, ControlMessage::P2pUpgradeSignal(_)) {
            return primary.write_all(&encoded).await.map_err(failed);
        }
        let mut direct = self.direct.lock().await;
        if let Some(writer) = direct.as_mut() {
            if writer.pending.len() < 256 && writer.bytes + encoded.len() <= 8 * 1024 * 1024 {
                writer.bytes += encoded.len();
                writer.pending.push_back(encoded);
                if writer
                    .stream
                    .write_all(writer.pending.back().expect("完整帧已缓存"))
                    .await
                    .is_ok()
                {
                    return Ok(());
                }
                writer.connection.close(0u32.into(), b"control write");
                return Self::replay(primary, direct.take().expect("存在直连写端")).await;
            }
            writer.connection.close(0u32.into(), b"control backlog");
            Self::replay(primary, direct.take().expect("存在直连写端")).await?;
        }
        primary.write_all(&encoded).await.map_err(failed)
    }
}
