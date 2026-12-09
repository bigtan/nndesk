//! Iroh 底层端点构造、`RelayPolicy` 协议校验、Home Relay 连接诊断与低延迟 CUBIC QUIC 传输参数模块。
//!
//! @author kongweiguang

use std::{
    net::{Ipv4Addr, Ipv6Addr},
    str::FromStr,
    time::Duration,
};

use iroh::{
    Endpoint, RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey, Watcher as _,
    endpoint::{AckFrequencyConfig, BindOpts, QuicTransportConfig, VarInt, presets},
    tls::CaTlsConfig,
};
use iroh_mdns_address_lookup::MdnsAddressLookup;
use nndesk_application::{
    AppError,
    ports::transport::{PeerAddress, RelayPolicy},
};
use nndesk_domain::TransportPathKind;
use nndesk_protocol::PROTOCOL_ALPN;
use tracing::{info, warn};

use crate::{
    discovery::NNDESK_MDNS_SERVICE_NAME,
    endpoint::EndpointConfig,
    proxy::{normalize_http_proxy_url, resolve_system_http_proxy},
    stats::classify_ip_path_kind,
    stun::{StunNatProbeResult, probe_domestic_stun_mapping},
};

pub(crate) const POLICY_SWAP_CLOSE_BUDGET: Duration = Duration::from_secs(3);
const DATAGRAM_BUFFER_BYTES: usize = 256 * 1024;
const CONNECTION_RECEIVE_WINDOW_BYTES: u32 = 16 * 1024 * 1024;
const CONNECTION_SEND_WINDOW_BYTES: u64 = 16 * 1024 * 1024;
const STREAM_RECEIVE_WINDOW_BYTES: u32 = 2 * 1024 * 1024;
const MAX_CONCURRENT_UNI_STREAMS: u32 = 256;
const MAX_CONCURRENT_BIDI_STREAMS: u32 = 64;

/// 经严格校验后的中继运行模式，确保 `Custom` 与 `Disabled` 绝不隐式连接公共 N0 基础设施。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ValidatedRelayMode {
    DefaultN0,
    Custom(Vec<RelayUrl>),
    Disabled,
}

impl ValidatedRelayMode {
    /// 判断当前策略是否允许使用中继转发路径。
    pub fn allows_relay(&self) -> bool {
        !matches!(self, Self::Disabled)
    }
}

/// 校验并解析 `RelayPolicy`：拒绝空列表或非 `http(s)://` 畸形地址，对合法 URL 保序去重。
pub fn validate_relay_policy(policy: &RelayPolicy) -> Result<ValidatedRelayMode, AppError> {
    match policy {
        RelayPolicy::DefaultN0 => Ok(ValidatedRelayMode::DefaultN0),
        RelayPolicy::Disabled => Ok(ValidatedRelayMode::Disabled),
        RelayPolicy::Custom(raw_urls) => {
            let parsed = parse_relay_policy_urls(raw_urls)?;
            if parsed.is_empty() {
                return Err(AppError::InvalidState(
                    "自定义中继模式至少需要提供一个合法的 http(s):// 中继地址".to_owned(),
                ));
            }
            Ok(ValidatedRelayMode::Custom(parsed))
        }
    }
}

