//! RFC 5389 四服异源并发 STUN 公网映射与 NAT 拓扑（`Cone` / `Symmetric` / `UdpBlocked`）异步探测引擎。
//!
//! 设计原因与关键约束：
//! - **四服异源交叉对比**：并发探测小米、腾讯、B 站与 Cloudflare 四组独立基础设施 STUN 节点，
//!   严格按 `server_ip` 去重并过滤 `198.18.0.0/15` Fake-IP，防止 DNS 污染或代理同源 VIP 将对称型 NAT 误判为锥形 NAT；
//! - **分流代理抗干扰**：大陆分流代理下海外 `stun.cloudflare.com` 可能走代理出口返回另一公网 IP，
//!   只要 `>= 2` 台异源直连 STUN 返回完全一致的 `IP:Port` 且该公网 IP 无端口分裂，仍精准判定为 `Cone`；
//! - **消除 `drop` 再 `bind` 端口抢占竞态**：核心引擎 `probe_stun_on_socket` 直接在调用方持有的存活 `UdpSocket`
//!   上原位完成探测（供 `webrtc-host` ICE 套接字零重绑直接复用热 NAT 映射）；端点启动路径通过 `probe_stun_holding_socket`
//!   持续持有端口所有权至 `iroh::Endpoint::bind` 前一刻。
//!
//! @author kongweiguang

use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};

use tokio::net::{UdpSocket, lookup_host};
use tracing::{debug, info};
use uuid::Uuid;

use crate::{net_env::is_unusable_direct_ip, stun_wire::is_valid_public_ipv4_mapping};

pub use crate::stun_wire::{
    StunNatProbeResult, StunNatTopology, StunServerObservation, StunTopologyProbe,
    build_stun_binding_request, classify_stun_topology, parse_stun_binding_response,
    select_cone_external_addr,
};

/// 默认四服异源 STUN 探测列表：覆盖国内三大独立大厂节点与全球 Anycast 节点，兼顾连通率与异源对比精度。
pub const DEFAULT_DOMESTIC_STUN_SERVERS: [&str; 4] = [
    "stun.miwifi.com:3478",
    "stun.qq.com:3478",
    "stun.chat.bilibili.com:3478",
    "stun.cloudflare.com:3478",
];

const DEFAULT_STUN_DNS_BUDGET: Duration = Duration::from_millis(320);
const DEFAULT_STUN_PROBE_BUDGET: Duration = Duration::from_millis(620);
const SECOND_OBSERVATION_SETTLE_BUDGET: Duration = Duration::from_millis(110);

