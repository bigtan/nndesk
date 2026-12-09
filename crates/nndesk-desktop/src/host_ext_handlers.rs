//! 桌面内嵌被控端扩展指令执行器（`MobileViewportFitRequest`、`ListAppsCatalogV2` 与 `WebRtcSignal` 数据面升级桥）。
//!
//! 设计原因与约束：
//! - **Write-Ahead 视口自适应**：通过 `HostPowerControlPort::apply_mobile_viewport_fit` 接入 `@desktop-infra`
//!   Write-Ahead 窗口账本，有界阻塞线程池执行并始终回发 `MobileViewportFitAck`；
//! - **增强应用目录 V2**：有界异步调用 `list_apps_catalog_v2()` 并回发 `AppsCatalogV2`；
//! - **Scheme B WebRTC P2P 升级桥**：接收浏览器经已鉴权 Plane 0 发来的 `WebRtcSignal`，驱动 `WebRtcHostBridge`
//!   完成 SDP `Answer`、Trickle ICE、`1.8s` 首帧憋帧、`2.5s` 软回退，以及 `nndesk-ctrl` / `nndesk-media` /
//!   `nndesk-bulk`（含奇数子流 ID 虚拟 `BulkStream` 复用既有安全文件/目录/终端处理器）双向分流。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use nndesk_application::{
    AppError, BulkChannelKind, ControlMessage,
    ports::{
        system::HostPowerControlPort,
        transport::{BulkStream, PeerTransport},
    },
};
use nndesk_media::HostMediaRunner;
use nndesk_protocol::{BulkFrame, DatagramPacket, MobileViewportFitParams, WebRtcSignalKind};
use nndesk_transport::{
    DisplayIdrNeededCallback, IrohPeerTransport, WebRtcHostBridge, WebRtcHostBridgeConfig,
    WebRtcInboundEvent,
};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    host_bulk::{BulkStreamTaskCtx, handle_bulk_stream},
    host_control::HostPowerSessionGuard,
    host_pumps::subordinate::SubordinateDisplayMap,
    host_service::HostRuntimeDeps,
};

const EXT_OS_OP_TIMEOUT: Duration = Duration::from_secs(6);

/// 将 WebRTC `nndesk-bulk` 上的单个 `(BulkChannelKind, stream_id)` 多路复用子流适配为标准 `BulkStream` Trait，
/// 使浏览器 P2P 升级后的 64KiB 流式文件收发、目录浏览、端口映射与终端 100% 复用既有 QUIC Plane 3 业务处理器。
struct WebRtcSubstreamBulkAdapter {
    bridge: WebRtcHostBridge,
    kind: BulkChannelKind,
    stream_id: u32,
    rx: AsyncMutex<mpsc::Receiver<BulkFrame>>,
    substreams: Arc<Mutex<HashMap<u32, mpsc::Sender<BulkFrame>>>>,
}

#[async_trait::async_trait]
impl BulkStream for WebRtcSubstreamBulkAdapter {
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        if self
            .bridge
            .try_send_bulk_frame(self.kind, self.stream_id, frame)?
        {
            Ok(())
        } else {
            Err(AppError::Transport(
                "WebRTC nndesk-bulk 通道未就绪或已回退".to_owned(),
            ))
        }
    }

    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        Ok(self.rx.lock().await.recv().await)
    }

    async fn close(&self) -> Result<(), AppError> {
        self.substreams
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.stream_id);
        Ok(())
    }
}

/// 单会话持有的可选 WebRTC P2P 数据面升级槽：未收到浏览器 `Offer` 时零开销休眠。
#[derive(Clone)]
pub(crate) struct WebRtcSessionSlot {
    bridge: Arc<Mutex<Option<WebRtcHostBridge>>>,
    ctrl_inject_tx: mpsc::Sender<ControlMessage>,
    dgram_inject_tx: mpsc::Sender<DatagramPacket>,
}

impl WebRtcSessionSlot {
    /// 创建单会话 WebRTC 升级槽及注入给 Plane 0 / Plane 1 接收循环的通道接收端。
    pub(crate) fn new() -> (
        Self,
        mpsc::Receiver<ControlMessage>,
        mpsc::Receiver<DatagramPacket>,
    ) {
        let (ctrl_tx, ctrl_rx) = mpsc::channel(128);
        let (dgram_tx, dgram_rx) = mpsc::channel(256);
        (
            Self {
                bridge: Arc::new(Mutex::new(None)),
                ctrl_inject_tx: ctrl_tx,
                dgram_inject_tx: dgram_tx,
            },
            ctrl_rx,
            dgram_rx,
        )
    }

    /// 返回共享桥句柄槽引用，供 `SubordinateDisplayMap` 在视频帧出队热路径上零分配探测 P2P 通道。
    pub(crate) fn bridge_arc(&self) -> Arc<Mutex<Option<WebRtcHostBridge>>> {
        Arc::clone(&self.bridge)
    }