/// 解析多条或分隔符拼接的自定义 `iroh-relay` 地址并执行协议头校验与去重。
pub fn parse_relay_policy_urls(raw_entries: &[String]) -> Result<Vec<RelayUrl>, AppError> {
    let mut urls = Vec::new();
    for entry in raw_entries {
        for piece in entry.split([',', ';', '\n', '\r']) {
            let trimmed = piece.trim();
            if trimmed.is_empty() {
                continue;
            }
            let url = RelayUrl::from_str(trimmed).map_err(|err| {
                AppError::InvalidState(format!("非法自定义中继地址 `{trimmed}`：{err}"))
            })?;
            let scheme = url.scheme();
            if scheme != "https" && scheme != "http" {
                return Err(AppError::InvalidState(format!(
                    "自定义中继地址必须使用 http:// 或 https:// 协议：`{trimmed}`"
                )));
            }
            if url.host_str().is_none() {
                return Err(AppError::InvalidState(format!(
                    "自定义中继地址缺少有效主机名：`{trimmed}`"
                )));
            }
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
    }
    Ok(urls)
}

/// 自定义中继附加连接提示：指定非默认 QUIC QAD UDP 端口及自建服下发的精确固定证书（DER）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CustomRelayHint {
    /// 自定义 QUIC 地址发现（QAD）UDP 端口；`None` 时沿用默认端口 `7842`。
    pub quic_port: Option<u16>,
    /// 额外信任的 X.509 证书 DER 字节列表（与内置 Mozilla 根证书合并，绝不跳过 TLS 校验）。
    pub extra_root_certs_der: Vec<Vec<u8>>,
}

/// 本地端点与 Home Relay 的真实连接健康快照（用于状态栏准确呈现与建链失败根因诊断）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RelayConnectionSnapshot {
    pub connected: bool,
    pub home_relay_url: Option<String>,
    pub last_error: Option<String>,
    pub observed_public_addrs: usize,
}

/// RFC 9002 默认 QUIC 初始 RTT（333ms）：
/// `noq-proto` 基于 `initial_rtt / 10` 计算全部 9 轮 QNT UDP 打洞探测窗口（约 4.13s）；
/// 严禁为局域网微调而将其压低（例如 30ms 会将整个跨网打洞窗口坍缩至 384ms，直接扼杀 WAN UDP P2P）。
pub const DEFAULT_QUIC_INITIAL_RTT: Duration = Duration::from_millis(333);

/// 判断给定校验后中继模式与端点配置是否应执行国内多节点 STUN NAT 映射预探测：
/// - `DefaultN0` 与自建 `Custom` 单中继模式均开启（单中继部署同样依赖多 STUN 节点判定 Cone NAT、预热公网 `external_addr` 与复用本地 UDP 端口）；
/// - 仅在环回隔离模式、显式关闭 STUN 探测或 `Disabled` 纯局域网模式下跳过。
pub fn should_probe_domestic_stun(mode: &ValidatedRelayMode, config: &EndpointConfig) -> bool {
    matches!(
        mode,
        ValidatedRelayMode::DefaultN0 | ValidatedRelayMode::Custom(_)
    ) && !config.bind_loopback_only
        && config.enable_domestic_stun_probe
}

/// 按校验后的中继策略、国内 STUN 探测与自定义 QAD/证书提示构造底层 `iroh::Endpoint`。
pub(crate) async fn bind_raw_endpoint(
    secret_key: &SecretKey,
    config: &EndpointConfig,
    mode: &ValidatedRelayMode,
    hint: &CustomRelayHint,
) -> Result<Endpoint, AppError> {
    let stun_probe = if should_probe_domestic_stun(mode, config) {
        probe_domestic_stun_mapping().await
    } else {
        None
    };

    let endpoint = if let Some(probe) = stun_probe {
        let builder = build_endpoint_builder(secret_key, config, mode, hint, Some(probe))?;
        match builder.bind().await {
            Ok(ep) => ep,
            Err(err) => {
                warn!(
                    local_port = probe.local_port,
                    error = %err,
                    "复用 STUN 探测 UDP 端口绑定失败，已自动回退随机端口继续启动"
                );
                build_endpoint_builder(secret_key, config, mode, hint, None)?
                    .bind()
                    .await
                    .map_err(|bind_err| {
                        AppError::Transport(format!("绑定本地 Iroh 端点失败：{bind_err}"))
                    })?
            }
        }
    } else {
        build_endpoint_builder(secret_key, config, mode, hint, None)?
            .bind()
            .await
            .map_err(|err| AppError::Transport(format!("绑定本地 Iroh 端点失败：{err}")))?
    };

    if mode.allows_relay()
        && !config.online_timeout.is_zero()
        && tokio::time::timeout(config.online_timeout, endpoint.online())
            .await
            .is_err()
    {
        if config.strict_online_check {
            if tokio::time::timeout(Duration::from_secs(1), endpoint.close())
                .await
                .is_err()
            {
                spawn_bounded_endpoint_close(endpoint);
            }
            return Err(AppError::Timeout("等待 Home Relay 上线超时".to_owned()));
        }
        let snap = inspect_relay_connection(&endpoint);
        warn!(
            wait_ms = config.online_timeout.as_millis() as u64,
            last_error = ?snap.last_error,
            "Home Relay 在预热窗口内尚未完成握手，端点已降级就绪并将由 Iroh 在后台自动重连"
        );
    }

    Ok(endpoint)
}

