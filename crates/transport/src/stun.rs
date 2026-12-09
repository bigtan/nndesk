//! RFC 5389 四服异源并发 STUN 公网映射与 NAT 拓扑（`Cone` / `Symmetric` / `UdpBlocked` / `Unknown`）异步探测引擎。
//!
//! 设计原因与关键约束：
//! - **四服异源交叉对比**：并发探测小米、腾讯、B 站与 Cloudflare 四组独立基础设施 STUN 节点，
//!   严格按 `server_ip` 去重并过滤 `198.18.0.0/15` Fake-IP，防止 DNS 污染或代理同源 VIP 将对称型 NAT 误判为锥形 NAT；
//! - **严防离线/沙箱/Fake-IP 误报 `UdpBlocked`**：DNS 超时、解析结果全为 Fake-IP、`send_to` 无路由失败或回包全为非公网地址时
//!   一律返回 `StunNatTopology::Unknown`；仅当确已向真实公网 IP 发出 STUN 包全超时、且并发 TCP 公网连通性探针证实外网可达时，
//!   才判定为防火墙封禁 UDP 出站（`StunNatTopology::UdpBlocked`）；
//! - **消除 `drop` 再 `bind` 端口抢占竞态**：核心引擎 `probe_stun_on_socket` 直接在调用方持有的存活 `UdpSocket`
//!   上原位完成探测；端点启动路径通过 `probe_stun_holding_socket` 持续持有端口所有权至 `iroh::Endpoint::bind` 前一刻。
//!
//! @author kongweiguang

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};

use tokio::net::{TcpStream, UdpSocket, lookup_host};
use tracing::{debug, info};
use uuid::Uuid;

use crate::{net_env::is_unusable_direct_ip, stun_wire::is_valid_public_ipv4_mapping};

pub use crate::stun_wire::{
    StunNatProbeResult, StunNatTopology, StunServerObservation, StunTopologyProbe,
    build_stun_binding_request, classify_stun_topology, classify_stun_topology_with_reachability,
    parse_stun_binding_response, select_cone_external_addr,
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
const DEFAULT_WAN_TCP_CHECK_BUDGET: Duration = Duration::from_millis(350);

/// 直接在调用方已绑定且持续持有的 `UdpSocket` 上向异源 STUN 节点并发发起探测：
/// 全程**零 `drop`、零重绑**，且自动结合公网 TCP 连通性区分离线 `Unknown` 与真实 `UdpBlocked`。
pub async fn probe_stun_on_socket(socket: &UdpSocket, servers: &[&str]) -> StunTopologyProbe {
    probe_stun_on_socket_with_tcp_targets(socket, servers, None).await
}

/// 在存活 `UdpSocket` 上执行异源 STUN 探测，并允许调用方/测试显式注入用于二次确认外网可达性的 TCP 探测端点。
pub async fn probe_stun_on_socket_with_tcp_targets(
    socket: &UdpSocket,
    servers: &[&str],
    custom_tcp_targets: Option<&[SocketAddr]>,
) -> StunTopologyProbe {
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
        return unknown_probe(local_port);
    }

    let real_public_ips: Vec<IpAddr> = sent_targets
        .iter()
        .map(|(sa, _)| sa.ip())
        .filter(|ip| is_valid_public_ipv4_mapping(SocketAddr::new(*ip, 3478)))
        .collect();

    let mut observations: Vec<StunServerObservation> = Vec::with_capacity(sent_targets.len());
    let mut seen_tx_ids: Vec<[u8; 12]> = Vec::with_capacity(sent_targets.len());
    let mut had_non_public_response = false;
    let overall_deadline = tokio::time::Instant::now() + DEFAULT_STUN_PROBE_BUDGET;
    let mut settle_deadline: Option<tokio::time::Instant> = None;
    let mut buf = [0u8; 256];

    while seen_tx_ids.len() < sent_targets.len() {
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
                if is_valid_public_ipv4_mapping(mapped) {
                    if !observations
                        .iter()
                        .any(|item| item.server_ip == server_addr.ip())
                    {
                        observations.push(StunServerObservation {
                            server_ip: server_addr.ip(),
                            mapped_addr: mapped,
                        });
                        if observations.len() >= 2 && settle_deadline.is_none() {
                            settle_deadline = Some(
                                tokio::time::Instant::now() + SECOND_OBSERVATION_SETTLE_BUDGET,
                            );
                        }
                    }
                } else {
                    had_non_public_response = true;
                }
                break;
            }
        }
        if observations.len() >= 3 {
            break;
        }
    }

    let report = if !observations.is_empty() {
        classify_stun_topology(local_port, &observations)
    } else if had_non_public_response || real_public_ips.is_empty() {
        unknown_probe(local_port)
    } else {
        let wan_tcp_ok = match custom_tcp_targets {
            Some(targets) => confirm_wan_tcp_reachable(targets, DEFAULT_WAN_TCP_CHECK_BUDGET).await,
            None => {
                let default_targets = build_default_wan_tcp_targets(&real_public_ips);
                confirm_wan_tcp_reachable(&default_targets, DEFAULT_WAN_TCP_CHECK_BUDGET).await
            }
        };
        classify_stun_topology_with_reachability(
            local_port,
            &observations,
            real_public_ips.len(),
            wan_tcp_ok,
        )
    };

    debug!(
        local_port,
        topology = report.topology.as_code(),
        external_addr = ?report.external_addr,
        observation_count = report.observations.len(),
        "四服异源 STUN 拓扑探测完成"
    );
    report
}

