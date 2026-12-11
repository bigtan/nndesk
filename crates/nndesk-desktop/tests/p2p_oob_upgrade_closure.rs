//! 部署端通告和端点绑定之间的兼容性回归。@author kongweiguang

use nndesk_application::ports::transport::{PeerTransport, RelayPolicy};
use nndesk_desktop::account_sync::extract_startup_custom_relay_hint;
use nndesk_desktop::server_client::ServerHealthResponse;
use serde_json::json;

/// 覆盖旧服缺省与双栈字面地址，防止使用中继 HTTP 端口代替 STUN 端口。
#[test]
fn advertised_ports_are_bound_to_the_relay_host() {
    for (url, host) in [
        ("https://192.0.2.1:9443", "192.0.2.1"),
        ("https://[2001:db8::7]:9443", "[2001:db8::7]"),
    ] {
        let mut health = json!({"status":"ok","version":"1","registration_mode":"open","embedded_relay_enabled":true,"relay_url":url});
        let old: ServerHealthResponse = serde_json::from_value(health.clone()).unwrap();
        assert_eq!(old.relay_stun_ports, None);
        health["relay_stun_ports"] = json!([3478, 3479]);
        let new: ServerHealthResponse = serde_json::from_value(health).unwrap();
        let stored=json!({"server_url":url,"username":"viewer","token":"fixture","relay_url":new.relay_url,"relay_stun_ports":new.relay_stun_ports}).to_string();
        let hint = extract_startup_custom_relay_hint(
            Some(&stored),
            &RelayPolicy::Custom(vec![url.into()]),
        );
        assert_eq!(
            hint.stun_addrs,
            [
                format!("{host}:3478").parse().unwrap(),
                format!("{host}:3479").parse().unwrap()
            ]
        );
    }
}

/// 使用桌面组合根的共享传输包装器与真实控制泵入口，覆盖能力握手先于媒体启动的情况。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn negotiated_signals_reach_both_session_roles() {
    use nndesk_desktop::{
        host_net_diag::build_host_peer_capabilities_ext, shared_peer::SharedPeerTransport,
    };
    use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };
    let host = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .unwrap();
    let viewer = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .unwrap();
    let (viewer, host) = tokio::join!(
        viewer.connect_peer(
            host.local_peer_address().unwrap(),
            Instant::now() + Duration::from_secs(4)
        ),
        host.accept_peer()
    );
    let viewer = SharedPeerTransport::new(Arc::new(viewer.unwrap()));
    let host = SharedPeerTransport::new(Arc::new(host.unwrap()));
    let caps = build_host_peer_capabilities_ext(false, "test");
    assert!(!viewer.trigger_p2p_upgrade());
    for (sender, receiver) in [(&viewer, &host), (&host, &viewer)] {
        sender.send_control(&caps).await.unwrap();
        assert!(!receiver.route_p2p_control(&receiver.recv_control().await.unwrap().unwrap()));
    }
    assert!(!host.trigger_p2p_upgrade());
    viewer.set_p2p_force_relay(true);
    assert!(!viewer.trigger_p2p_upgrade());
    viewer.set_p2p_force_relay(false);
    assert!(viewer.trigger_p2p_upgrade());
    let mut pumps = tokio::task::JoinSet::new();
    for peer in [viewer.clone(), host.clone()] {
        pumps.spawn(async move {
            while let Ok(Some(msg)) = peer.recv_control().await {
                assert!(peer.route_p2p_control(&msg));
            }
        });
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while [
            viewer.stats().p2p_upgrade_phase,
            host.stats().p2p_upgrade_phase,
        ] != [nndesk_domain::P2pUpgradePhase::UpgradedDirect; 2]
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    viewer.set_p2p_force_relay(true);
    tokio::time::timeout(Duration::from_millis(250), async {
        while [viewer.p2p_upgrade_phase(), host.p2p_upgrade_phase()]
            .contains(&nndesk_domain::P2pUpgradePhase::UpgradedDirect)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
