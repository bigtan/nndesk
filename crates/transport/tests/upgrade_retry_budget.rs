//! 真实控制流触发、耗尽与重置自动重试预算。@author kongweiguang
use nndesk_application::ports::transport::PeerTransport;
use nndesk_domain::P2pUpgradePhase;
use nndesk_protocol::{
    ControlMessage, FEAT_OOB_P2P_UPGRADE, P2pUpgradeMessage as Signal, PunchMode,
};
use nndesk_transport::{EndpointConfig, IrohPeerTransport, IrohTransportEndpoint};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// 保留两个端点的所有权，测试期间只改变升级策略和信令。
async fn pair(
    config: EndpointConfig,
) -> (
    IrohTransportEndpoint,
    IrohTransportEndpoint,
    Arc<IrohPeerTransport>,
    Arc<IrohPeerTransport>,
) {
    let host = IrohTransportEndpoint::bind(config.clone()).await.unwrap();
    let viewer = IrohTransportEndpoint::bind(config).await.unwrap();
    let (client, server) = tokio::join!(
        viewer.connect_peer(
            host.local_peer_address().unwrap(),
            Instant::now() + Duration::from_secs(4)
        ),
        host.accept_peer()
    );
    (
        viewer,
        host,
        Arc::new(client.unwrap()),
        Arc::new(server.unwrap()),
    )
}

/// 没有能力和已经原生直连都应同步拒绝手动按钮。
#[tokio::test]
async fn native_direct_is_never_reserved() {
    let (_viewer, _host, client, _server) = pair(EndpointConfig::loopback()).await;
    assert_eq!(client.p2p_upgrade_phase(), P2pUpgradePhase::Unavailable);
    assert!(!client.trigger_p2p_upgrade());
    client.configure_p2p_upgrade(FEAT_OOB_P2P_UPGRADE);
    assert_eq!(
        client.stats().path_kind,
        nndesk_domain::TransportPathKind::DirectLan
    );
    assert!(!client.trigger_p2p_upgrade());
}

/// 前四轮主动拒绝，第五轮人工触发真实直连；回退后必须自动从首轮策略重新开始。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exhaustion_allows_manual_success_and_resets_retry_budget() {
    let mut config = EndpointConfig::loopback();
    config.oob_timing.exercise_loopback_relay = true;
    config.oob_timing.initial_delay = Duration::from_millis(30);
    config.oob_timing.backoff = [Duration::from_millis(30); 3];
    let (_viewer, _host, client, server) = pair(config).await;
    let mut pumps = tokio::task::JoinSet::new();
    let (modes, mut observed) = tokio::sync::mpsc::unbounded_channel();
    for (peer, responder) in [(client.clone(), false), (server.clone(), true)] {
        peer.configure_p2p_upgrade(FEAT_OOB_P2P_UPGRADE);
        let modes = modes.clone();
        pumps.spawn(async move {
            let mut offers = 0;
            while let Ok(Some(msg)) = peer.recv_control().await {
                if responder
                    && let ControlMessage::P2pUpgradeSignal(Signal::Offer {
                        session_nonce,
                        punch_mode,
                        ..
                    }) = &msg
                {
                    offers += 1;
                    modes.send(*punch_mode).unwrap();
                    if offers != 5 {
                        peer.send_control(&ControlMessage::P2pUpgradeSignal(Signal::Abort {
                            session_nonce: *session_nonce,
                            reason: "test".into(),
                        }))
                        .await
                        .unwrap();
                        continue;
                    }
                }
                peer.route_p2p_control(&msg);
            }
        });
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        for _ in 0..4 {
            observed.recv().await.unwrap();
        }
        while client.p2p_upgrade_phase() != P2pUpgradePhase::Exhausted {
            tokio::task::yield_now().await;
        }
        assert!(client.trigger_p2p_upgrade());
        observed.recv().await.unwrap();
        while client.p2p_upgrade_phase() != P2pUpgradePhase::UpgradedDirect {
            tokio::task::yield_now().await;
        }
        assert!(client.close_direct_path());
        assert_eq!(observed.recv().await, Some(PunchMode::ConeDirect));
    })
    .await
    .unwrap();
}