/// 直接在调用方已绑定且持续持有的 `UdpSocket` 上向异源 STUN 节点并发发起探测：
/// 全程**零 `drop`、零重绑**，彻底杜绝探测后释放端口被其它进程抢占的竞态。
pub async fn probe_stun_on_socket(socket: &UdpSocket, servers: &[&str]) -> StunTopologyProbe {
    let local_port = socket.local_addr().map(|a| a.port()).unwrap_or(0);
    if local_port == 0 || servers.is_empty() {
        return StunTopologyProbe::default();
    }

    let mut dns_tasks = tokio::task::JoinSet::new();
    for &host in servers {
        let owned = host.to_owned();
        dns_tasks.spawn(async move {
            lookup_host(owned).await.ok().and_then(|addrs| {
                addrs
                    .into_iter()
                    .find(|sa| sa.is_ipv4() && !is_unusable_direct_ip(sa.ip()))
            })
        });
    }

    let dns_deadline = tokio::time::Instant::now() + DEFAULT_STUN_DNS_BUDGET;
    let mut sent_targets: Vec<(SocketAddr, [u8; 12])> = Vec::with_capacity(servers.len());
    while !dns_tasks.is_empty() {
        let remaining = dns_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, dns_tasks.join_next()).await {
            Ok(Some(Ok(Some(target)))) => {
                if sent_targets
                    .iter()
                    .any(|(existing, _)| existing.ip() == target.ip())
                {
                    continue;
                }
                let mut tx_id = [0u8; 12];
                tx_id.copy_from_slice(&Uuid::new_v4().as_bytes()[..12]);
                let req = build_stun_binding_request(tx_id);
                if socket.send_to(&req, target).await.is_ok() {
                    sent_targets.push((target, tx_id));
                }
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    dns_tasks.abort_all();

    if sent_targets.is_empty() {
        return StunTopologyProbe {
            local_port,
            topology: StunNatTopology::UdpBlocked,
            external_addr: None,
            confirmed_cone: false,
            port_preserved: false,
            observations: Vec::new(),
        };
    }

    let mut observations: Vec<StunServerObservation> = Vec::with_capacity(sent_targets.len());
    let mut seen_tx_ids: Vec<[u8; 12]> = Vec::with_capacity(sent_targets.len());
    let overall_deadline = tokio::time::Instant::now() + DEFAULT_STUN_PROBE_BUDGET;
    let mut settle_deadline: Option<tokio::time::Instant> = None;
    let mut buf = [0u8; 256];

    while observations.len() < sent_targets.len() {
        let active_deadline = match settle_deadline {
            Some(d) if d < overall_deadline => d,
            _ => overall_deadline,
        };
        let now = tokio::time::Instant::now();
        if now >= active_deadline {
            break;
        }
        let Ok(Ok((len, _from))) =
            tokio::time::timeout(active_deadline - now, socket.recv_from(&mut buf)).await
        else {
            break;
        };
        let packet = &buf[..len];
        for &(server_addr, ref tx_id) in &sent_targets {
            if seen_tx_ids.contains(tx_id) {
                continue;
            }
            if let Some(mapped) = parse_stun_binding_response(packet, tx_id) {
                seen_tx_ids.push(*tx_id);
                if is_valid_public_ipv4_mapping(mapped)
                    && !observations
                        .iter()
                        .any(|item| item.server_ip == server_addr.ip())
                {
                    observations.push(StunServerObservation {
                        server_ip: server_addr.ip(),
                        mapped_addr: mapped,
                    });
                    if observations.len() >= 2 && settle_deadline.is_none() {
                        settle_deadline =
                            Some(tokio::time::Instant::now() + SECOND_OBSERVATION_SETTLE_BUDGET);
                    }
                }
                break;
            }
        }
        if observations.len() >= 3 {
            break;
        }
    }

    let report = classify_stun_topology(local_port, &observations);
    debug!(
        local_port,
        topology = report.topology.as_code(),
        external_addr = ?report.external_addr,
        observation_count = report.observations.len(),
        "四服异源 STUN 拓扑探测完成"
    );
    report
}

/// 使用独立临时 UDP 套接字向给定异源 STUN 列表探测本机 NAT 拓扑（供诊断器与本地模拟 STUN 测试调用，不涉任何端口重绑）。
pub async fn probe_stun_topology_with_servers(servers: &[&str]) -> StunTopologyProbe {
    let Ok(socket) = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).await else {
        return StunTopologyProbe::default();
    };
    probe_stun_on_socket(&socket, servers).await
}

/// 使用默认 4 台异源 STUN 服务器探测本机当前 UDP NAT 拓扑（`Cone` / `Symmetric` / `UdpBlocked`）。
pub async fn probe_stun_topology() -> StunTopologyProbe {
    probe_stun_topology_with_servers(&DEFAULT_DOMESTIC_STUN_SERVERS).await
}

/// 绑定 IPv4 UDP 套接字执行四服 STUN 探测并**连同存活套接字一并返回**，
/// 使调用方在完成全部端点配置前持续持有端口所有权，消除构造窗口内的端口抢占。
pub(crate) async fn probe_stun_holding_socket() -> Option<(UdpSocket, StunTopologyProbe)> {
    let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
        .await
        .ok()?;
    let probe = probe_stun_on_socket(&socket, &DEFAULT_DOMESTIC_STUN_SERVERS).await;
    if probe.local_port == 0 {
        return None;
    }
    Some((socket, probe))
}

/// 并发探测四服 STUN 节点并返回可安全注入 Iroh QNT 打洞列表的锥形 NAT 映射结果（兼容入口）。
pub async fn probe_domestic_stun_mapping() -> Option<StunNatProbeResult> {
    let report = probe_stun_topology().await;
    let result = report.to_cone_probe_result();
    if let Some(ref res) = result {
        info!(
            local_port = res.local_port,
            external_addr = %res.external_addr,
            confirmed_cone = res.confirmed_cone,
            "四服异源 STUN 确认锥形 NAT 公网直连地址"
        );
    }
    result
}
