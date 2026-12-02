//! Relay 策略校验、热更新身份一致性、IP 路径分类与 mDNS/分享票据辅助测试。
//!
//! @author kongweiguang

use std::{
    net::IpAddr,
    str::FromStr,
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::ports::transport::{DiscoveredLanPeer, LanDiscovery, TransportEndpoint};
use nndesk_domain::{DeviceOs, EndpointIdentity, TransportPathKind};
use nndesk_transport::{
    CustomRelayHint, EndpointConfig, IrohTransportEndpoint, LanDiscoveryConfig, MdnsLanDiscovery,
    RelayPolicy, ValidatedRelayMode, build_share_ticket, classify_ip_path_kind,
    decode_mdns_user_data, encode_mdns_user_data, parse_share_ticket,
    peer_address_to_endpoint_addr, validate_relay_policy,
};

/// 验证三态 `RelayPolicy` 的解析、去重与非法配置拦截规则。
#[test]
fn relay_policy_validation_rejects_invalid_and_deduplicates_custom_urls()
-> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        validate_relay_policy(&RelayPolicy::DefaultN0)?,
        ValidatedRelayMode::DefaultN0
    );
    assert_eq!(
        validate_relay_policy(&RelayPolicy::Disabled)?,
        ValidatedRelayMode::Disabled
    );

    // 空自定义列表应被拒绝。
    assert!(validate_relay_policy(&RelayPolicy::Custom(Vec::new())).is_err());
    assert!(validate_relay_policy(&RelayPolicy::Custom(vec!["   ".to_owned()])).is_err());

    // 非 http(s) 协议或畸形 URL 应被拒绝。
    assert!(
        validate_relay_policy(&RelayPolicy::Custom(vec![
            "ftp://relay.example.com".to_owned()
        ]))
        .is_err()
    );
    assert!(
        validate_relay_policy(&RelayPolicy::Custom(vec!["not-a-valid-url".to_owned()])).is_err()
    );

    // 支持逗号/换行分隔与自动去重。
    let validated = validate_relay_policy(&RelayPolicy::Custom(vec![
        "https://relay-a.example.com, https://relay-b.example.com".to_owned(),
        "https://relay-a.example.com".to_owned(),
    ]))?;
    match validated {
        ValidatedRelayMode::Custom(urls) => assert_eq!(urls.len(), 2),
        other => return Err(format!("期望 ValidatedRelayMode::Custom，实际 {other:?}").into()),
    }
    Ok(())
}

/// 验证热更新 `RelayPolicy` 保持 `local_endpoint_id()` 严格不变，且非法策略拒绝不破坏当前端点。
#[tokio::test]
async fn apply_relay_policy_preserves_identity_and_rejects_invalid_atomically()
-> Result<(), Box<dyn std::error::Error>> {
    let ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let initial_id = ep.local_endpoint_id();
    assert_eq!(ep.relay_policy(), RelayPolicy::Disabled);

    // 尝试应用非法策略必须失败，且当前端点策略与可用状态保持完好。
    let bad = ep
        .apply_relay_policy(RelayPolicy::Custom(vec!["ws://bad.invalid".to_owned()]))
        .await;
    assert!(bad.is_err());
    assert_eq!(ep.relay_policy(), RelayPolicy::Disabled);
    assert_eq!(ep.local_endpoint_id(), initial_id);

    // 切换到合法自定义中继（online_timeout=0 不等待离线不可达中继握手），身份必须严格不变。
    let custom_policy = RelayPolicy::Custom(vec!["https://relay.private.internal".to_owned()]);
    ep.apply_relay_policy(custom_policy.clone()).await?;
    assert_eq!(ep.relay_policy(), custom_policy);
    assert_eq!(ep.local_endpoint_id(), initial_id);

    // 切回禁用中继，再次核对身份稳定与零 N0 依赖。
    ep.apply_relay_policy(RelayPolicy::Disabled).await?;
    assert_eq!(ep.relay_policy(), RelayPolicy::Disabled);
    assert_eq!(ep.local_endpoint_id(), initial_id);

    // 应用带自定义 QAD 端口与额外证书提示的策略，验证提示生效、身份不变且切出 Custom 自动清空提示。
    let hinted = CustomRelayHint {
        quic_port: Some(17_842),
        extra_root_certs_der: Vec::new(),
    };
    ep.apply_relay_policy_with_hint(custom_policy.clone(), hinted.clone())
        .await?;
    assert_eq!(ep.relay_policy(), custom_policy);
    assert_eq!(ep.custom_relay_hint(), hinted);
    assert_eq!(ep.local_endpoint_id(), initial_id);

    ep.apply_relay_policy(RelayPolicy::Disabled).await?;
    assert_eq!(ep.custom_relay_hint(), CustomRelayHint::default());
    assert_eq!(ep.local_endpoint_id(), initial_id);

    ep.shutdown(Instant::now() + Duration::from_secs(5)).await?;
    Ok(())
}

