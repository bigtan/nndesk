//! UU 远程对齐专项测试（一）：`settings.toml` 占位名启动自迁移与同物理网卡单播 IP 历史幽灵本机自动清理。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    net::IpAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    ShutdownDeadline,
    ports::{
        storage::{AppSettings, DeviceRepository, SettingsStore},
        transport::RelayPolicy,
    },
};
use nndesk_desktop::{
    device_hygiene::{extract_local_physical_unicast_ips, is_ghost_local_device},
    runtime::DesktopRuntime,
    shared_peer::{current_device_os, detect_os_hostname},
};
use nndesk_domain::{Device, EndpointIdentity};
use nndesk_infrastructure::{DataDirLayout, TomlSettingsStore};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_toml_placeholder_migrates_on_startup_when_revision_positive() {
    let Some(expected_host) = detect_os_hostname() else {
        return;
    };
    let tmp = tempfile::tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(tmp.path()).expect("layout");
    let store = TomlSettingsStore::from_layout(&layout);

    let legacy = AppSettings {
        device_name: "NNDesk-Host".to_owned(),
        ..AppSettings::default()
    };
    let saved_legacy = store
        .save_if_revision_matches(&legacy, 0)
        .await
        .expect("persist legacy NNDesk-Host");
    assert_eq!(saved_legacy.revision, 1);
    assert_eq!(saved_legacy.device_name, "NNDesk-Host");

    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout.clone(), true)
        .await
        .expect("start desktop runtime");
    assert_eq!(rt.cached_settings().device_name, expected_host);
    assert_eq!(rt.cached_settings().revision, 2);

    let on_disk = store.load().await.expect("reload settings.toml");
    assert_eq!(
        on_disk.device_name, expected_host,
        "启动后应自动将磁盘中的 NNDesk-Host 原地迁移为真实计算机名"
    );
    assert_eq!(on_disk.revision, 2);

    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3)))
        .await
        .expect("shutdown runtime");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ghost_old_key_self_device_with_same_physical_unicast_ip_is_purged_from_cache_and_sqlite() {
    let raw_addrs = vec![
        "127.0.0.1:51066".to_owned(),
        "169.254.12.34:51066".to_owned(),
        "172.18.0.1:51066".to_owned(),
        "192.168.56.1:51066".to_owned(),
        "192.168.122.1:51066".to_owned(),
        "198.18.0.2:51066".to_owned(),
        "192.168.31.88:51066".to_owned(),
    ];
    let extracted = extract_local_physical_unicast_ips(&raw_addrs);
    let expected: HashSet<IpAddr> = ["192.168.31.88".parse().expect("ip")].into_iter().collect();
    assert_eq!(
        extracted, expected,
        "应精确剔除环回、链路本地、TUN 段与 .1 虚拟网关，仅保留真实主机单播 IP"
    );

    let local_id =
        EndpointIdentity::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .expect("local_id");
    let ghost_ep =
        EndpointIdentity::parse("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            .expect("ghost_ep");
    let real_peer_ep =
        EndpointIdentity::parse("cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc")
            .expect("real_peer_ep");

    let mut ghost_dev = Device::new(
        "NNDesk-Host",
        ghost_ep.clone(),
        current_device_os(),
        Utc::now(),
    )
    .expect("ghost dev");
    ghost_dev.lan_addresses = vec!["192.168.31.88:60123".to_owned()];
    assert!(is_ghost_local_device(
        &ghost_dev,
        &local_id,
        current_device_os(),
        "KONG-WORKSTATION",
        &extracted
    ));

    let mut real_peer = Device::new(
        "同事的设计机",
        real_peer_ep.clone(),
        current_device_os(),
        Utc::now(),
    )
    .expect("real peer");
    real_peer.lan_addresses = vec!["192.168.31.88:60999".to_owned()];
    assert!(
        !is_ghost_local_device(
            &real_peer,
            &local_id,
            current_device_os(),
            "KONG-WORKSTATION",
            &extracted
        ),
        "名称不匹配的真实自定义同网设备严禁误判为本机幽灵记录"
    );

    let tmp = tempfile::tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(tmp.path()).expect("layout");
    let store = TomlSettingsStore::from_layout(&layout);
    let offline_cfg = AppSettings {
        relay_policy: RelayPolicy::Disabled,
        enable_lan_discovery: false,
        ..AppSettings::default()
    };
    store
        .save_if_revision_matches(&offline_cfg, 0)
        .await
        .expect("save offline settings");

    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout, false)
        .await
        .expect("start non-loopback offline runtime");
    let runtime_ips = extract_local_physical_unicast_ips(
        &rt.endpoint
            .local_peer_address()
            .expect("local peer addr")
            .direct_addrs,
    );
    if let Some(&host_ip) = runtime_ips.iter().next() {
        let mut sqlite_ghost =
            Device::new("NNDesk-Host", ghost_ep, current_device_os(), Utc::now())
                .expect("sqlite ghost");
        sqlite_ghost.lan_addresses = vec![format!("{host_ip}:55111")];
        let ghost_id = sqlite_ghost.id;
        rt.device_repo
            .save_device(&sqlite_ghost)
            .await
            .expect("save ghost to sqlite");

        let mut valid_remote = Device::new(
            "客厅主机",
            real_peer_ep.clone(),
            current_device_os(),
            Utc::now(),
        )
        .expect("valid remote");
        valid_remote.lan_addresses = vec!["10.99.88.77:51066".to_owned()];
        rt.device_repo
            .save_device(&valid_remote)
            .await
            .expect("save valid remote");

        let bridge = rt.ui_bridge();
        let visible = tokio::task::spawn_blocking({
            let b = Arc::clone(&bridge);
            move || b.devices()
        })
        .await
        .expect("list devices");
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].endpoint_id, real_peer_ep);

        let wait_until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < wait_until {
            if rt
                .device_repo
                .get_device(ghost_id)
                .await
                .expect("query ghost")
                .is_none()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(
            rt.device_repo
                .get_device(ghost_id)
                .await
                .expect("verify ghost deleted")
                .is_none(),
            "历史幽灵本机记录应自动从 SQLite 中彻底删除"
        );
    }

    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3)))
        .await
        .expect("shutdown non-loopback runtime");
}
