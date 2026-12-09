//! 轻量级 RFC 5389 国内 STUN 公网地址探测模块：
//!
//! 用于解决中国大陆存在透明代理/分流路由时的 `DefaultN0` 打洞失真问题——
//! 当本机访问海外 N0 中继被分流至海外代理出口时，Iroh QAD 仅能观测到海外代理 IP，
//! 导致两台国内家庭宽带无法互相获取真实国内公网 `IP:Port` 完成 UDP 直连打洞。
//!
//! 通过在绑定本地 Iroh IPv4 套接字前先向国内 STUN 并发探测并复用同一本地 UDP 端口，
//! 若确认处于端点无关型锥形 NAT（两台 STUN 返回完全一致公网 `IP:Port` 或 1:1 端口保持），
//! 即把真实国内公网候选通过 `Endpoint::builder(...).external_addr(...)` 注入 Iroh QNT 打洞列表。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};

use nndesk_domain::TransportPathKind;
use tokio::net::{UdpSocket, lookup_host};
use tracing::{debug, info};
use uuid::Uuid;

use crate::stats::classify_ip_path_kind;

const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_SUCCESS: u16 = 0x0101;
const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_HEADER_LEN: usize = 20;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// 默认国内 STUN 探测列表：覆盖不同运营商/云厂商节点，用于交叉确认端点无关型锥形 NAT。
pub const DEFAULT_DOMESTIC_STUN_SERVERS: [&str; 3] = [
    "stun.chat.bilibili.com:3478",
    "stun.hitv.com:3478",
    "stun.miwifi.com:3478",
];

const DEFAULT_STUN_DNS_BUDGET: Duration = Duration::from_millis(350);
const DEFAULT_STUN_PROBE_BUDGET: Duration = Duration::from_millis(700);

/// 国内 STUN 并发探测确认的真实公网映射结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StunNatProbeResult {
    /// 探测所绑定的本机 IPv4 UDP 端口（供 Iroh 紧随其后绑定同一端口以复用热 NAT 映射表项）。
    pub local_port: u16,
    /// 国内直连出口侧真实公网 IPv4 `IP:Port`。
    pub external_addr: SocketAddr,
    /// 是否由至少两个独立 STUN 节点交叉确认端点无关型锥形 NAT（`false` 表示单节点 1:1 端口保持）。
    pub confirmed_cone: bool,
}

/// 构造标准 20 字节 RFC 5389 STUN Binding Request 报文。
pub fn build_stun_binding_request(transaction_id: [u8; 12]) -> [u8; STUN_HEADER_LEN] {
    let mut packet = [0u8; STUN_HEADER_LEN];
    packet[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    packet[2..4].copy_from_slice(&0u16.to_be_bytes());
    packet[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    packet[8..20].copy_from_slice(&transaction_id);
    packet
}

/// 解析 RFC 5389 STUN Binding Response，严格校验事务 ID 与 Magic Cookie，优先提取 `XOR-MAPPED-ADDRESS`。
pub fn parse_stun_binding_response(packet: &[u8], expected_tx_id: &[u8; 12]) -> Option<SocketAddr> {
    if packet.len() < STUN_HEADER_LEN {
        return None;
    }
    let msg_type = u16::from_be_bytes([packet[0], packet[1]]);
    if msg_type != STUN_BINDING_SUCCESS {
        return None;
    }
    let msg_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    let cookie = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    if cookie != STUN_MAGIC_COOKIE || &packet[8..20] != expected_tx_id {
        return None;
    }
    let body_end = STUN_HEADER_LEN.saturating_add(msg_len).min(packet.len());
    let mut offset = STUN_HEADER_LEN;
    let mut fallback_mapped: Option<SocketAddr> = None;

    while offset + 4 <= body_end {
        let attr_type = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let attr_len = usize::from(u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]));
        let value_start = offset + 4;
        let value_end = value_start.saturating_add(attr_len);
        if value_end > body_end {
            break;
        }
        let value = &packet[value_start..value_end];
        if attr_type == ATTR_XOR_MAPPED_ADDRESS
            && let Some(addr) = decode_ipv4_mapped_attr(value, true)
        {
            return Some(addr);
        }
        if attr_type == ATTR_MAPPED_ADDRESS && fallback_mapped.is_none() {
            fallback_mapped = decode_ipv4_mapped_attr(value, false);
        }
        // RFC 5389 规定所有属性值按 4 字节边界对齐填充。
        let padded_len = (attr_len + 3) & !3;
        offset = value_start.saturating_add(padded_len);
    }

    fallback_mapped
}

/// 根据多台 STUN 观测结果判断是否具备可用于 UDP 打洞的公网地址，严防将对称型 NAT 的失效端口注入候选集。
///
/// 判定规则：
/// - 仅保留公网直连 IPv4（自动过滤私有网段与 CGNAT）；
/// - 若至少两台独立 STUN 返回完全相同的 `IP:Port`，确认为端点无关型锥形 NAT（`confirmed_cone = true`）；
/// - 否则若返回端口与本地绑定端口严格一致（1:1 端口保持），且无冲突的不同端口观测，也允许使用。
pub fn select_cone_external_addr(
    local_port: u16,
    observations: &[SocketAddr],
) -> Option<(SocketAddr, bool)> {
    let public_v4: Vec<SocketAddr> = observations
        .iter()
        .copied()
        .filter(|addr| {
            addr.is_ipv4()
                && addr.port() > 0
                && classify_ip_path_kind(addr.ip()) == TransportPathKind::DirectWan
        })
        .collect();
    if public_v4.is_empty() {
        return None;
    }

    let mut counts: HashMap<SocketAddr, usize> = HashMap::new();
    for addr in &public_v4 {
        *counts.entry(*addr).or_insert(0) += 1;
    }
    if let Some((&addr, _)) = counts.iter().find(|(_, count)| **count >= 2) {
        return Some((addr, true));
    }

    if public_v4.len() == 1 && public_v4[0].port() == local_port {
        return Some((public_v4[0], false));
    }
    None
}

