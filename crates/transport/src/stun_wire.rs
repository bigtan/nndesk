//! RFC 5389 STUN 线缆编解码与四服异源观测纯确定性 NAT 拓扑判定模块。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
};

use nndesk_domain::TransportPathKind;

use crate::{net_env::is_unusable_direct_ip, stats::classify_ip_path_kind};

const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_SUCCESS: u16 = 0x0101;
const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_HEADER_LEN: usize = 20;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
const ATTR_LEGACY_XOR_MAPPED_ADDRESS: u16 = 0x8020;

/// 四服 STUN 异源对比得出的本机 UDP NAT 拓扑分类。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StunNatTopology {
    /// 端点无关型锥形 NAT（或公网直通 / 1:1 端口保持），支持跨网 UDP P2P 打洞。
    Cone,
    /// 地址/端口相关型对称 NAT，每次访问不同目标 IP 分配不同外部端口，常规双端对称打洞受阻。
    Symmetric,
    /// 本机套接字正常绑定但全部异源 STUN UDP 探测均无响应（企业防火墙或校园网封禁出站 UDP）。
    UdpBlocked,
    /// 尚未执行探测或本机 UDP 套接字绑定失败。
    #[default]
    Unknown,
}

impl StunNatTopology {
    /// 返回与诊断报告、日志及协议侧一致的稳定小写分类码。
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::Cone => "cone",
            Self::Symmetric => "symmetric",
            Self::UdpBlocked => "udp_blocked",
            Self::Unknown => "unknown",
        }
    }

    /// 转换为领域层统一的 `NatTopologyKind` 值对象（供 `PeerNetEnvSnapshot` 与 `LinkDiagReport` 直接填充）。
    pub const fn into_domain(self) -> nndesk_domain::NatTopologyKind {
        match self {
            Self::Cone => nndesk_domain::NatTopologyKind::Cone,
            Self::Symmetric => nndesk_domain::NatTopologyKind::Symmetric,
            Self::UdpBlocked => nndesk_domain::NatTopologyKind::UdpBlocked,
            Self::Unknown => nndesk_domain::NatTopologyKind::Unknown,
        }
    }
}

impl From<StunNatTopology> for nndesk_domain::NatTopologyKind {
    fn from(value: StunNatTopology) -> Self {
        value.into_domain()
    }
}

/// 单台异源 STUN 服务器返回的公网映射观测样本。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StunServerObservation {
    /// 实际发送探测包的目标 STUN 服务器 IP（用于异源去重，防止同源两包伪造锥形确认）。
    pub server_ip: IpAddr,
    /// 该服务器观测到的本机出口 `IP:Port`。
    pub mapped_addr: SocketAddr,
}

/// 四服 STUN 异源探测完整报告（同时服务 NAT 拓扑诊断、`iroh` 候选注入与 `webrtc-host` `srflx` 候选生成）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StunTopologyProbe {
    pub local_port: u16,
    pub topology: StunNatTopology,
    pub external_addr: Option<SocketAddr>,
    pub confirmed_cone: bool,
    pub port_preserved: bool,
    pub port_stride: Option<i32>,
    pub observations: Vec<StunServerObservation>,
}

impl StunTopologyProbe {
    /// 提取可安全静态注入 `iroh` QNT 打洞列表的锥形公网候选（对称 NAT 与 UDP 封禁严格返回 `None`）。
    pub fn to_cone_probe_result(&self) -> Option<StunNatProbeResult> {
        if self.topology != StunNatTopology::Cone {
            return None;
        }
        let addr = self.external_addr?;
        Some(StunNatProbeResult {
            local_port: self.local_port,
            external_addr: addr,
            confirmed_cone: self.confirmed_cone,
        })
    }

