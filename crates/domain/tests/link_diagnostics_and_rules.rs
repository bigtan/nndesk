//! 白话链路诊断 8 分支归因决策树、RTT 一阶差分抖动、代理直连规则与双角色 AI 提示词外置单元测试。
//!
//! @author kongweiguang

use nndesk_domain::{
    AiPromptRole, DOMESTIC_STUN_HOSTS, DiagHealthLevel, LinkDiagReport, LinkPathMode,
    LinkQualityVerdict, LinkRootCause, NNDESK_DIRECT_PROCESS_NAMES, NatTopologyKind,
    PeerNetEnvSnapshot, ProxyRuleFlavor, TelemetrySnapshot, build_ai_troubleshoot_prompt,
    build_fake_ip_filter, build_proxy_direct_rules, collect_direct_targets, compute_rtt_stats,
    diagnose_link, evaluate_link_quality, throughput_mbps,
};

fn base_relay_report() -> LinkDiagReport {
    LinkDiagReport {
        path_mode: LinkPathMode::Relay,
        rtt_avg_ms: 46,
        rtt_min_ms: 38,
        rtt_max_ms: 62,
        jitter_ms: 6,
        uplink_mbps: 12.5,
        downlink_mbps: 18.0,
        loss_percent: 0.0,
        local_env: PeerNetEnvSnapshot {
            nat_kind: NatTopologyKind::Cone,
            has_global_ipv6: false,
            tun_interface: None,
            proxy_detected: false,
            hw_encode: false,
            capture_backend: String::new(),
            missing_permissions: Vec::new(),
        },
        remote_env: PeerNetEnvSnapshot {
            nat_kind: NatTopologyKind::Cone,
            has_global_ipv6: false,
            tun_interface: None,
            proxy_detected: false,
            hw_encode: true,
            capture_backend: "DXGI".to_owned(),
            missing_permissions: Vec::new(),
        },
        same_lan_mdns_missed: false,
    }
}

#[test]
fn rtt_stats_computes_first_difference_jitter_and_throughput_guards_zero_elapsed() {
    assert_eq!(compute_rtt_stats(&[]).avg_ms, 0);
    let single = compute_rtt_stats(&[18]);
    assert_eq!(single.avg_ms, 18);
    assert_eq!(single.min_ms, 18);
    assert_eq!(single.max_ms, 18);
    assert_eq!(single.jitter_ms, 0);

    // 样本 [10, 20, 14, 26]：均值 70/4 = 18（四舍五入），一阶差分 [10, 6, 12] 均值 28/3 = 9
    let stats = compute_rtt_stats(&[10, 20, 14, 26]);
    assert_eq!(stats.avg_ms, 18);
    assert_eq!(stats.min_ms, 10);
    assert_eq!(stats.max_ms, 26);
    assert_eq!(stats.jitter_ms, 9);

    assert_eq!(throughput_mbps(524_288, 0), 0.0);
    let mbps = throughput_mbps(500_000, 100_000);
    assert!((mbps - 40.0).abs() < 0.01);
}

#[test]
fn decision_tree_evaluates_all_eight_priority_branches_in_strict_order() {
    // 0. 直连健康态（且若本机存在 TUN 仍附带温和提示但不误判为中继故障）
    let mut direct = base_relay_report();
    direct.path_mode = LinkPathMode::DirectIpv6;
    direct.local_env.tun_interface = Some("Mihomo".to_owned());
    let diag_direct = diagnose_link(&direct);
    assert_eq!(diag_direct.cause, LinkRootCause::DirectHealthy);
    assert_eq!(diag_direct.level, DiagHealthLevel::Good);
    assert!(diag_direct.detail.contains("Mihomo"));

    // ① 最高优先级：同局域网 mDNS 可见却未走内网直连（压制后续所有 TUN / IPv6 / NAT 条件）
    let mut b1 = base_relay_report();
    b1.same_lan_mdns_missed = true;
    b1.local_env.tun_interface = Some("Clash".to_owned());
    b1.local_env.has_global_ipv6 = true;
    b1.remote_env.has_global_ipv6 = true;
    let d1 = diagnose_link(&b1);
    assert_eq!(d1.cause, LinkRootCause::SameLanMissed);
    assert_eq!(d1.level, DiagHealthLevel::Critical);

    // ② 本机 TUN 虚拟网卡劫持（优先于对端 TUN 与双端 IPv6）
    let mut b2 = base_relay_report();
    b2.local_env.tun_interface = Some("Mihomo-TUN".to_owned());
    b2.remote_env.tun_interface = Some("utun8".to_owned());
    b2.local_env.has_global_ipv6 = true;
    b2.remote_env.has_global_ipv6 = true;
    let d2 = diagnose_link(&b2);
    assert_eq!(d2.cause, LinkRootCause::LocalTunHijack);
    assert!(d2.detail.contains("Mihomo-TUN"));

    // ③ 对端 TUN 虚拟网卡劫持
    let mut b3 = base_relay_report();
    b3.remote_env.tun_interface = Some("utun8".to_owned());
    let d3 = diagnose_link(&b3);
    assert_eq!(d3.cause, LinkRootCause::RemoteTunHijack);
    assert!(d3.detail.contains("utun8"));

    // ④ 双端公网 IPv6 被光猫/路由器 SPI 防火墙拦截
    let mut b4 = base_relay_report();
    b4.local_env.has_global_ipv6 = true;
    b4.remote_env.has_global_ipv6 = true;
    b4.local_env.nat_kind = NatTopologyKind::Symmetric;
    let d4 = diagnose_link(&b4);
    assert_eq!(d4.cause, LinkRootCause::Ipv6FirewallBlocked);

    // ⑤ 企业网/校园网封禁 UDP
    let mut b5 = base_relay_report();
    b5.remote_env.nat_kind = NatTopologyKind::UdpBlocked;
    let d5 = diagnose_link(&b5);
    assert_eq!(d5.cause, LinkRootCause::UdpBlocked);

    // ⑥ 双端对称 NAT4
    let mut b6 = base_relay_report();
    b6.local_env.nat_kind = NatTopologyKind::Symmetric;
    b6.remote_env.nat_kind = NatTopologyKind::Symmetric;
    let d6 = diagnose_link(&b6);
    assert_eq!(d6.cause, LinkRootCause::BothSymmetricNat);

    // ⑦ 单端对称 NAT4（分别验证本机与对端）
    let mut b7_local = base_relay_report();
    b7_local.local_env.nat_kind = NatTopologyKind::Symmetric;
    let d7_local = diagnose_link(&b7_local);
    assert_eq!(d7_local.cause, LinkRootCause::SingleSymmetricNat);
    assert!(d7_local.headline.contains("本机"));

    let mut b7_remote = base_relay_report();
    b7_remote.remote_env.nat_kind = NatTopologyKind::Symmetric;
    let d7_remote = diagnose_link(&b7_remote);
    assert_eq!(d7_remote.cause, LinkRootCause::SingleSymmetricNat);
    assert!(d7_remote.headline.contains("被控端"));

    // ⑧ 缺公网 IPv6 + 运营商 CGNAT（附系统代理绕行提示）
    let mut b8 = base_relay_report();
    b8.local_env.proxy_detected = true;
    let d8 = diagnose_link(&b8);
    assert_eq!(d8.cause, LinkRootCause::CgnatWithoutIpv6);
    assert!(d8.detail.contains("系统代理"));
}