/// 绑定临时本机 IPv4 UDP 端口并并发探测国内 STUN 节点（上限 700ms），两节点一致即刻返回。
///
/// 调用方在收到 `Some(result)` 后应立即让 `iroh::Endpoint` 绑定 `0.0.0.0:result.local_port`
/// 并注入 `.external_addr(result.external_addr)`，从而无缝复用刚刚在路由器中激活的 NAT 映射表项。
pub async fn probe_domestic_stun_mapping() -> Option<StunNatProbeResult> {
    let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
        .await
        .ok()?;
    let local_port = socket.local_addr().ok()?.port();
    if local_port == 0 {
        return None;
    }

    // 并发解析国内 STUN 域名，总解析预算严格控制在单次 350ms 窗口内，
    // 任一节点解析成功即立刻发出探测包，离线/私有内网环境下绝不串行阻塞 3×250ms。
    let mut dns_tasks = tokio::task::JoinSet::new();
    for host in DEFAULT_DOMESTIC_STUN_SERVERS {
        dns_tasks.spawn(async move {
            lookup_host(host)
                .await
                .ok()
                .and_then(|addrs| addrs.into_iter().find(SocketAddr::is_ipv4))
        });
    }
    let dns_deadline = tokio::time::Instant::now() + DEFAULT_STUN_DNS_BUDGET;
    let mut resolved_targets: Vec<(SocketAddr, [u8; 12])> =
        Vec::with_capacity(DEFAULT_DOMESTIC_STUN_SERVERS.len());
    while !dns_tasks.is_empty() {
        let remaining = dns_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, dns_tasks.join_next()).await {
            Ok(Some(Ok(Some(v4)))) => {
                let mut tx_id = [0u8; 12];
                tx_id.copy_from_slice(&Uuid::new_v4().as_bytes()[..12]);
                let req = build_stun_binding_request(tx_id);
                if socket.send_to(&req, v4).await.is_ok() {
                    resolved_targets.push((v4, tx_id));
                }
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    dns_tasks.abort_all();
    if resolved_targets.is_empty() {
        return None;
    }

    let mut observations: Vec<SocketAddr> = Vec::with_capacity(resolved_targets.len());
    let mut seen_tx_ids: Vec<[u8; 12]> = Vec::new();
    let deadline = tokio::time::Instant::now() + DEFAULT_STUN_PROBE_BUDGET;
    let mut buf = [0u8; 256];

    while observations.len() < resolved_targets.len() {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        let Ok(Ok((len, _from))) =
            tokio::time::timeout(remaining, socket.recv_from(&mut buf)).await
        else {
            break;
        };
        let packet = &buf[..len];
        for (_, tx_id) in &resolved_targets {
            if seen_tx_ids.contains(tx_id) {
                continue;
            }
            if let Some(mapped) = parse_stun_binding_response(packet, tx_id) {
                seen_tx_ids.push(*tx_id);
                observations.push(mapped);
                if let Some((addr, true)) = select_cone_external_addr(local_port, &observations) {
                    info!(
                        local_port,
                        external_addr = %addr,
                        "国内 STUN 交叉确认锥形 NAT 公网直连地址，将注入 Iroh QNT 打洞候选"
                    );
                    return Some(StunNatProbeResult {
                        local_port,
                        external_addr: addr,
                        confirmed_cone: true,
                    });
                }
                break;
            }
        }
    }

    if let Some((addr, confirmed_cone)) = select_cone_external_addr(local_port, &observations) {
        info!(
            local_port,
            external_addr = %addr,
            confirmed_cone,
            "国内 STUN 探测到端口保持公网直连地址，将注入 Iroh QNT 打洞候选"
        );
        Some(StunNatProbeResult {
            local_port,
            external_addr: addr,
            confirmed_cone,
        })
    } else {
        debug!(
            local_port,
            observations = ?observations,
            "国内 STUN 未确认一致性锥形 NAT（可能为对称型 NAT 或 UDP 受限），跳过静态外部候选注入"
        );
        None
    }
}

/// 解码 RFC 5389 IPv4 `MAPPED-ADDRESS` 或 `XOR-MAPPED-ADDRESS` 属性值。
fn decode_ipv4_mapped_attr(value: &[u8], xored: bool) -> Option<SocketAddr> {
    if value.len() < 8 {
        return None;
    }
    let family = value[1];
    if family != 0x01 {
        return None;
    }
    let raw_port = u16::from_be_bytes([value[2], value[3]]);
    let port = if xored {
        raw_port ^ ((STUN_MAGIC_COOKIE >> 16) as u16)
    } else {
        raw_port
    };
    let cookie_bytes = STUN_MAGIC_COOKIE.to_be_bytes();
    let ip = if xored {
        Ipv4Addr::new(
            value[4] ^ cookie_bytes[0],
            value[5] ^ cookie_bytes[1],
            value[6] ^ cookie_bytes[2],
            value[7] ^ cookie_bytes[3],
        )
    } else {
        Ipv4Addr::new(value[4], value[5], value[6], value[7])
    };
    Some(SocketAddr::new(IpAddr::V4(ip), port))
}