    /// 读取当前活跃 `WebRtcHostBridge` 克隆句柄。
    pub(crate) fn current_bridge(&self) -> Option<WebRtcHostBridge> {
        self.bridge
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 优先经已升级的 WebRTC `nndesk-ctrl` 发送控制帧，未升级或已软回退时走 QUIC Plane 0。
    pub(crate) async fn send_control_prefer_p2p(
        &self,
        peer: &IrohPeerTransport,
        msg: &ControlMessage,
    ) -> Result<(), AppError> {
        if let Some(bridge) = self.current_bridge()
            && bridge.try_send_control(msg).unwrap_or(false)
        {
            return Ok(());
        }
        peer.send_control(msg).await
    }

    /// 优先经已升级的 WebRTC `nndesk-media` 发送音频或 `TelemetryPong` Datagram，否则走 QUIC Plane 1。
    pub(crate) async fn send_datagram_prefer_p2p(
        &self,
        peer: &IrohPeerTransport,
        pkt: &DatagramPacket,
    ) -> Result<(), AppError> {
        if let Some(bridge) = self.current_bridge()
            && bridge.try_send_datagram(pkt).unwrap_or(false)
        {
            return Ok(());
        }
        peer.send_datagram(pkt).await
    }

    /// 关闭活跃 WebRTC 桥并释放全部本地 ICE UDP 套接字。
    pub(crate) fn shutdown(&self) {
        if let Some(bridge) = self.bridge.lock().unwrap_or_else(|p| p.into_inner()).take() {
            bridge.shutdown();
        }
    }

    /// 处理经 Plane 0 收到的 `ControlMessage::WebRtcSignal`（`Offer` / `IceCandidate` / `FallbackRelay`）。
    pub(crate) fn handle_signal(
        &self,
        kind: WebRtcSignalKind,
        payload: String,
        args: WebRtcOfferDeps,
    ) {
        match kind {
            WebRtcSignalKind::Offer => {
                let slot = self.clone();
                tokio::spawn(async move {
                    slot.accept_browser_offer(payload, args).await;
                });
            }
            WebRtcSignalKind::IceCandidate | WebRtcSignalKind::FallbackRelay => {
                if let Some(bridge) = self.current_bridge() {
                    bridge.handle_signal(kind, &payload);
                }
            }
            _ => {}
        }
    }

    async fn accept_browser_offer(&self, offer_sdp: String, deps: WebRtcOfferDeps) {
        self.shutdown();
        let (sig_tx, mut sig_rx) = mpsc::channel::<ControlMessage>(64);
        let (in_tx, mut in_rx) = mpsc::channel::<WebRtcInboundEvent>(256);

        let peer_sig = Arc::clone(&deps.peer);
        let cancel_sig = deps.cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_sig.cancelled() => break,
                    maybe = sig_rx.recv() => match maybe {
                        Some(sig) => {
                            if peer_sig.send_control(&sig).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
        });

        let primary_idr = Arc::clone(&deps.primary_runner);
        let sub_idr = deps.subordinate_runners.clone();
        let on_idr: DisplayIdrNeededCallback = Arc::new(move |display_id| {
            let hit_sub = sub_idr.request_idr_for(display_id);
            if !hit_sub
                && let Some(runner) = primary_idr
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
            {
                runner.request_idr();
            }
        });

        let (bridge, _) = match WebRtcHostBridge::accept_offer(
            &offer_sdp,
            sig_tx,
            in_tx,
            Arc::clone(&on_idr),
            WebRtcHostBridgeConfig::default(),
        )
        .await
        {
            Ok(res) => res,
            Err(err) => {
                warn!("桌面被控端接受 WebRTC SDP Offer 失败，自动回退 iroh-relay：{err}");
                let _ = deps
                    .peer
                    .send_control(&ControlMessage::WebRtcSignal {
                        kind: WebRtcSignalKind::FallbackRelay,
                        payload: err.to_string(),
                        mid: None,
                        mline_index: None,
                    })
                    .await;
                return;
            }
        };

        *self.bridge.lock().unwrap_or_else(|p| p.into_inner()) = Some(bridge.clone());
        let ctrl_tx = self.ctrl_inject_tx.clone();
        let dgram_tx = self.dgram_inject_tx.clone();
        let substreams: Arc<Mutex<HashMap<u32, mpsc::Sender<BulkFrame>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let cancel_in = deps.cancel;
        let primary_fallback = deps.primary_runner;
        let sub_fallback = deps.subordinate_runners;
        let host_deps = deps.host_deps;
        let drop_resolver = deps.drop_target_resolver;
        let granted_mode = deps.granted_mode;

        tokio::spawn(async move {
            loop {
                let ev = tokio::select! {
                    _ = cancel_in.cancelled() => break,
                    maybe = in_rx.recv() => match maybe {
                        Some(ev) => ev,
                        None => break,
                    }
                };
                match ev {
                    WebRtcInboundEvent::Control(msg) => {
                        let _ = ctrl_tx.send(msg).await;
                    }
                    WebRtcInboundEvent::Datagram(pkt) => {
                        let _ = dgram_tx.try_send(pkt);
                    }
                    WebRtcInboundEvent::Bulk {
                        kind,
                        stream_id,
                        frame,
                    } => {
                        let existing_tx = substreams
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .get(&stream_id)
                            .cloned();
                        if let Some(tx) = existing_tx
                            && tx.send(frame.clone()).await.is_ok()
                        {
                            continue;
                        }
                        let (tx, rx) = mpsc::channel(64);
                        let _ = tx.try_send(frame);
                        substreams
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(stream_id, tx);
                        let adapter = Box::new(WebRtcSubstreamBulkAdapter {
                            bridge: bridge.clone(),
                            kind,
                            stream_id,
                            rx: AsyncMutex::new(rx),
                            substreams: Arc::clone(&substreams),
                        });
                        let bulk_ctx = BulkStreamTaskCtx {
                            file_transfer: Arc::clone(&host_deps.file_transfer),
                            download_dir: (host_deps.download_dir_resolver)(),
                            drop_target_resolver: drop_resolver.clone(),
                            allow_file_transfer: host_deps
                                .allow_file_transfer
                                .load(std::sync::atomic::Ordering::Relaxed),
                            terminal_port: host_deps.terminal_port.clone(),
                            granted_mode,
                            cancel: cancel_in.child_token(),
                        };
                        tokio::spawn(async move {
                            handle_bulk_stream(kind, adapter, bulk_ctx).await;
                        });
                    }
                    WebRtcInboundEvent::FallbackToRelay { reason } => {
                        debug!("WebRTC P2P 热回退至 iroh-relay QUIC 四平面：{reason}");
                        if let Some(runner) = primary_fallback
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_ref()
                        {
                            runner.request_idr();
                        }
                        sub_fallback.request_idr_all();
                    }
                    WebRtcInboundEvent::Video(_) => {}
                }
            }
        });
    }
}

/// 接受浏览器 WebRTC `Offer` 时所需的被控端会话依赖包。
pub(crate) struct WebRtcOfferDeps {
    pub peer: Arc<IrohPeerTransport>,
    pub host_deps: HostRuntimeDeps,
    pub drop_target_resolver: Option<crate::host_bulk::DropTargetDirResolver>,
    pub primary_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub subordinate_runners: SubordinateDisplayMap,
    pub granted_mode: nndesk_domain::AccessMode,
    pub cancel: CancellationToken,
}

/// 异步执行 `ListAppsCatalogV2` 并回发 `ControlMessage::AppsCatalogV2`。
pub(crate) fn spawn_list_apps_catalog_v2_op(
    peer: Arc<IrohPeerTransport>,
    webrtc_slot: WebRtcSessionSlot,
    system_control: Arc<dyn HostPowerControlPort>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let task = tokio::task::spawn_blocking(move || system_control.list_apps_catalog_v2());
        let apps = tokio::select! {
            _ = cancel.cancelled() => return,
            res = tokio::time::timeout(EXT_OS_OP_TIMEOUT, task) => match res {
                Ok(Ok(Ok(list))) => list,
                Ok(Ok(Err(err))) => {
                    warn!("枚举被控端增强应用目录 V2 失败：{err}");
                    Vec::new()
                }
                Ok(Err(err)) => {
                    warn!("增强应用目录 V2 任务异常：{err}");
                    Vec::new()
                }
                Err(_) => {
                    warn!("增强应用目录 V2 枚举超时（6s）");
                    Vec::new()
                }
            }
        };
        let _ = webrtc_slot
            .send_control_prefer_p2p(&peer, &ControlMessage::AppsCatalogV2 { apps })
            .await;
    });
}