/// 构造 `Unknown` 拓扑报告辅助函数。
fn unknown_probe(local_port: u16) -> StunTopologyProbe {
    StunTopologyProbe {
        local_port,
        topology: StunNatTopology::Unknown,
        external_addr: None,
        confirmed_cone: false,
        port_preserved: false,
        observations: Vec::new(),
    }
}

/// 组装公网 TCP 二次确认目标：结合本次实际发包的公网 STUN 节点 443 端口与国内外双高可用公共任播 HTTPS 端口。
fn build_default_wan_tcp_targets(public_stun_ips: &[IpAddr]) -> Vec<SocketAddr> {
    let mut targets = Vec::with_capacity(public_stun_ips.len() + 2);
    for &ip in public_stun_ips.iter().take(2) {
        targets.push(SocketAddr::new(ip, 443));
    }
    targets.push(SocketAddr::from((Ipv4Addr::new(223, 5, 5, 5), 443)));
    targets.push(SocketAddr::from((Ipv4Addr::new(1, 1, 1, 1), 443)));
    targets
}

/// 并发发起轻量 TCP 三次握手探测，任一目标在预算内连通即证实本机具备基础外网出站路由（立即中止其余探测）。
async fn confirm_wan_tcp_reachable(targets: &[SocketAddr], budget: Duration) -> bool {
    if targets.is_empty() || budget.is_zero() {
        return false;
    }
    let mut set = tokio::task::JoinSet::new();
    for &addr in targets {
        set.spawn(async move { TcpStream::connect(addr).await.is_ok() });
    }
    let deadline = tokio::time::Instant::now() + budget;
    let mut reachable = false;
    while !set.is_empty() {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            break;
        }
        match tokio::time::timeout(rem, set.join_next()).await {
            Ok(Some(Ok(true))) => {
                reachable = true;
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    set.abort_all();
    reachable
}

/// 使用独立临时 UDP 套接字向给定异源 STUN 列表探测本机 NAT 拓扑（不涉任何端口重绑）。
pub async fn probe_stun_topology_with_servers(servers: &[&str]) -> StunTopologyProbe {
    let Ok(socket) = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).await else {
        return StunTopologyProbe::default();
    };
    probe_stun_on_socket(&socket, servers).await
}

/// 使用默认 4 台异源 STUN 服务器探测本机当前 UDP NAT 拓扑（`Cone` / `Symmetric` / `UdpBlocked` / `Unknown`）。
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
