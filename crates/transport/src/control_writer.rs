//! 所有控制写入经同一 FIFO 提交，调用方撤销等待也不会取消半帧。@author kongweiguang

use crate::control_plane::ControlPlane;
use nndesk_application::AppError;
use nndesk_protocol::ControlMessage;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub(crate) enum WriteOp {
    Message(ControlMessage),
    Cutover {
        nonce: u64,
        epoch: u32,
        stream: noq::SendStream,
        connection: noq::Connection,
    },
    Failback(u64),
}

type Completion = oneshot::Sender<Result<(), AppError>>;
type Request = (WriteOp, Option<Completion>);
#[derive(Clone)]
pub(crate) struct ControlWriter(mpsc::Sender<Request>);

impl ControlWriter {
    /// 一条主控制流只拥有一个写任务，标记自然排在此前投递的异步键鼠事件之后。
    pub(crate) fn start(
        control: Arc<ControlPlane>,
        shutdown: CancellationToken,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (sender, mut requests) = mpsc::channel::<Request>(64);
        let run = async move {
            while let Some((op, completion)) = requests.recv().await {
                let result = match op {
                    WriteOp::Message(message) => control.write(&message).await,
                    WriteOp::Cutover {
                        nonce,
                        epoch,
                        stream,
                        connection,
                    } => control.cutover(nonce, epoch, stream, connection).await,
                    WriteOp::Failback(nonce) => control.failback(nonce).await,
                };
                if let Some(completion) = completion {
                    let _ = completion.send(result);
                } else if let Err(err) = result {
                    tracing::warn!(%err,"异步控制帧写入失败");
                }
            }
        };
        let task = tokio::spawn(async move {
            tokio::select! {_=run=>(),_=shutdown.cancelled()=>()}
        });
        (Self(sender), task)
    }

    /// 同步入队保留容量上限，调用方可立即响应过载。
    pub(crate) fn enqueue(&self, message: ControlMessage) -> bool {
        self.0.try_send((WriteOp::Message(message), None)).is_ok()
    }

    /// 应答只表示完整帧写入或路由恢复完成，丢弃应答接收端不会破坏顺序。
    pub(crate) async fn submit(&self, op: WriteOp) -> Result<(), AppError> {
        let (send, recv) = oneshot::channel();
        self.0
            .send((op, Some(send)))
            .await
            .map_err(|_| AppError::Transport("控制写队列已关闭".into()))?;
        recv.await
            .map_err(|_| AppError::Transport("控制写任务已关闭".into()))?
    }

    /// 信令与业务共享入队时序，由写端统一裁定使用的连接。
    pub(crate) async fn write(&self, message: ControlMessage) -> Result<(), AppError> {
        self.submit(WriteOp::Message(message)).await
    }
}
