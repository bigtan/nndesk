//! 热更新与线缆候选预算的回归。@author kongweiguang
use super::*;

/// 同一个轮次读取器必须反映端点维护器及中继端口的热更新。
#[tokio::test]
async fn rounds_read_current_endpoint_state() {
    let endpoint = crate::IrohTransportEndpoint::bind(crate::EndpointConfig::loopback())
        .await
        .unwrap();
    let context = RoundContext {
        local: String::new(),
        remote: String::new(),
        endpoint: endpoint.state.clone(),
        remote_nat: Default::default(),
        loopback: true,
    };
    let before = context.environment();
    let new_stun = "127.0.0.1:31478".parse().unwrap();
    {
        let mut active = endpoint.state.write().unwrap();
        active.relay_hint.stun_addrs = vec![new_stun];
        active.stun = crate::external_addr_maintainer::ExternalAddrMaintainer::new(
            &active.endpoint,
            StunTopologyProbe {
                port_stride: Some(7),
                ..Default::default()
            },
            &[],
            false,
        );
    }
    let after = context.environment();
    assert_ne!(before.stun, after.stun);
    assert_eq!(after.stun, [new_stun]);
    assert_eq!(after.cached.port_stride, Some(7));
}

/// 填满 IPv4 预测槽位后仍应通告两条具有真实绑定端口的 IPv6 候选。
#[test]
fn full_ipv4_predictions_reserve_ipv6() {
    let limit = nndesk_protocol::MAX_P2P_UPGRADE_CANDIDATES;
    let mut candidates = (0..limit)
        .map(|index| format!("192.0.2.1:{}", 4000 + index))
        .collect();
    append_ipv6(
        &mut candidates,
        &[
            "2606:4700::1".parse().unwrap(),
            "2606:4700::2".parse().unwrap(),
        ],
        5000,
    );
    assert_eq!(candidates.len(), limit);
    assert_eq!(
        &candidates[limit - 2..],
        ["[2606:4700::1]:5000", "[2606:4700::2]:5000"]
    );
}