#[test]
fn link_quality_verdict_prioritizes_jitter_loss_then_latency_then_bandwidth() {
    let mut good = base_relay_report();
    assert_eq!(evaluate_link_quality(&good), LinkQualityVerdict::Good);

    good.downlink_mbps = 1.8;
    assert_eq!(
        evaluate_link_quality(&good),
        LinkQualityVerdict::LowBandwidth
    );

    good.rtt_avg_ms = 140;
    assert_eq!(
        evaluate_link_quality(&good),
        LinkQualityVerdict::HighLatency
    );

    good.jitter_ms = 50;
    assert_eq!(
        evaluate_link_quality(&good),
        LinkQualityVerdict::SevereJitterOrLoss
    );
}

#[test]
fn proxy_rule_and_ai_prompt_generators_cover_all_flavors_and_sanitize_inputs() {
    let endpoints = vec![
        "https://Relay.NNDesk.Example:8443/relay, 203.0.113.42:7842".to_owned(),
        "https://[2001:db8::88]:443/api; 198.51.100.0/24".to_owned(),
        "bad\"host\ninjection".to_owned(),
    ];
    let targets = collect_direct_targets(&endpoints);
    assert!(targets.domains.contains(&"relay.nndesk.example".to_owned()));
    for stun in DOMESTIC_STUN_HOSTS {
        assert!(targets.domains.contains(&(*stun).to_owned()));
    }
    assert_eq!(
        targets.ipv4_cidrs,
        vec!["203.0.113.42/32".to_owned(), "198.51.100.0/24".to_owned()]
    );
    assert_eq!(targets.ipv6_cidrs, vec!["2001:db8::88/128".to_owned()]);
    assert!(!targets.domains.iter().any(|d| d.contains('"')));

    let clash = build_proxy_direct_rules(ProxyRuleFlavor::ClashMihomo, &endpoints);
    for proc_name in NNDESK_DIRECT_PROCESS_NAMES {
        assert!(clash.contains(&format!("PROCESS-NAME,{proc_name},DIRECT")));
    }
    assert!(clash.contains("DOMAIN,relay.nndesk.example,DIRECT"));
    assert!(clash.contains("IP-CIDR,203.0.113.42/32,DIRECT,no-resolve"));
    assert!(clash.contains("IP-CIDR6,2001:db8::88/128,DIRECT,no-resolve"));
    assert!(clash.contains("fake-ip-filter:"));
    assert!(build_fake_ip_filter(&endpoints).contains("'stun.qq.com'"));

    let surge = build_proxy_direct_rules(ProxyRuleFlavor::Surge, &endpoints);
    assert!(surge.contains("[Rule]"));
    assert!(surge.contains("always-real-ip = "));

    let sing_box = build_proxy_direct_rules(ProxyRuleFlavor::SingBox, &endpoints);
    assert!(sing_box.contains("\"outbound\": \"direct\""));
    assert!(sing_box.contains("\"ip_cidr\":"));

    let mut report = base_relay_report();
    report.local_env.tun_interface = Some("Clash".to_owned());
    let diag = diagnose_link(&report);
    let agent_prompt = build_ai_troubleshoot_prompt(
        AiPromptRole::Agent,
        &report,
        &diag,
        &endpoints,
        "Windows 11",
    );
    assert!(agent_prompt.contains("nndesk-bak"));
    assert!(agent_prompt.contains("fake-ip-filter"));
    assert!(agent_prompt.contains("回滚"));

    let chat_prompt =
        build_ai_troubleshoot_prompt(AiPromptRole::Chat, &report, &diag, &endpoints, "macOS 15");
    assert!(chat_prompt.contains("一步步指导"));
    assert!(chat_prompt.contains("每次只给我一个步骤"));
}

#[test]
fn telemetry_snapshot_new_fields_default_cleanly() {
    let snap = TelemetrySnapshot::default();
    assert_eq!(snap.tx_bitrate_kbps, 0);
    assert_eq!(snap.jitter_ms, 0);
    assert_eq!(snap.host_hw_encode, None);
    assert_eq!(snap.capture_backend, None);
}