/// 验证 IP 路径分类准确区分局域网/环回/私有地址与公网直连地址。
#[test]
fn ip_path_classification_distinguishes_lan_and_wan() -> Result<(), Box<dyn std::error::Error>> {
    for lan_ip in [
        "127.0.0.1",
        "10.0.0.8",
        "172.16.12.4",
        "192.168.1.99",
        "169.254.1.2",
        "100.64.0.10",
        "::1",
        "fd12:3456:789a::1",
        "fe80::1",
    ] {
        let parsed = IpAddr::from_str(lan_ip)?;
        assert_eq!(
            classify_ip_path_kind(parsed),
            TransportPathKind::DirectLan,
            "{lan_ip} 应归类为 DirectLan"
        );
    }

    for wan_ip in ["8.8.8.8", "1.1.1.1", "203.0.113.5", "2606:4700:4700::1111"] {
        let parsed = IpAddr::from_str(wan_ip)?;
        assert_eq!(
            classify_ip_path_kind(parsed),
            TransportPathKind::DirectWan,
            "{wan_ip} 应归类为 DirectWan"
        );
    }
    Ok(())
}

/// 验证 `nnd1:` 分享票据构建/解析、`Disabled` 下剔除中继 URL、以及 mDNS `UserData` 编解码与过期过滤。
#[tokio::test]
async fn share_ticket_and_mdns_expiry_filtering_work_correctly()
-> Result<(), Box<dyn std::error::Error>> {
    let ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let mut local_addr = ep.local_peer_address()?;
    local_addr.relay_url = Some("https://relay.example.com".to_owned());

    // 禁用中继转换时不应注入 RelayUrl。
    let no_relay = peer_address_to_endpoint_addr(&local_addr, false)?;
    assert!(no_relay.relay_urls().next().is_none());
    let with_relay = peer_address_to_endpoint_addr(&local_addr, true)?;
    assert!(with_relay.relay_urls().next().is_some());

    // `nnd1:` 分享票据完整往返与裸 EndpointId 兼容解析。
    let ticket_str = build_share_ticket(
        local_addr.clone(),
        Some("开发主力机".to_owned()),
        Some(DeviceOs::Windows),
    )?;
    let decoded = parse_share_ticket(&ticket_str)?;
    assert_eq!(decoded.address, local_addr);
    assert_eq!(decoded.device_name.as_deref(), Some("开发主力机"));
    assert_eq!(decoded.os, Some(DeviceOs::Windows));

    let bare_decoded = parse_share_ticket(ep.local_endpoint_id().as_str())?;
    assert_eq!(bare_decoded.address.endpoint_id, ep.local_endpoint_id());
    assert!(parse_share_ticket("nnd1:%%%invalid-base64%%%").is_err());

    // mDNS UserData 编码与超长中文设备名按 UTF-8 边界安全截断。
    let long_chinese_name = "超长中文工作站名称".repeat(30);
    let user_data = encode_mdns_user_data(&long_chinese_name, DeviceOs::Linux)?;
    let (decoded_name, decoded_os) =
        decode_mdns_user_data(user_data.as_ref()).ok_or("应成功解码 mDNS UserData")?;
    assert_eq!(decoded_os, DeviceOs::Linux);
    assert!(!decoded_name.is_empty());
    assert!(long_chinese_name.starts_with(&decoded_name));

    // mDNS 过期节点自动清理与防自环过滤。
    let discovery = MdnsLanDiscovery::in_memory(
        ep.local_endpoint_id(),
        LanDiscoveryConfig {
            peer_ttl: Duration::from_secs(10),
            ..LanDiscoveryConfig::default()
        },
    );
    let t0 = Instant::now();
    // 本机自身应被自动过滤。
    discovery.record_peer_at(
        DiscoveredLanPeer {
            endpoint_id: ep.local_endpoint_id(),
            device_name: "Self".to_owned(),
            os: DeviceOs::Windows,
            addresses: vec!["127.0.0.1:9999".to_owned()],
            discovered_at: Utc::now(),
        },
        t0,
    );
    assert!(discovery.discovered_peers_at(t0).is_empty());

    let peer_a_id = EndpointIdentity::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")?;
    let peer_b_id = EndpointIdentity::parse("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")?;
    discovery.record_peer_at(
        DiscoveredLanPeer {
            endpoint_id: peer_a_id.clone(),
            device_name: "Alpha-Host".to_owned(),
            os: DeviceOs::Windows,
            addresses: vec!["192.168.1.10:12345".to_owned()],
            discovered_at: Utc::now(),
        },
        t0,
    );
    discovery.record_peer_at(
        DiscoveredLanPeer {
            endpoint_id: peer_b_id.clone(),
            device_name: "Beta-Host".to_owned(),
            os: DeviceOs::MacOs,
            addresses: vec!["192.168.1.20:12345".to_owned()],
            discovered_at: Utc::now(),
        },
        t0 + Duration::from_secs(6),
    );

    // t0 + 12s 时：peer_a 已超过 10s TTL 被过滤，peer_b 仍存活。
    let active = discovery.discovered_peers_at(t0 + Duration::from_secs(12));
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].endpoint_id, peer_b_id);

    // 确认 `LanDiscovery` trait 方法在纯内存模式下亦可无错调用。
    discovery
        .start_advertising("My-PC", DeviceOs::Windows)
        .await?;
    let _ = discovery.discovered_peers().await?;
    discovery.stop_advertising().await?;

    ep.shutdown(Instant::now() + Duration::from_secs(5)).await?;
    Ok(())
}
