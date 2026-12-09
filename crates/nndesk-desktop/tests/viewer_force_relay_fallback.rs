//! 「使用安全中转连接」寻址决策回归测试：
//! 锁死目标无 `relay_url` 时回退本机活跃 Home Relay（不再静默跳过），
//! 两者皆无时返回不可用，以及确定中继后清空直连地址阻止打洞切回直连。
//!
//! @author kongweiguang

use nndesk_application::ports::transport::PeerAddress;
use nndesk_desktop::viewer_force_relay::{
    ForceRelayResolution, apply_force_relay_to_target, resolve_force_relay,
};
use nndesk_domain::EndpointIdentity;

fn sample_target(relay: Option<&str>) -> PeerAddress {
    let endpoint = EndpointIdentity::parse("peer-endpoint-id").expect("合法测试节点标识");
    let mut target = PeerAddress::from_endpoint(endpoint);
    target.relay_url = relay.map(ToOwned::to_owned);
    target.direct_addrs = vec![
        "192.168.1.20:7000".to_owned(),
        "[2001:db8::2]:7000".to_owned(),
    ];
    target
}

#[test]
fn not_requested_keeps_direct_first_target_untouched() {
    let mut target = sample_target(None);
    let resolution = apply_force_relay_to_target(&mut target, false, Some("https://relay.local/"));
    assert_eq!(resolution, ForceRelayResolution::NotRequested);
    assert_eq!(target.direct_addrs.len(), 2);
    assert!(target.relay_url.is_none());
}

#[test]
fn target_relay_has_priority_over_local_home_relay() {
    let mut target = sample_target(Some("https://peer-relay.example/"));
    let resolution = apply_force_relay_to_target(&mut target, true, Some("https://home.example/"));
    assert_eq!(
        resolution,
        ForceRelayResolution::TargetRelay("https://peer-relay.example/".to_owned())
    );
    assert!(target.direct_addrs.is_empty(), "强制中转必须清空直连地址");
}

#[test]
fn missing_target_relay_falls_back_to_local_home_relay_instead_of_skipping() {
    let mut target = sample_target(None);
    let resolution = apply_force_relay_to_target(&mut target, true, Some("https://home.example/"));
    assert_eq!(
        resolution,
        ForceRelayResolution::LocalHomeRelay("https://home.example/".to_owned())
    );
    assert_eq!(target.relay_url.as_deref(), Some("https://home.example/"));
    assert!(target.direct_addrs.is_empty());
}

#[test]
fn blank_relays_are_treated_as_unavailable_and_target_is_preserved() {
    let mut target = sample_target(Some("   "));
    let resolution = apply_force_relay_to_target(&mut target, true, Some(""));
    assert_eq!(resolution, ForceRelayResolution::Unavailable);
    assert!(!resolution.has_relay());
    assert_eq!(
        target.direct_addrs.len(),
        2,
        "不可用时保留直连以免会话直接断开"
    );
    assert_eq!(
        resolve_force_relay(true, None, None),
        ForceRelayResolution::Unavailable
    );
}