/// 组装 `iroh::endpoint::Builder`，集中处理代理、自定义中继证书固定、环回与 STUN 端口复用绑定。
fn build_endpoint_builder(
    secret_key: &SecretKey,
    config: &EndpointConfig,
    mode: &ValidatedRelayMode,
    hint: &CustomRelayHint,
    stun_probe: Option<StunNatProbeResult>,
) -> Result<iroh::endpoint::Builder, AppError> {
    let mut builder = match mode {
        ValidatedRelayMode::DefaultN0 => {
            let mut b = Endpoint::builder(presets::N0);
            let proxy = config
                .proxy_url
                .as_deref()
                .and_then(normalize_http_proxy_url)
                .or_else(resolve_system_http_proxy);
            if let Some(proxy_url) = proxy {
                info!(
                    proxy = %proxy_url,
                    "DefaultN0 端点已自动应用 HTTP/HTTPS 代理，用于加速或连通海外 N0 中继与 Pkarr 发现"
                );
                b = b.proxy_url(proxy_url.into());
            }
            b
        }
        ValidatedRelayMode::Custom(urls) => {
            let relay_configs: Vec<RelayConfig> = urls
                .iter()
                .cloned()
                .map(|url| {
                    let mut cfg = RelayConfig::from(url);
                    if let Some(port) = hint.quic_port
                        && let Some(quic) = cfg.quic.as_mut()
                    {
                        quic.port = port;
                    }
                    cfg
                })
                .collect();
            let relay_map = RelayMap::from_iter(relay_configs);
            let mut b =
                Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Custom(relay_map));
            if let Some(proxy_url) = config
                .proxy_url
                .as_deref()
                .and_then(normalize_http_proxy_url)
            {
                b = b.proxy_url(proxy_url.into());
            }
            if !hint.extra_root_certs_der.is_empty() {
                let ca_tls = CaTlsConfig::embedded()
                    .with_extra_roots(hint.extra_root_certs_der.iter().cloned().map(Into::into));
                b = b.ca_tls_config(ca_tls);
            }
            b
        }
        ValidatedRelayMode::Disabled => {
            Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
        }
    };

    builder = builder
        .secret_key(secret_key.clone())
        .transport_config(build_quic_transport_config());

    if config.accept_incoming {
        builder = builder.alpns(vec![PROTOCOL_ALPN.to_vec()]);
    }

    if config.bind_loopback_only {
        builder = builder
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .map_err(|err| AppError::Transport(format!("配置环回监听地址失败：{err}")))?;
    } else if let Some(probe) = stun_probe {
        builder = builder
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::UNSPECIFIED, probe.local_port))
            .map_err(|err| AppError::Transport(format!("绑定 STUN 复用 IPv4 端口失败：{err}")))?
            .bind_addr_with_opts(
                (Ipv6Addr::UNSPECIFIED, 0),
                BindOpts::default().set_is_required(false),
            )
            .map_err(|err| AppError::Transport(format!("配置可选 IPv6 监听地址失败：{err}")))?
            .external_addr(probe.external_addr);
    }

    if config.enable_mdns {
        builder = builder
            .address_lookup(MdnsAddressLookup::builder().service_name(NNDESK_MDNS_SERVICE_NAME));
    }

    Ok(builder)
}

