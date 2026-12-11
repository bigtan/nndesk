//! 热切换共享路由与直连入站泵，原有批量流始终保留打开时的连接。@author kongweiguang

use crate::{
    control_ingress::ControlIngress,
    control_plane::{ControlPlane, run_bi_stream_router},
    quic_adapter::QuicConn,
    video_display_hub::{IdrCallbackSlots, VideoSendHub},
    video_queue::VideoFrameBacklog,
    video_receiver::{IncomingVideoQueue, run_video_receiver},
    video_sender::IdrNeededCallback,
};
use iroh::endpoint::Connection;
use nndesk_application::AppError;
use nndesk_protocol::{BulkChannelKind, DatagramPacket};
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const HEARTBEAT: &[u8] = b"\xffNNDesk/sidecar/live";

/// 利用认证后的入站 QUIC 计数覆盖静默 UDP 黑洞。专用保活包不进入业务队列。
async fn watch_direct(conn: &noq::Connection) {
    use std::time::Duration;
    let mut tick = tokio::time::interval(Duration::from_millis(15));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_count = conn.stats().udp_rx.datagrams;
    let mut last_seen = tokio::time::Instant::now();
    loop {
        tick.tick().await;
        let count = conn.stats().udp_rx.datagrams;
        if count != last_count {
            last_count = count;
            last_seen = tokio::time::Instant::now();
        }
        if last_seen.elapsed() >= Duration::from_millis(75)
            || conn
                .send_datagram(bytes::Bytes::from_static(HEARTBEAT))
                .is_err()
        {
            return;
        }
    }
}

#[derive(Clone)]
pub(crate) struct MediaRoute(Arc<RwLock<(u64, QuicConn)>>);

impl MediaRoute {
    /// 初次绑定使用零代次，之后每次路径变更都单调递增。
    pub(crate) fn new(conn: Connection) -> Self {
        Self(Arc::new(RwLock::new((0, QuicConn::Iroh(conn)))))
    }
    /// 快照在任何网络等待前释放锁。
    pub(crate) fn snapshot(&self) -> (u64, QuicConn) {
        self.0.read().unwrap().clone()
    }
}

pub(crate) type DatagramItem = Result<Option<DatagramPacket>, AppError>;
pub(crate) struct SidecarMux {
    pub primary: Connection,
    pub writer: crate::control_writer::ControlWriter,
    pub ingress: Arc<ControlIngress>,
    pub route: MediaRoute,
    pub primary_epoch: Arc<AtomicU64>,
    pub video: Arc<VideoSendHub>,
    pub callbacks: IdrCallbackSlots,
    pub queue: Arc<IncomingVideoQueue>,
    pub metrics: Arc<Mutex<VideoFrameBacklog>>,
    pub reset: IdrNeededCallback,
    pub bulk: mpsc::Sender<(
        BulkChannelKind,
        Box<dyn nndesk_application::ports::transport::BulkStream>,
    )>,
    pub datagrams: mpsc::Sender<DatagramItem>,
    pub cancel: CancellationToken,
}

impl SidecarMux {
    /// 先发布新代次再唤醒编码器，避免同步回调生成的 IDR 被送回旧连接。
    pub(crate) fn switch(&self, conn: QuicConn) -> u64 {
        let epoch = {
            let mut route = self.route.0.write().unwrap();
            let epoch = route.0 + 1;
            let primary_epoch = if matches!(conn, QuicConn::Iroh(_)) {
                epoch
            } else {
                epoch + 1
            };
            self.primary_epoch.store(primary_epoch, Ordering::Release);
            *route = (epoch, conn);
            epoch
        };
        for display in self.video.active_displays() {
            self.callbacks.fire(display);
        }
        self.video.wake_all();
        epoch
    }

    /// 所有直连读泵由同一 future 持有，关闭直连不会关闭主流队列。
    pub(crate) async fn serve(
        &self,
        conn: noq::Connection,
        epoch: u64,
        nonce: u64,
        recv: noq::RecvStream,
    ) {
        let direct = QuicConn::Noq(conn.clone());
        let cancel = self.cancel.child_token();
        tokio::select! {
            _ = self.cancel.cancelled()=>(),
            _ = conn.closed()=>(),
            _ = watch_direct(&conn)=>(),
            _ = self.primary.closed()=>(),
            _ = self.ingress.direct(nonce,recv,&self.writer)=>(),
            _ = run_bi_stream_router(direct.clone(),ControlPlane::pending(),self.bulk.clone(),cancel.clone())=>(),
            _ = run_video_receiver(direct.clone(),Arc::new(AtomicU64::new(epoch)),self.queue.clone(),self.metrics.clone(),self.reset.clone(),cancel.clone())=>(),
            _ = pump_datagrams(direct.clone(), self.datagrams.clone(),cancel.clone())=>(),
        }
        cancel.cancel();
    }
}

/// 单条路径退出只终结自身接收泵，主路径仍负责会话终态。
pub(crate) async fn pump_datagrams(
    conn: QuicConn,
    tx: mpsc::Sender<DatagramItem>,
    cancel: CancellationToken,
) {
    let future = async {
        loop {
            let packet = match conn.read_datagram().await {
                Ok(raw) if matches!(conn, QuicConn::Noq(_)) && raw.as_ref() == HEARTBEAT => {
                    continue;
                }
                Ok(raw) => DatagramPacket::decode(&raw)
                    .map(Some)
                    .map_err(AppError::from),
                Err(err) => {
                    if matches!(conn, QuicConn::Iroh(_)) {
                        let result = match err {
                            noq::ConnectionError::ApplicationClosed(_)
                            | noq::ConnectionError::LocallyClosed => Ok(None),
                            other => Err(AppError::Transport(other.to_string())),
                        };
                        let _ = tx.send(result).await;
                    }
                    break;
                }
            };
            if tx.send(packet).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {_=future=>(),_=cancel.cancelled()=>()}
}