    /// 仅在同一出口呈稳定小步长时向前预测两次分配，越界端口不能回绕成为候选。
    pub fn predicted_external_addrs(&self) -> Vec<SocketAddr> {
        let Some(last) = self.external_addr else {
            return Vec::new();
        };
        match (self.topology, self.port_stride) {
            (StunNatTopology::Cone, _) => vec![last],
            (StunNatTopology::Symmetric, Some(delta))
                if (1..=8).contains(&delta.unsigned_abs()) =>
            {
                (0..=2)
                    .filter_map(|step| {
                        let port = u16::try_from(i32::from(last.port()) + step * delta).ok()?;
                        (port != 0).then(|| SocketAddr::new(last.ip(), port))
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }
}

/// 国内 STUN 并发探测确认的可注入公网映射结果（保持与既有调用方 100% 兼容）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StunNatProbeResult {
    /// 探测所绑定的本机 IPv4 UDP 端口。
    pub local_port: u16,
    /// 国内直连出口侧真实公网 IPv4 `IP:Port`。
    pub external_addr: SocketAddr,
    /// 是否由至少两个独立异源 STUN 节点交叉确认端点无关型锥形 NAT。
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

/// 解析 RFC 5389 STUN Binding Response，严格校验事务 ID 与 Magic Cookie，
/// 优先提取 `XOR-MAPPED-ADDRESS`（含兼容国内部分节点的 `0x8020` 草案属性），回退 `MAPPED-ADDRESS`。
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
        if (attr_type == ATTR_XOR_MAPPED_ADDRESS || attr_type == ATTR_LEGACY_XOR_MAPPED_ADDRESS)
            && let Some(addr) = decode_mapped_attr(value, expected_tx_id, true)
        {
            return Some(addr);
        }
        if attr_type == ATTR_MAPPED_ADDRESS && fallback_mapped.is_none() {
            fallback_mapped = decode_mapped_attr(value, expected_tx_id, false);
        }
        let padded_len = (attr_len + 3) & !3;
        offset = value_start.saturating_add(padded_len);
    }

    fallback_mapped
}

/// 根据无服务器来源标签的公网观测列表提取可安全用于 UDP 打洞的锥形候选（保留纯地址列表兼容入口）。
pub fn select_cone_external_addr(
    local_port: u16,
    observations: &[SocketAddr],
) -> Option<(SocketAddr, bool)> {
    let public_v4: Vec<SocketAddr> = observations
        .iter()
        .copied()
        .filter(|addr| is_valid_public_ipv4_mapping(*addr))
        .collect();
    if public_v4.is_empty() {
        return None;
    }

    let mut ports_per_ip: HashMap<IpAddr, HashSet<u16>> = HashMap::new();
    let mut counts: HashMap<SocketAddr, usize> = HashMap::new();
    for addr in &public_v4 {
        ports_per_ip
            .entry(addr.ip())
            .or_default()
            .insert(addr.port());
        *counts.entry(*addr).or_insert(0) += 1;
    }
    if let Some((&addr, _)) = counts.iter().find(|(sa, count)| {
        **count >= 2
            && ports_per_ip
                .get(&sa.ip())
                .is_some_and(|ports| ports.len() == 1)
    }) {
        return Some((addr, true));
    }

    if public_v4.len() == 1 && public_v4[0].port() == local_port {
        return Some((public_v4[0], false));
    }
    None
}

/// 基于异源 STUN 观测集合纯确定性判定 `Cone` / `Symmetric` / `Unknown`。
///
/// 注意：纯观测切片入口在无有效公网回包（空观测或全部回包均为 `198.18.0.0/15` Fake-IP / 内网地址）时
/// 严格返回 `StunNatTopology::Unknown`，绝不在未证实公网基础连通性的前提下误报 `UdpBlocked`；
/// 需要结合真实公网发包数与公网 TCP 可达性判定 `UdpBlocked` 时请调用 `classify_stun_topology_with_reachability`。
pub fn classify_stun_topology(
    local_port: u16,
    observations: &[StunServerObservation],
) -> StunTopologyProbe {
    if local_port == 0 {
        return StunTopologyProbe::default();
    }

    let mut seen_servers = HashSet::with_capacity(observations.len());
    let mut deduped = Vec::with_capacity(observations.len());
    for obs in observations {
        if !is_valid_public_ipv4_mapping(obs.mapped_addr) {
            continue;
        }
        if seen_servers.insert(obs.server_ip) {
            deduped.push(*obs);
        }
    }

    classify_distinct_stun_observations(local_port, deduped)
}

/// 接收按发包顺序排列且已验证来源的样本，使自建双端口可参与对比，同时避免回包乱序影响步长。
pub(crate) fn classify_distinct_stun_observations(
    local_port: u16,
    deduped: Vec<StunServerObservation>,
) -> StunTopologyProbe {
    if deduped.is_empty() {
        return StunTopologyProbe {
            local_port,
            ..Default::default()
        };
    }

    let mut ports_by_ext_ip: HashMap<IpAddr, HashSet<u16>> = HashMap::new();
    let mut counts_by_addr: HashMap<SocketAddr, usize> = HashMap::new();
    for obs in &deduped {
        ports_by_ext_ip
            .entry(obs.mapped_addr.ip())
            .or_default()
            .insert(obs.mapped_addr.port());
        *counts_by_addr.entry(obs.mapped_addr).or_insert(0) += 1;
    }

    let best_confirmed = deduped
        .iter()
        .map(|obs| obs.mapped_addr)
        .rev()
        .filter(|addr| counts_by_addr[addr] >= 2 && ports_by_ext_ip[&addr.ip()].len() == 1)
        .max_by_key(|addr| counts_by_addr[addr]);
    if let Some(confirmed_addr) = best_confirmed {
        return StunTopologyProbe {
            local_port,
            topology: StunNatTopology::Cone,
            external_addr: Some(confirmed_addr),
            confirmed_cone: true,
            port_stride: None,
            port_preserved: confirmed_addr.port() == local_port,
            observations: deduped,
        };
    }

    if deduped.len() >= 2 {
        let mut deltas = deduped.windows(2).map(|pair| {
            i32::from(pair[1].mapped_addr.port()) - i32::from(pair[0].mapped_addr.port())
        });
        let port_stride = deltas.next().filter(|delta| {
            ports_by_ext_ip.len() == 1
                && (1..=8).contains(&delta.abs())
                && deltas.all(|other| other == *delta)
        });
        return StunTopologyProbe {
            local_port,
            topology: StunNatTopology::Symmetric,
            external_addr: deduped.last().map(|obs| obs.mapped_addr),
            port_stride,
            confirmed_cone: false,
            port_preserved: false,
            observations: deduped,
        };
    }

    let single = deduped[0].mapped_addr;
    StunTopologyProbe {
        local_port,
        topology: StunNatTopology::Cone,
        external_addr: Some(single),
        port_stride: None,
        confirmed_cone: false,
        port_preserved: single.port() == local_port,
        observations: deduped,
    }
}

/// 结合「已向真实公网 IP 发出的 STUN 探测数」与「公网 TCP 基础连通性」精确区分 `Unknown` 与 `UdpBlocked`：
/// - 离线、无公网路由、DNS 失败、全部目标/回包为 Fake-IP 或公网 TCP 亦不可达 -> `Unknown`（绝不误报红点）；
/// - 已确认公网 TCP 可达、确实向真实公网 STUN 节点发出 UDP 包且 100% 零响应超时 -> `UdpBlocked`。
pub fn classify_stun_topology_with_reachability(
    local_port: u16,
    observations: &[StunServerObservation],
    real_public_targets_sent: usize,
    wan_tcp_reachable: bool,
) -> StunTopologyProbe {
    if local_port == 0 {
        return StunTopologyProbe::default();
    }
    if !observations.is_empty() {
        return classify_stun_topology(local_port, observations);
    }
    let topology = if real_public_targets_sent > 0 && wan_tcp_reachable {
        StunNatTopology::UdpBlocked
    } else {
        StunNatTopology::Unknown
    };
    StunTopologyProbe {
        local_port,
        topology,
        ..Default::default()
    }
}

/// 校验 STUN 返回地址是否为真实可用的公网单播 IPv4（自动拦截私网、CGNAT 与 `198.18.0.0/15` Fake-IP）。
pub(crate) fn is_valid_public_ipv4_mapping(addr: SocketAddr) -> bool {
    addr.is_ipv4()
        && addr.port() > 0
        && !is_unusable_direct_ip(addr.ip())
        && classify_ip_path_kind(addr.ip()) == TransportPathKind::DirectWan
}

/// 解码 RFC 5389 IPv4/IPv6 `MAPPED-ADDRESS` 或 `XOR-MAPPED-ADDRESS` 属性值。
fn decode_mapped_attr(value: &[u8], tx_id: &[u8; 12], xored: bool) -> Option<SocketAddr> {
    if value.len() < 8 {
        return None;
    }
    let family = value[1];
    let raw_port = u16::from_be_bytes([value[2], value[3]]);
    let port = if xored {
        raw_port ^ ((STUN_MAGIC_COOKIE >> 16) as u16)
    } else {
        raw_port
    };
    let cookie_bytes = STUN_MAGIC_COOKIE.to_be_bytes();
    match family {
        0x01 => {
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
            Some(SocketAddr::V4(SocketAddrV4::new(ip, port)))
        }
        0x02 if value.len() >= 20 => {
            let mut raw = [0u8; 16];
            if xored {
                for i in 0..4 {
                    raw[i] = value[4 + i] ^ cookie_bytes[i];
                }
                for i in 0..12 {
                    raw[4 + i] = value[8 + i] ^ tx_id[i];
                }
            } else {
                raw.copy_from_slice(&value[4..20]);
            }
            Some(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(raw),
                port,
                0,
                0,
            )))
        }
        _ => None,
    }
}
