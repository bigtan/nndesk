//! 每轮协商独占临时证书、探测端口与信令收件箱。@author kongweiguang

use crate::{
    control_plane::{CONTROL_STREAM_PRIORITY, STREAM_TAG_CONTROL},
    multiplexer_sidecar::SidecarMux,
    oob_punch_engine::{OobPunchConfig, bind_punch_sockets, execute_oob_punch},
    oob_quic_sidecar::{
        DirectQuicSidecar, generate_ephemeral_sidecar_identity, sidecar_transport_config,
    },
    stun::{DEFAULT_DOMESTIC_STUN_SERVERS, StunTopologyProbe, probe_stun_on_socket_with_extra},
};
use nndesk_application::AppError;
use nndesk_protocol::{ControlMessage, P2pUpgradeMessage as Signal, PunchMode};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{net::UdpSocket, sync::mpsc};

pub(crate) struct RoundContext {
    pub local: String,
    pub remote: String,
    pub ips: Vec<IpAddr>,
    pub cached: StunTopologyProbe,
    pub symmetric: std::sync::atomic::AtomicBool,
    pub stun: Vec<SocketAddr>,
    pub loopback: bool,
}

/// 始终通过原会话传递证书指纹与切换标记。
pub(crate) async fn signal(mux: &SidecarMux, msg: Signal) -> Result<(), AppError> {
    mux.writer
        .write(ControlMessage::P2pUpgradeSignal(msg))
        .await
}

/// 所有阶段按随机轮号匹配，过期答复不能推动当前状态机。
pub(crate) fn nonce(msg: &Signal) -> u64 {
    match *msg {
        Signal::Offer { session_nonce, .. }
        | Signal::Answer { session_nonce, .. }
        | Signal::Ready { session_nonce }
        | Signal::DirectSwitchReady { session_nonce, .. }
        | Signal::Abort { session_nonce, .. }
        | Signal::ControlReceipt { session_nonce, .. }
        | Signal::ResumePrimary { session_nonce, .. } => session_nonce,
    }
}

/// 单阶段有界等待，同轮 Abort 立即解除占用。
pub(crate) async fn receive(rx: &mut mpsc::Receiver<Signal>, id: u64) -> Result<Signal, AppError> {
    tokio::time::timeout(Duration::from_secs(6), async {
        while let Some(msg) = rx.recv().await {
            if nonce(&msg) == id {
                return match msg {
                    Signal::Abort { reason, .. } => Err(AppError::Transport(reason)),
                    other => Ok(other),
                };
            }
        }
        Err(AppError::Cancelled("信令泵已关闭".into()))
    })
    .await
    .map_err(|_| AppError::Timeout("等待升级信令".into()))?
}

impl RoundContext {
    /// 候选端口必须来自本轮实际持有的套接字；缓存只提供拓扑信息。
    async fn candidates(
        &self,
        socket: &UdpSocket,
    ) -> Result<(StunTopologyProbe, Vec<String>), AppError> {
        let mut probe = if self.loopback {
            StunTopologyProbe::default()
        } else {
            probe_stun_on_socket_with_extra(socket, &DEFAULT_DOMESTIC_STUN_SERVERS, &self.stun)
                .await
        };
        let port = socket
            .local_addr()
            .map_err(|err| AppError::Transport(err.to_string()))?
            .port();
        let mut addrs = Vec::new();
        for addr in probe
            .external_addr
            .into_iter()
            .chain(probe.predicted_external_addrs())
            .chain(
                self.ips
                    .iter()
                    .filter(|ip| ip.is_ipv4() && (!ip.is_loopback() || self.loopback))
                    .map(|ip| SocketAddr::new(*ip, port)),
            )
        {
            if !addrs.contains(&addr) {
                addrs.push(addr);
            }
        }
        if self.loopback {
            addrs.push(SocketAddr::from(([127, 0, 0, 1], port)));
        }
        if probe.topology == crate::stun::StunNatTopology::Unknown {
            probe.topology = self.cached.topology;
            probe.port_stride = self.cached.port_stride;
        }
        Ok((
            probe,
            addrs
                .into_iter()
                .take(nndesk_protocol::MAX_P2P_UPGRADE_CANDIDATES)
                .map(|addr| addr.to_string())
                .collect(),
        ))
    }

