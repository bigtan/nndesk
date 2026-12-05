//! 本机物理单播 IP 提纯与历史轮换密钥幽灵设备识别辅助模块：
//! - 从 Iroh 端点 `direct_addrs` 提取真实主机单播 IP（排除环回、未指定、链路本地 `169.254.x.x`、测试/TUN 虚拟段及 `.1` 虚拟网桥网关）；
//! - 精准识别同系统、同名（或占位名）且共享本机物理网卡单播 IP 的旧密钥幽灵记录，供运行时从界面、SQLite 与云端自动剔除。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
};

use nndesk_application::is_placeholder_device_name;
use nndesk_domain::{Device, DeviceOs, EndpointIdentity};

/// 解析 `"ip:port"` 或裸 `"ip"` 字符串中的主机 `IpAddr`。
pub fn parse_host_ip(raw: &str) -> Option<IpAddr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return Some(sock.ip());
    }
    trimmed.parse::<IpAddr>().ok()
}

/// 判断给定 `IpAddr` 是否属于可用于跨会话同机比对的本机物理/局域网真实主机单播地址：
/// - 剔除环回、未指定、组播、广播与 IPv4/IPv6 链路本地地址（`169.254.x.x` / `fe80::/10`）；
/// - 剔除 Clash/基准测试虚拟段（`198.18.0.0/15`）以及典型虚拟网桥宿主 `.1` 网关（如 `172.16..=31.x.1`、`192.168.56.1`、`192.168.122.1` 等末段 `.1` 网关，仅保留 `.2..=254` 主机单播地址）。
pub fn is_physical_host_unicast_ip(ip: IpAddr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_broadcast() || v4.is_link_local() || v4.is_documentation() {
                return false;
            }
            let [a, b, _c, d] = v4.octets();
            if a == 198 && (b == 18 || b == 19) {
                return false;
            }
            if matches!(d, 0 | 1 | 255) {
                return false;
            }
            true
        }
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
            let is_doc = segs[0] == 0x2001 && segs[1] == 0x0db8;
            let is_ula_gateway =
                (segs[0] & 0xfe00) == 0xfc00 && segs[1..7].iter().all(|&s| s == 0) && segs[7] == 1;
            !is_link_local && !is_doc && !is_ula_gateway
        }
    }
}

/// 从 `endpoint.local_peer_address().direct_addrs` 提取本机全部可用于幽灵设备比对的真实主机单播 IP 集合。
pub fn extract_local_physical_unicast_ips(direct_addrs: &[String]) -> HashSet<IpAddr> {
    direct_addrs
        .iter()
        .filter_map(|raw| parse_host_ip(raw))
        .filter(|ip| is_physical_host_unicast_ip(*ip))
        .collect()
}

/// 判断一条非当前 `local_id` 的设备记录是否为本机重装/密钥轮换残留的历史幽灵记录：
/// 必须同时满足同操作系统、名称为占位名或与当前本机名一致，且至少一个局域网地址命中本机真实主机单播 IP。
pub fn is_ghost_local_device(
    dev: &Device,
    local_id: &EndpointIdentity,
    local_os: DeviceOs,
    local_device_name: &str,
    local_unicast_ips: &HashSet<IpAddr>,
) -> bool {
    if dev.endpoint_id == *local_id || dev.os != local_os || local_unicast_ips.is_empty() {
        return false;
    }
    let trimmed_local = local_device_name.trim();
    let name_matches = is_placeholder_device_name(&dev.name)
        || (!trimmed_local.is_empty() && dev.name.trim().eq_ignore_ascii_case(trimmed_local));
    if !name_matches {
        return false;
    }
    dev.lan_addresses
        .iter()
        .filter_map(|raw| parse_host_ip(raw))
        .any(|ip| local_unicast_ips.contains(&ip))
}
