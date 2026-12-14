//! Windows 系统服务控制面命名管道 IPC 帧编解码、上限防护与本机命名管道回环集成测试。
//!
//! @author kongweiguang

use nndesk_infrastructure::{
    HOST_CONTROL_PIPE_SDDL, HostAssistAuthModeDto, HostServiceAdoptPayload, HostServiceConfigPatch,
    HostServiceRequest, MAX_HOST_CONTROL_IPC_FRAME_BYTES, decode_host_ipc_frame,
    decode_host_secret_b64, encode_host_ipc_frame, encode_host_secret_b64,
};

#[test]
fn host_ipc_frame_roundtrip_and_length_guards() {
    let seed = [0x5Au8; 32];
    let b64 = encode_host_secret_b64(&seed);
    assert_eq!(decode_host_secret_b64(&b64).expect("decode b64"), seed);

    let req = HostServiceRequest::AdoptAndSync(HostServiceAdoptPayload {
        node_seed_b64: b64,
        config: HostServiceConfigPatch {
            device_name: Some("Office-PC".to_owned()),
            assist_auth_mode: Some(HostAssistAuthModeDto::Both),
            allow_file_transfer: Some(true),
            allow_same_account: Some(true),
            resident_virtual_display: Some(nndesk_domain::ResidentDisplayConfig {
                enabled: true,
                count: 2,
                width: 2560,
                height: 1440,
                refresh_hz: 60,
            }),
            ..HostServiceConfigPatch::default()
        },
    });
    let framed = encode_host_ipc_frame(&req).expect("encode request");
    let decoded: HostServiceRequest = decode_host_ipc_frame(&framed).expect("decode request");
    assert_eq!(decoded, req);

    let purge_framed =
        encode_host_ipc_frame(&HostServiceRequest::PurgeAllVirtualDisplays).expect("encode purge");
    let purge_decoded: HostServiceRequest =
        decode_host_ipc_frame(&purge_framed).expect("decode purge");
    assert_eq!(purge_decoded, HostServiceRequest::PurgeAllVirtualDisplays);

    // 0 长度与超 256KiB 长度帧必须 fail-closed 拒绝
    assert!(decode_host_ipc_frame::<HostServiceRequest>(&[0, 0, 0, 0]).is_err());
    let oversized_len = ((MAX_HOST_CONTROL_IPC_FRAME_BYTES + 1) as u32).to_le_bytes();
    assert!(decode_host_ipc_frame::<HostServiceRequest>(&oversized_len).is_err());
    assert!(HOST_CONTROL_PIPE_SDDL.contains("(A;;GA;;;SY)"));
    assert!(HOST_CONTROL_PIPE_SDDL.contains("(A;;GA;;;BA)"));
    assert!(HOST_CONTROL_PIPE_SDDL.contains("(A;;GA;;;IU)"));
}

#[cfg(windows)]
#[tokio::test]
async fn host_control_named_pipe_roundtrip_succeeds_with_self_client_verification() {
    use std::time::Duration;

    use nndesk_domain::{AccessMode, DeviceOs, EndpointIdentity, SessionId};
    use nndesk_infrastructure::{
        HostIncomingControllerDto, HostServiceResponse, HostServiceSnapshot,
        create_host_control_pipe_server, read_host_ipc_frame, send_host_control_request,
        verify_host_control_pipe_client, write_host_ipc_frame,
    };

    let pipe_name = format!(r"\\.\pipe\nndesk-test-host-ctrl-{}", uuid::Uuid::new_v4());
    let server = create_host_control_pipe_server(&pipe_name, true).expect("create server pipe");
    let expected_ep = EndpointIdentity::parse("a".repeat(64)).expect("valid ep");
    let expected_snap = HostServiceSnapshot {
        endpoint_id: expected_ep.clone(),
        direct_addrs: vec!["127.0.0.1:4567".to_owned()],
        relay_url: Some("https://relay.example.com".to_owned()),
        relay_connected: true,
        observed_public_addrs: 1,
        relay_last_error: None,
        host_name: "Test-Host".to_owned(),
        current_pin: "654321".to_owned(),
        allow_incoming: true,
        allow_file_transfer: true,
        identity_adopted: true,
        incoming_controllers: vec![HostIncomingControllerDto {
            session_id: SessionId::new(),
            peer_endpoint: EndpointIdentity::parse("b".repeat(64)).expect("peer ep"),
            client_name: "MacBook".to_owned(),
            client_os: DeviceOs::MacOs,
            access_mode: AccessMode::FullControl,
            same_account: true,
            connected_secs: 12,
        }],
    };
    let snap_for_server = expected_snap.clone();

    let srv_task = tokio::spawn(async move {
        let mut pipe = server;
        pipe.connect().await.expect("accept pipe client");
        verify_host_control_pipe_client(&pipe, true).expect("verify self client");
        let req: HostServiceRequest = read_host_ipc_frame(&mut pipe)
            .await
            .expect("read req")
            .expect("some req");
        assert_eq!(req, HostServiceRequest::GetSnapshot);
        write_host_ipc_frame(&mut pipe, &HostServiceResponse::Snapshot(snap_for_server))
            .await
            .expect("write resp");
    });

    let resp = send_host_control_request(
        &pipe_name,
        &HostServiceRequest::GetSnapshot,
        Duration::from_secs(3),
    )
    .await
    .expect("send request");
    srv_task.await.expect("server join");

    assert_eq!(resp, HostServiceResponse::Snapshot(expected_snap));
}
