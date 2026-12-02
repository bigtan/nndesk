//! QUIC 连接路径观测与滑动窗口链路统计采样（DirectLan / DirectWan / Relay / RTT / 丢包 / 码率）。
//!
//! @author kongweiguang

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    time::Instant,
};

use iroh::{
    TransportAddr,
    endpoint::{Connection, PathStats},
};
use nndesk_application::ports::transport::PeerConnectionStats;
use nndesk_domain::TransportPathKind;

/// 活跃连接路径实时快照。
#[derive(Clone, Debug)]
pub struct ConnectionPathSnapshot {
    pub path_kind: TransportPathKind,
    pub rtt_ms: u32,
    pub path_stats: Option<PathStats>,
}

/// 判断给定 IP 地址是否属于局域网/本机直连地址段（环回、RFC1918、链路本地、CGNAT、ULA）。
pub fn classify_ip_path_kind(ip: IpAddr) -> TransportPathKind {
    match ip {
        IpAddr::V4(v4) => {
            if is_lan_ipv4(v4) {
                TransportPathKind::DirectLan
            } else {
                TransportPathKind::DirectWan
            }
        }
        IpAddr::V6(v6) => {
            if is_lan_ipv6(v6) {
                TransportPathKind::DirectLan
            } else {
                TransportPathKind::DirectWan
            }
        }
    }
}

/// 判定 IPv4 是否位于环回、私有内网、链路本地或运营商级内网段。
fn is_lan_ipv4(addr: Ipv4Addr) -> bool {
    let octets = addr.octets();
    addr.is_loopback()
        || addr.is_private()
        || addr.is_link_local()
        || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 0b0100_0000)
}

/// 判定 IPv6 是否位于环回、唯一本地地址（ULA `fc00::/7`）、链路本地或映射的局域网 IPv4。
fn is_lan_ipv6(addr: Ipv6Addr) -> bool {
    if let Some(mapped) = addr.to_ipv4_mapped() {
        return is_lan_ipv4(mapped);
    }
    let segments = addr.segments();
    addr.is_loopback() || (segments[0] & 0xfe00) == 0xfc00 || (segments[0] & 0xffc0) == 0xfe80
}

/// 从 Iroh `Connection` 采样当前选中的活跃网络路径类型与 RTT。
pub fn inspect_connection_path(conn: &Connection) -> ConnectionPathSnapshot {
    let paths = conn.paths();
    let selected = paths
        .iter()
        .find(|path| path.is_selected())
        .or_else(|| paths.iter().next());

    let Some(path) = selected else {
        return ConnectionPathSnapshot {
            path_kind: TransportPathKind::Connecting,
            rtt_ms: 0,
            path_stats: None,
        };
    };

    let path_kind = match path.remote_addr() {
        TransportAddr::Ip(socket_addr) => classify_ip_path_kind(socket_addr.ip()),
        TransportAddr::Relay(_) => TransportPathKind::Relay,
        _ => TransportPathKind::Connecting,
    };
    let stats = path.stats();
    let rtt_ms = u32::try_from(stats.rtt.as_millis()).unwrap_or(u32::MAX);

    ConnectionPathSnapshot {
        path_kind,
        rtt_ms,
        path_stats: Some(stats),
    }
}

/// 基于连接累计计数器计算实时窗口丢包率与上下行码率的滑动采样器。
#[derive(Debug)]
pub struct ConnectionStatsTracker {
    last_sample_at: Instant,
    last_tx_bytes: u64,
    last_rx_bytes: u64,
    last_sent_packets: u64,
    last_lost_packets: u64,
    last_tx_kbps: u32,
    last_rx_kbps: u32,
    last_loss_pct: f32,
}

impl ConnectionStatsTracker {
    /// 以连接建立时刻的初始计数器构造统计采样器。
    pub fn new(conn: &Connection) -> Self {
        let stats = conn.stats();
        Self {
            last_sample_at: Instant::now(),
            last_tx_bytes: stats.udp_tx.bytes,
            last_rx_bytes: stats.udp_rx.bytes,
            last_sent_packets: stats.sent_packets,
            last_lost_packets: stats.lost_packets,
            last_tx_kbps: 0,
            last_rx_kbps: 0,
            last_loss_pct: 0.0,
        }
    }

    /// 采样当前连接最新路径、RTT、窗口丢包率与实时上下行码率。
    pub fn sample(&mut self, conn: &Connection) -> PeerConnectionStats {
        let path = inspect_connection_path(conn);
        let raw = conn.stats();
        let now = Instant::now();
        let elapsed_secs = now
            .saturating_duration_since(self.last_sample_at)
            .as_secs_f64();

        // 采样间隔至少 50ms 再刷新速率与丢包窗口，避免高频轮询产生除零尖刺。
        if elapsed_secs >= 0.05 {
            let delta_tx = raw.udp_tx.bytes.saturating_sub(self.last_tx_bytes);
            let delta_rx = raw.udp_rx.bytes.saturating_sub(self.last_rx_bytes);
            let delta_sent = raw.sent_packets.saturating_sub(self.last_sent_packets);
            let delta_lost = raw.lost_packets.saturating_sub(self.last_lost_packets);

            self.last_tx_kbps = bytes_to_kbps(delta_tx, elapsed_secs);
            self.last_rx_kbps = bytes_to_kbps(delta_rx, elapsed_secs);
            if delta_sent > 0 {
                let pct = ((delta_lost as f64) / (delta_sent as f64) * 100.0).clamp(0.0, 100.0);
                self.last_loss_pct = pct as f32;
            } else {
                // 无新发包时缓慢衰减历史丢包，避免静态画面锁死高丢包状态。
                self.last_loss_pct *= 0.8;
            }

            self.last_sample_at = now;
            self.last_tx_bytes = raw.udp_tx.bytes;
            self.last_rx_bytes = raw.udp_rx.bytes;
            self.last_sent_packets = raw.sent_packets;
            self.last_lost_packets = raw.lost_packets;
        }

        PeerConnectionStats {
            path_kind: path.path_kind,
            rtt_ms: path.rtt_ms,
            packet_loss_pct: self.last_loss_pct,
            tx_bitrate_kbps: self.last_tx_kbps,
            rx_bitrate_kbps: self.last_rx_kbps,
        }
    }
}

/// 将统计窗口内传输字节数换算为 kbps，并安全饱和到 `u32::MAX`。
fn bytes_to_kbps(bytes: u64, elapsed_secs: f64) -> u32 {
    if elapsed_secs <= 0.0 || bytes == 0 {
        return 0;
    }
    let kbps = ((bytes as f64) * 8.0 / 1000.0) / elapsed_secs;
    if kbps >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        kbps.round() as u32
    }
}