/// 异步执行 `MobileViewportFitRequest`（接入 Write-Ahead 窗口账本）并回发 `MobileViewportFitAck`。
pub(crate) fn spawn_mobile_viewport_fit_op(
    peer: Arc<IrohPeerTransport>,
    webrtc_slot: WebRtcSessionSlot,
    system_control: Arc<dyn HostPowerControlPort>,
    power_guard: HostPowerSessionGuard,
    params: MobileViewportFitParams,
    cancel: CancellationToken,
) {
    if params.enabled || params.font_zoom_delta != 0 {
        power_guard.mark_viewport_fit_touched();
    }
    tokio::spawn(async move {
        let task =
            tokio::task::spawn_blocking(move || system_control.apply_mobile_viewport_fit(params));
        let ack = tokio::select! {
            _ = cancel.cancelled() => return,
            res = tokio::time::timeout(EXT_OS_OP_TIMEOUT, task) => match res {
                Ok(Ok(Ok(outcome))) => outcome.into_ack_message(),
                Ok(Ok(Err(err))) => ControlMessage::MobileViewportFitAck {
                    active: false,
                    user_overridden: false,
                    detail: Some(err.to_string()),
                },
                Ok(Err(err)) => ControlMessage::MobileViewportFitAck {
                    active: false,
                    user_overridden: false,
                    detail: Some(format!("窗口视口自适应任务异常：{err}")),
                },
                Err(_) => ControlMessage::MobileViewportFitAck {
                    active: false,
                    user_overridden: false,
                    detail: Some("调整被控端活动窗口视口超时".to_owned()),
                },
            }
        };
        let _ = webrtc_slot.send_control_prefer_p2p(&peer, &ack).await;
    });
}
