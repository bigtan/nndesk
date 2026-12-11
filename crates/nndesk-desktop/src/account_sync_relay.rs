//! 将桌面会话保存或发现的中继提示限定到对应的服务地址。
//!
//! @author kongweiguang

use super::{AccountSyncManager, StoredAccountSession, tasks::urls_contain_relay};
use crate::server_client::parse_pem_certs_to_der;
use nndesk_application::ports::transport::RelayPolicy;
use nndesk_transport::CustomRelayHint;

/// 证书与 QAD 端口只属于通告它们的中继；旧会话缺少 STUN 服务信息时使用国内发现。
fn matching_hint(
    urls: &[String],
    advertised: Option<&str>,
    quic_port: Option<u16>,
    stun_ports: Option<[u16; 2]>,
    pem: Option<&str>,
) -> CustomRelayHint {
    if !advertised.is_some_and(|url| urls_contain_relay(urls, url)) {
        return CustomRelayHint::default();
    }
    CustomRelayHint {
        quic_port,
        extra_root_certs_der: parse_pem_certs_to_der(pem),
        ..CustomRelayHint::from_stun_ports(advertised, stun_ports)
    }
}

/// 首次绑定前即恢复匹配的固定证书，避免先绑定再热切换引入端口变化。
pub fn extract_startup_custom_relay_hint(
    saved_session_json: Option<&str>,
    policy: &RelayPolicy,
) -> CustomRelayHint {
    let RelayPolicy::Custom(urls) = policy else {
        return CustomRelayHint::default();
    };
    let Some(stored) =
        saved_session_json.and_then(|raw| serde_json::from_str::<StoredAccountSession>(raw).ok())
    else {
        return CustomRelayHint::default();
    };
    matching_hint(
        urls,
        stored.relay_url.as_deref(),
        stored.relay_quic_port,
        stored.relay_stun_ports,
        stored.relay_quic_cert_pem.as_deref(),
    )
}

impl AccountSyncManager {
    /// 优先取在线发现的中继信息，尚未完成发现时才使用保存的会话。
    pub fn custom_relay_hint_for(&self, urls: &[String]) -> CustomRelayHint {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let discovered = &guard.discovered_relay;
        if discovered.relay_url.is_some() {
            matching_hint(
                urls,
                discovered.relay_url.as_deref(),
                discovered.relay_quic_port,
                discovered.relay_stun_ports,
                discovered.relay_quic_cert_pem.as_deref(),
            )
        } else if let Some(session) = &guard.session {
            matching_hint(
                urls,
                session.relay_url.as_deref(),
                session.relay_quic_port,
                session.relay_stun_ports,
                session.relay_quic_cert_pem.as_deref(),
            )
        } else {
            CustomRelayHint::default()
        }
    }
}
