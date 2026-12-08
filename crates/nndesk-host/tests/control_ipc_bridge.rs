//! 无头系统服务被控端控制面命名管道桥接端到端集成测试：
//! 验证 `GetSnapshot`、`RotatePin`、`UpdateConfig` 与首次 `AdoptAndSync` 触发重启及种子持久化闭环。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::{AssistAuthMode, ShutdownDeadline};
use nndesk_host::{
    HeadlessHostConfig, HeadlessHostRuntime,
    control_ipc::{IDENTITY_ADOPTED_MARKER_FILENAME, execute_control_request},
};
use nndesk_infrastructure::{
    DataDirLayout, HostAssistAuthModeDto, HostServiceAdoptPayload, HostServiceConfigPatch,
    HostServiceRequest, HostServiceResponse, LocalSealedKeyFileProvider, encode_host_secret_b64,
};
use tempfile::tempdir;

#[tokio::test]
async fn control_ipc_handles_snapshot_rotate_pin_update_config_and_adopt_restart() {
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut cfg = HeadlessHostConfig::production(layout.clone(), true);
    cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg.displays_override = Some(Vec::new());

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start headless host");
    let orig_ep = host.local_endpoint_id();

    let (resp, restart) = execute_control_request(&host, HostServiceRequest::GetSnapshot).await;
    assert!(!restart);
    let snap = match resp {
        HostServiceResponse::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    assert_eq!(snap.endpoint_id, orig_ep);
    assert!(!snap.identity_adopted);
    assert_eq!(snap.current_pin.len(), 6);

    let (pin_resp, restart) = execute_control_request(&host, HostServiceRequest::RotatePin).await;
    assert!(!restart);
    let rotated_pin = match pin_resp {
        HostServiceResponse::PinRotated { pin } => pin,
        other => panic!("expected PinRotated, got {other:?}"),
    };
    assert_eq!(rotated_pin.len(), 6);

    let (upd_resp, restart) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            device_name: Some("Adopted-Workstation".to_owned()),
            assist_auth_mode: Some(HostAssistAuthModeDto::Both),
            allow_file_transfer: Some(false),
            unattended_secret_b64: Some(Some(encode_host_secret_b64(b"secret-pass-999"))),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert!(!restart);
    assert_eq!(upd_resp, HostServiceResponse::Ok);
    assert_eq!(host.assist_auth_mode(), AssistAuthMode::Both);

    let (snap2, _) = execute_control_request(&host, HostServiceRequest::GetSnapshot).await;
    let snap2 = match snap2 {
        HostServiceResponse::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    assert_eq!(snap2.host_name, "Adopted-Workstation");
    assert!(!snap2.allow_file_transfer);
    assert_eq!(snap2.current_pin, rotated_pin);

    // 首次身份移交新 32 字节种子 -> 写入 Vault + 标记文件并请求 Worker 优雅重启
    let adopted_seed = [0x42u8; 32];
    let (adopt_resp, should_restart) = execute_control_request(
        &host,
        HostServiceRequest::AdoptAndSync(HostServiceAdoptPayload {
            node_seed_b64: encode_host_secret_b64(&adopted_seed),
            config: HostServiceConfigPatch {
                device_name: Some("Adopted-Final".to_owned()),
                ..HostServiceConfigPatch::default()
            },
        }),
    )
    .await;
    assert_eq!(adopt_resp, HostServiceResponse::AdoptedRestarting);
    assert!(should_restart);
    assert!(dir.path().join(IDENTITY_ADOPTED_MARKER_FILENAME).is_file());
    let stored = host
        .identity_store()
        .load_seed()
        .await
        .expect("load adopted seed")
        .expect("seed present");
    assert_eq!(*stored, adopted_seed);

    // 幂等重复 AdoptAndSync 同一把种子不再触发重启
    let (adopt_again, should_restart_again) = execute_control_request(
        &host,
        HostServiceRequest::AdoptAndSync(HostServiceAdoptPayload {
            node_seed_b64: encode_host_secret_b64(&adopted_seed),
            config: HostServiceConfigPatch::default(),
        }),
    )
    .await;
    assert!(!should_restart_again);
    assert!(matches!(adopt_again, HostServiceResponse::Snapshot(_)));

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}

#[cfg(windows)]
#[tokio::test]
async fn control_ipc_named_pipe_end_to_end_triggers_restart_cancel() {
    use nndesk_host::control_ipc::run_host_control_pipe_server;
    use nndesk_infrastructure::send_host_control_request;
    use tokio_util::sync::CancellationToken;

    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut cfg = HeadlessHostConfig::production(layout.clone(), true);
    cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg.displays_override = Some(Vec::new());

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start host");

    let pipe_name = format!(r"\\.\pipe\nndesk-test-ctrl-srv-{}", uuid::Uuid::new_v4());
    let restart_trigger = CancellationToken::new();
    let cancel = CancellationToken::new();

    let srv_handle = tokio::spawn({
        let pipe = pipe_name.clone();
        let h = Arc::clone(&host);
        let rt_trig = restart_trigger.clone();
        let c = cancel.clone();
        async move { run_host_control_pipe_server(&pipe, h, rt_trig, true, c).await }
    });

    tokio::time::sleep(Duration::from_millis(80)).await;
    let resp = send_host_control_request(
        &pipe_name,
        &HostServiceRequest::GetSnapshot,
        Duration::from_secs(3),
    )
    .await
    .expect("ipc get snapshot");
    assert!(matches!(resp, HostServiceResponse::Snapshot(_)));

    let adopt_resp = send_host_control_request(
        &pipe_name,
        &HostServiceRequest::AdoptAndSync(HostServiceAdoptPayload {
            node_seed_b64: encode_host_secret_b64(&[0x77u8; 32]),
            config: HostServiceConfigPatch::default(),
        }),
        Duration::from_secs(3),
    )
    .await
    .expect("ipc adopt");
    assert_eq!(adopt_resp, HostServiceResponse::AdoptedRestarting);

    tokio::time::timeout(Duration::from_secs(2), restart_trigger.cancelled())
        .await
        .expect("restart_trigger should fire after AdoptedRestarting");

    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), srv_handle).await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}