/// 读取底层 `iroh::Endpoint` 的实时 Home Relay 连接状态与公网直连地址数量。
pub fn inspect_relay_connection(endpoint: &Endpoint) -> RelayConnectionSnapshot {
    let statuses = endpoint.home_relay_status().get();
    let connected_relay = statuses
        .iter()
        .find(|status| status.is_connected())
        .map(|status| status.url().to_string());
    let fallback_relay = statuses.first().map(|status| status.url().to_string());
    let last_error = if connected_relay.is_some() {
        None
    } else {
        statuses
            .iter()
            .find_map(|status| status.last_error().map(|err| format!("{err:#}")))
    };
    let addr = endpoint.addr();
    let observed_public_addrs = addr
        .ip_addrs()
        .filter(|sock| classify_ip_path_kind(sock.ip()) == TransportPathKind::DirectWan)
        .count();
    let home_relay_url = connected_relay
        .clone()
        .or(fallback_relay)
        .or_else(|| addr.relay_urls().next().map(ToString::to_string));

    RelayConnectionSnapshot {
        connected: connected_relay.is_some(),
        home_relay_url,
        last_error,
        observed_public_addrs,
    }
}

/// 根据本机中继健康度、当前策略与目标票据完整度，生成可直接指导排查的中文建链失败原因。
pub fn diagnose_connect_failure(
    policy: &RelayPolicy,
    target: &PeerAddress,
    local_relay: &RelayConnectionSnapshot,
    timed_out: bool,
    raw_error: Option<&str>,
) -> String {
    let prefix = if timed_out {
        "连接对端 Iroh 节点超时"
    } else {
        "连接对端 Iroh 节点失败"
    };
    let detail_suffix = raw_error
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("（底层错误：{s}）"))
        .unwrap_or_default();

    if matches!(policy, RelayPolicy::Disabled) {
        return format!(
            "{prefix}：当前已禁用公网中继（仅允许局域网直连），跨网连接请在「设置 → 网络」启用默认 N0 或自建中继{detail_suffix}"
        );
    }

    if !local_relay.connected {
        let relay_kind = match policy {
            RelayPolicy::DefaultN0 => "海外默认 N0 公共中继",
            RelayPolicy::Custom(_) => "自定义私有中继",
            RelayPolicy::Disabled => "中继",
        };
        let err_hint = local_relay
            .last_error
            .as_deref()
            .map(|e| format!("：{e}"))
            .unwrap_or_default();
        return format!(
            "{prefix}：本机尚未连通{relay_kind}{err_hint}。公网跨家庭网连接需双方均连通同一套中继，请检查网络/系统代理或部署国内自建 nndesk-server 中继{detail_suffix}"
        );
    }

    let local_host = local_relay
        .home_relay_url
        .as_deref()
        .map(short_relay_host)
        .unwrap_or("已连通");

    match target
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(peer_relay) => {
            let peer_host = short_relay_host(peer_relay);
            format!(
                "{prefix}（本机中继 {local_host} 已连通，对端中继 {peer_host}）：请确认对端未关闭程序、双方使用同一套中继且对端网络可访问该中继；国内跨家庭网若海外 N0 丢包/受限，建议改用自建 nndesk-server 中继{detail_suffix}"
            )
        }
        None => {
            format!(
                "{prefix}（本机中继 {local_host} 已连通，但目标未附带中继地址且公网 Pkarr 节点查询未命中）：请让对端刷新并重新复制最新 nnd1: 分享票据，或确认双方均可访问 dns.iroh.link / 改用自建中继{detail_suffix}"
            )
        }
    }
}

fn short_relay_host(url: &str) -> &str {
    let stripped = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))
        .unwrap_or(url.trim());
    stripped.trim_end_matches('/').trim_end_matches('.')
}

