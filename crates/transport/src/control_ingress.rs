//! 两路可靠控制流共享一个交付游标，以切换标记划分顺序。@author kongweiguang

use crate::{
    bulk_stream::read_length_prefixed_frame,
    control_decode::{ControlFrameDecode, decode_control_frame_tolerant},
    control_plane::ControlPlane,
};
use nndesk_application::AppError;
use nndesk_protocol::{ControlMessage, MAX_CONTROL_FRAME_BYTES, P2pUpgradeMessage as Signal};
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};

pub(crate) type ControlItem = Result<Option<ControlMessage>, AppError>;

#[derive(Default)]
struct Cursor {
    nonce: Option<u64>,
    delivered: u64,
    skip: u64,
}

pub(crate) struct ControlIngress {
    cursor: Mutex<Cursor>,
    tx: mpsc::Sender<ControlItem>,
}

/// 未知的后续协议变体可跳过，已知帧损坏保留错误。
async fn next(recv: &mut noq::RecvStream) -> ControlItem {
    while let Some(frame) = read_length_prefixed_frame(recv, MAX_CONTROL_FRAME_BYTES).await? {
        match decode_control_frame_tolerant(&frame)? {
            ControlFrameDecode::Known(msg) => return Ok(Some(msg)),
            ControlFrameDecode::UnknownVariant(tag) => tracing::warn!(tag, "跳过未知控制帧"),
        }
    }
    Ok(None)
}

impl ControlIngress {
    /// 有界交付通道把业务背压传回两条 QUIC 流。
    pub(crate) fn new() -> (Arc<Self>, mpsc::Receiver<ControlItem>) {
        let (tx, rx) = mpsc::channel(64);
        (
            Arc::new(Self {
                cursor: Mutex::default(),
                tx,
            }),
            rx,
        )
    }

    /// 常驻主流的完整帧读取不因应用取消单次接收而丢失半帧。
    pub(crate) async fn primary(&self, control: Arc<ControlPlane>) {
        let result = async {
            if !control.wait_ready().await? {
                return Ok(None);
            }
            let mut guard = control.recv.lock().await;
            let Some(recv) = guard.as_mut() else {
                return Ok(None);
            };
            while let Some(msg) = next(recv).await? {
                match msg {
                    ControlMessage::P2pUpgradeSignal(Signal::ControlReceipt {
                        session_nonce,
                        delivered,
                    }) => {
                        control.receipt(session_nonce, delivered).await;
                        continue;
                    }
                    ControlMessage::P2pUpgradeSignal(Signal::ResumePrimary {
                        session_nonce,
                        acknowledged,
                    }) => {
                        let mut cursor = self.cursor.lock().await;
                        if cursor.nonce == Some(session_nonce) {
                            cursor.skip = cursor.delivered.saturating_sub(acknowledged);
                            cursor.nonce = None;
                        }
                        continue;
                    }
                    ControlMessage::P2pUpgradeSignal(Signal::DirectSwitchReady {
                        session_nonce,
                        ..
                    }) => {
                        *self.cursor.lock().await = Cursor {
                            nonce: Some(session_nonce),
                            ..Default::default()
                        };
                    }
                    ControlMessage::P2pUpgradeSignal(_) => (),
                    _ => {
                        let mut cursor = self.cursor.lock().await;
                        if cursor.skip > 0 {
                            cursor.skip -= 1;
                            continue;
                        }
                    }
                }
                if self.tx.send(Ok(Some(msg))).await.is_err() {
                    break;
                }
            }
            Ok(None)
        }
        .await;
        let _ = self.tx.send(result).await;
    }

    /// 收到双方栅栏后才启动直连读取，重放游标与业务入队在同一临界区提交。
    pub(crate) async fn direct(
        &self,
        nonce: u64,
        mut recv: noq::RecvStream,
        primary: &crate::control_writer::ControlWriter,
    ) -> Result<(), AppError> {
        while let Some(msg) = next(&mut recv).await? {
            if matches!(msg, ControlMessage::P2pUpgradeSignal(_)) {
                return Err(AppError::Transport("直连控制流收到主路径专属信令".into()));
            }
            let delivered = {
                let mut cursor = self.cursor.lock().await;
                if cursor.nonce != Some(nonce) {
                    break;
                }
                if self.tx.send(Ok(Some(msg))).await.is_err() {
                    break;
                }
                cursor.delivered += 1;
                cursor.delivered
            };
            primary
                .write(ControlMessage::P2pUpgradeSignal(Signal::ControlReceipt {
                    session_nonce: nonce,
                    delivered,
                }))
                .await?;
        }
        Ok(())
    }
}
