//! 桌面端系统服务委派模式（`ServiceHostClient`）、双身份 `{V, H}` 过滤与种子推导一致性的隔离回归测试。
//!
//! @author kongweiguang

use std::time::Duration;

use crossbeam_channel::unbounded;
use nndesk_application::ports::transport::TransportEndpoint;
use nndesk_desktop::service_host_client::ServiceHostClient;
use nndesk_domain::{AccessMode, DeviceOs, EndpointIdentity, SessionId};
use nndesk_infrastructure::{
    HostIncomingControllerDto, HostServiceSnapshot, endpoint_id_from_ed25519_seed,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};

#[tokio::test]
async fn ed25519_seed_derivation_matches_iroh_endpoint_identity_exactly() {
    let seed = [0x3Cu8; 32];
    let derived = endpoint_id_from_ed25519_seed(&seed).expect("derive endpoint id");
    let ep = IrohTransportEndpoint::bind(EndpointConfig::loopback().with_secret_key(seed))
        .await
        .expect("bind loopback endpoint");
    assert_eq!(derived, ep.local_endpoint_id());
    ep.shutdown(std::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("shutdown endpoint");
}

#[tokio::test]
async fn service_host_client_optimistic_disconnect_and_snapshot_accessors() {
    let host_ep = EndpointIdentity::parse("c".repeat(64)).expect("host ep");
    let peer_ep = EndpointIdentity::parse("d".repeat(64)).expect("peer ep");
    let sid = SessionId::new();
    let snap = HostServiceSnapshot {
        endpoint_id: host_ep.clone(),
        direct_addrs: vec!["192.168.1.20:51234".to_owned()],
        relay_url: Some("https://relay.example.com".to_owned()),
        relay_connected: true,
        observed_public_addrs: 1,
        relay_last_error: None,
        host_name: "Office-PC".to_owned(),
        current_pin: "135790".to_owned(),
        allow_incoming: true,
        allow_file_transfer: true,
        identity_adopted: true,
        incoming_controllers: vec![HostIncomingControllerDto {
            session_id: sid,
            peer_endpoint: peer_ep.clone(),
            client_name: "iPad".to_owned(),
            client_os: DeviceOs::MacOs,
            access_mode: AccessMode::FullControl,
            same_account: true,
            connected_secs: 45,
        }],
    };
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        r"\\.\pipe\nndesk-unused-test-pipe".to_owned(),
        tokio::runtime::Handle::current(),
        snap,
        tx,
    );

    assert_eq!(client.endpoint_id(), host_ep);
    assert_eq!(client.temporary_pin(), "135790");
    assert_eq!(
        client.peer_address().direct_addrs,
        vec!["192.168.1.20:51234"]
    );
    assert_eq!(client.incoming_controllers().len(), 1);
    assert_eq!(client.incoming_controllers()[0].peer_endpoint, peer_ep);

    // 0ms 乐观标记踢出后立即从快照中剔除，防止双击重复报错
    assert!(client.mark_session_disconnecting(sid));
    assert!(client.incoming_controllers().is_empty());
    assert!(!client.mark_session_disconnecting(SessionId::new()));
}

#[cfg(windows)]
#[tokio::test]
async fn service_host_client_routes_rotate_pin_update_config_and_clear_cloud_over_named_pipe() {
    use nndesk_infrastructure::{
        HostServiceConfigPatch, HostServiceRequest, HostServiceResponse,
        create_host_control_pipe_server, read_host_ipc_frame, verify_host_control_pipe_client,
        write_host_ipc_frame,
    };

    let pipe_name = format!(r"\\.\pipe\nndesk-test-desktop-svc-{}", uuid::Uuid::new_v4());
    let host_ep = EndpointIdentity::parse("e".repeat(64)).expect("host ep");
    let initial_snap = HostServiceSnapshot {
        endpoint_id: host_ep,
        direct_addrs: Vec::new(),
        relay_url: None,
        relay_connected: false,
        observed_public_addrs: 0,
        relay_last_error: None,
        host_name: "Workstation".to_owned(),
        current_pin: "111111".to_owned(),
        allow_incoming: true,
        allow_file_transfer: true,
        identity_adopted: true,
        incoming_controllers: Vec::new(),
    };

    let pipe_for_srv = pipe_name.clone();
    let srv = tokio::spawn(async move {
        let mut received = Vec::new();
        for expected_idx in 0..4 {
            let mut server = create_host_control_pipe_server(&pipe_for_srv, expected_idx == 0)
                .expect("create pipe");
            server.connect().await.expect("connect");
            verify_host_control_pipe_client(&server, true).expect("verify client");
            let req: HostServiceRequest = read_host_ipc_frame(&mut server)
                .await
                .expect("read req")
                .expect("some req");
            let resp = match &req {
                HostServiceRequest::RotatePin => HostServiceResponse::PinRotated {
                    pin: "998877".to_owned(),
                },
                HostServiceRequest::UpdateConfig(_)
                | HostServiceRequest::ClearCloudSession
                | HostServiceRequest::PurgeAllVirtualDisplays => HostServiceResponse::Ok,
                other => panic!("unexpected req #{expected_idx}: {other:?}"),
            };
            received.push(req);
            write_host_ipc_frame(&mut server, &resp)
                .await
                .expect("write resp");
        }
        received
    });

    tokio::time::sleep(Duration::from_millis(60)).await;
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name,
        tokio::runtime::Handle::current(),
        initial_snap,
        tx,
    );

    let rotated = client.rotate_pin().await.expect("rotate pin");
    assert_eq!(rotated, "998877");
    assert_eq!(client.temporary_pin(), "998877");

    client
        .update_config(HostServiceConfigPatch {
            device_name: Some("Renamed-PC".to_owned()),
            ..HostServiceConfigPatch::default()
        })
        .await
        .expect("update config");

    client
        .clear_cloud_session()
        .await
        .expect("clear cloud session");

    client
        .purge_all_virtual_displays()
        .await
        .expect("purge all virtual displays");

    let recorded = srv.await.expect("join server");
    assert!(matches!(recorded[0], HostServiceRequest::RotatePin));
    assert!(matches!(recorded[1], HostServiceRequest::UpdateConfig(_)));
    assert!(matches!(recorded[2], HostServiceRequest::ClearCloudSession));
    assert!(matches!(
        recorded[3],
        HostServiceRequest::PurgeAllVirtualDisplays
    ));
}

#[test]
fn host_service_state_maps_cleanly_to_ui_snapshot() {
    use nndesk_desktop::ui_bridge::map_host_service_state_to_snapshot;
    use nndesk_infrastructure::HostServiceRuntimeState;

    let unsupported =
        map_host_service_state_to_snapshot(HostServiceRuntimeState::Unsupported, false);
    assert!(!unsupported.supported);
    assert!(!unsupported.installed);
    assert!(!unsupported.running);

    let not_installed =
        map_host_service_state_to_snapshot(HostServiceRuntimeState::NotInstalled, false);
    assert!(not_installed.supported);
    assert!(!not_installed.installed);
    assert!(!not_installed.running);

    let stopped = map_host_service_state_to_snapshot(HostServiceRuntimeState::Stopped, false);
    assert!(stopped.supported);
    assert!(stopped.installed);
    assert!(!stopped.running);

    let running = map_host_service_state_to_snapshot(HostServiceRuntimeState::Running, true);
    assert!(running.supported);
    assert!(running.installed);
    assert!(running.running);
    assert!(running.delegated_active);
}