/// 在调用方预算耗尽或超时后，以独立有界任务继续完成底层 `Endpoint::close()` 回收端口资源。
pub(crate) fn spawn_bounded_endpoint_close(endpoint: Endpoint) {
    tokio::spawn(async move {
        let _ = tokio::time::timeout(POLICY_SWAP_CLOSE_BUDGET, endpoint.close()).await;
    });
}

/// 返回生产环境默认 QUIC 拥塞控制工厂（RFC 8312/9438 `CubicConfig`），
/// 供 `build_quic_transport_config` 与回归测试共享单一真值，防止回退至存在静置塌缩缺陷的实验性 `Bbr3Config`。
pub fn default_congestion_controller_factory()
-> std::sync::Arc<dyn noq_proto::congestion::ControllerFactory + Send + Sync> {
    std::sync::Arc::new(noq_proto::congestion::CubicConfig::default())
}

/// 构造适配远程桌面四平面并发与高频 Datagram 的低延迟 QUIC 传输参数：
/// - 选用生产稳定的 RFC 8312/9438 `CubicConfig` 替代 `noq-proto 1.5` 实验性 `Bbr3Config`：
///   `Bbr3::on_end_acks` 的 `else if app_limited` 缺陷会在后台静置低速率保活（500ms Ping / 750ms 静帧）期间
///   将 `is_app_limited` 误清零并覆写 `max_bw_filter`，导致 12 秒内 `pacing_rate` 塌缩数千倍、切回前台时画面与点击卡死；
///   CUBIC 在 `app_limited` 期间严格保持窗口不衰减且由 `cwnd / srtt` 稳定驱动平滑 pacing；
/// - 保留 RFC 9002 默认 `initial_rtt(333ms)`（`DEFAULT_QUIC_INITIAL_RTT`）：
///   `noq-proto` 按 `initial_rtt / 10` 推导整个 9 轮 QNT 打洞窗口，必须维持 333ms 保障跨网 WAN UDP P2P 有完整 ~4.13s 打洞窗口；
///   局域网真实 RTT 在首个握手 RTT 样本到达后即刻收敛，不牺牲 LAN 首帧延迟；
/// - `AckFrequencyConfig(max_ack_delay = 2ms)` 将对端延迟 ACK 上限从默认 `25ms` 收紧至 `2ms`，
///   消除局域网低包率与控制交互路径上多余的 25ms QUIC Delayed ACK 惩罚。
fn build_quic_transport_config() -> QuicTransportConfig {
    let mut ack_freq = AckFrequencyConfig::default();
    ack_freq
        .ack_eliciting_threshold(VarInt::from_u32(1))
        .max_ack_delay(Some(Duration::from_millis(2)));

    let mut builder = QuicTransportConfig::builder()
        .congestion_controller_factory(default_congestion_controller_factory())
        .initial_rtt(DEFAULT_QUIC_INITIAL_RTT)
        .ack_frequency_config(Some(ack_freq))
        .receive_window(VarInt::from_u32(CONNECTION_RECEIVE_WINDOW_BYTES))
        .send_window(CONNECTION_SEND_WINDOW_BYTES)
        .stream_receive_window(VarInt::from_u32(STREAM_RECEIVE_WINDOW_BYTES))
        .datagram_receive_buffer_size(Some(DATAGRAM_BUFFER_BYTES))
        .datagram_send_buffer_size(DATAGRAM_BUFFER_BYTES)
        .max_concurrent_uni_streams(VarInt::from_u32(MAX_CONCURRENT_UNI_STREAMS))
        .max_concurrent_bidi_streams(VarInt::from_u32(MAX_CONCURRENT_BIDI_STREAMS))
        .keep_alive_interval(Duration::from_secs(5));
    if let Ok(idle_timeout) = Duration::from_secs(20).try_into() {
        builder = builder.max_idle_timeout(Some(idle_timeout));
    }
    builder.build()
}