    /// 指纹仅来自已认证主流，QUIC 接管同一个胜出的 UDP 端口。
    pub(crate) async fn establish(
        &self,
        mux: &SidecarMux,
        rx: &mut mpsc::Receiver<Signal>,
        id: u64,
        mode: PunchMode,
        offer: Option<Signal>,
        handshaking: impl FnOnce(),
    ) -> Result<(Arc<DirectQuicSidecar>, noq::SendStream, noq::RecvStream), AppError> {
        let initiator = offer.is_none();
        let has_ipv6 = !self.loopback && self.ips.iter().any(IpAddr::is_ipv6);
        let mut sockets = bind_punch_sockets(mode, if has_ipv6 { 127 } else { 128 }, false).await?;
        let (probe, mut candidates) = self.candidates(&sockets[0]).await?;
        if has_ipv6 {
            match bind_punch_sockets(mode, 1, true).await {
                Ok(ipv6) => {
                    let port = ipv6[0]
                        .local_addr()
                        .map_err(|err| AppError::Transport(err.to_string()))?
                        .port();
                    candidates.extend(
                        self.ips
                            .iter()
                            .filter(|ip| ip.is_ipv6())
                            .map(|ip| SocketAddr::new(*ip, port).to_string()),
                    );
                    candidates.truncate(nndesk_protocol::MAX_P2P_UPGRADE_CANDIDATES);
                    sockets.extend(ipv6);
                }
                Err(err) => tracing::debug!(%err,"IPv6 候选不可用，沿用本轮 IPv4 映射"),
            }
        }
        let identity = generate_ephemeral_sidecar_identity()?;
        let msg = if initiator {
            Signal::Offer {
                session_nonce: id,
                nat_kind: probe.topology.into(),
                port_stride: probe.port_stride,
                cert_sha256: identity.cert_sha256,
                direct_candidates: candidates,
                punch_mode: mode,
            }
        } else {
            Signal::Answer {
                session_nonce: id,
                nat_kind: probe.topology.into(),
                port_stride: probe.port_stride,
                cert_sha256: identity.cert_sha256,
                direct_candidates: candidates,
                punch_mode: mode,
            }
        };
        signal(mux, msg).await?;
        let response = match offer {
            Some(msg) => msg,
            None => receive(rx, id).await?,
        };
        let (pin, remote, stride, remote_nat) = match response {
            Signal::Answer {
                cert_sha256,
                direct_candidates,
                port_stride,
                punch_mode,
                nat_kind,
                ..
            } if initiator && punch_mode == mode => {
                (cert_sha256, direct_candidates, port_stride, nat_kind)
            }
            Signal::Offer {
                cert_sha256,
                direct_candidates,
                port_stride,
                nat_kind,
                ..
            } if !initiator => (cert_sha256, direct_candidates, port_stride, nat_kind),
            _ => return Err(AppError::InvalidState("升级应答阶段不匹配".into())),
        };
        self.symmetric.store(
            probe.topology == crate::stun::StunNatTopology::Symmetric
                || remote_nat == nndesk_domain::NatTopologyKind::Symmetric,
            std::sync::atomic::Ordering::Release,
        );
        if initiator {
            signal(mux, Signal::Ready { session_nonce: id }).await?;
        } else if !matches!(receive(rx, id).await?, Signal::Ready { .. }) {
            return Err(AppError::InvalidState("缺少探测同步标记".into()));
        }
        let config = OobPunchConfig {
            session_nonce: id,
            local_id: self.local.clone(),
            remote_id: self.remote.clone(),
            local_cert_sha256: identity.cert_sha256,
            remote_cert_sha256: pin,
            mode,
            remote_candidates: remote
                .iter()
                .filter_map(|addr| addr.parse::<SocketAddr>().ok())
                .filter(|addr| !addr.ip().is_loopback() || self.loopback)
                .collect(),
            remote_port_stride: stride,
            ..Default::default()
        };
        let punched = execute_oob_punch(sockets, config, mux.cancel.child_token()).await?;
        handshaking();
        let budget = Duration::from_secs(3);
        let direct = if initiator {
            DirectQuicSidecar::establish_client(
                punched,
                &identity,
                pin,
                sidecar_transport_config(),
                budget,
            )
            .await?
        } else {
            DirectQuicSidecar::establish_server(
                punched,
                &identity,
                pin,
                sidecar_transport_config(),
                budget,
            )
            .await?
        };
        let (send, recv) =
            tokio::time::timeout(budget, control_stream(direct.connection(), initiator))
                .await
                .map_err(|_| AppError::Timeout("直连控制流健康检查".into()))??;
        Ok((Arc::new(direct), send, recv))
    }
}

/// 在已认证直连流上交换路由标签与回声，以实际应用往返作为切换前置条件。
async fn control_stream(
    conn: &noq::Connection,
    initiator: bool,
) -> Result<(noq::SendStream, noq::RecvStream), AppError> {
    let (mut send, mut recv) = if initiator {
        conn.open_bi().await
    } else {
        conn.accept_bi().await
    }
    .map_err(|err| AppError::Transport(err.to_string()))?;
    send.set_priority(CONTROL_STREAM_PRIORITY)
        .map_err(|err| AppError::Transport(err.to_string()))?;
    if initiator {
        send.write_all(&[STREAM_TAG_CONTROL])
            .await
            .map_err(|err| AppError::Transport(err.to_string()))?;
    }
    let mut tag = [255];
    recv.read_exact(&mut tag)
        .await
        .map_err(|err| AppError::Transport(err.to_string()))?;
    if tag != [STREAM_TAG_CONTROL] {
        return Err(AppError::Transport("直连控制标签错误".into()));
    }
    if !initiator {
        send.write_all(&tag)
            .await
            .map_err(|err| AppError::Transport(err.to_string()))?;
    }
    Ok((send, recv))
}
