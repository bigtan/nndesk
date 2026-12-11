//! 验证分流出口、顺序映射、Windows 单目标 ICMP 错误和周期通告的安全边界。
//!
//! @author kongweiguang

use nndesk_transport::{
    StunNatTopology, StunServerObservation, StunTopologyProbe, classify_stun_topology,
    external_addr_maintainer::run_external_addr_maintainer, probe_stun_on_socket,
    probe_stun_on_socket_with_extra,
};
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, watch},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

/// 为每个观测使用独立服务端，避免同源去重掩盖出口分歧。
fn classify(ports: &[u16], outlier: bool) -> StunTopologyProbe {
    let mut samples: Vec<_> = ports
        .iter()
        .enumerate()
        .map(|(index, port)| StunServerObservation {
            server_ip: Ipv4Addr::new(127, 0, 0, 1 + index as u8).into(),
            mapped_addr: SocketAddr::from(([61, 183, 115, 203], *port)),
        })
        .collect();
    if outlier {
        samples.push(StunServerObservation {
            server_ip: Ipv4Addr::new(1, 1, 1, 1).into(),
            mapped_addr: "209.95.133.75:13301".parse().unwrap(),
        });
    }
    classify_stun_topology(45000, &samples)
}

/// 国内异源共识优先，且单次翻译映射仍能为原套接字提供候选。
#[test]
fn split_route_consensus_survives_overseas_outlier() {
    let probe = classify(&[59781, 59781], true);
    let addr = "61.183.115.203:59781".parse().unwrap();
    assert_eq!(probe.topology, StunNatTopology::Cone);
    assert!(probe.confirmed_cone);
    assert_eq!(probe.external_addr, Some(addr));
    assert_eq!(probe.predicted_external_addrs(), vec![addr]);
    let mut mixed = probe.observations;
    mixed.push(StunServerObservation {
        server_ip: Ipv4Addr::new(1, 0, 0, 1).into(),
        mapped_addr: "209.95.133.75:13309".parse().unwrap(),
    });
    assert_eq!(
        classify_stun_topology(45000, &mixed).predicted_external_addrs(),
        vec![addr]
    );
    let single = classify(&[59781], false);
    assert!(!single.port_preserved && !single.confirmed_cone);
    assert_eq!(single.to_cone_probe_result().unwrap().external_addr, addr);
}

/// 正负步长以最后一次发包为基准，混合出口、非线性和越界端口均不能生成伪候选。
#[test]
fn symmetric_predictions_require_consistent_small_deltas() {
    for (ports, stride, expected) in [
        ([42, 43, 44], 1, vec![44, 45, 46]),
        ([42, 44, 46], 2, vec![46, 48, 50]),
        ([44, 43, 42], -1, vec![42, 41, 40]),
        ([3, 2, 1], -1, vec![1]),
        ([65532, 65533, 65534], 1, vec![65534, 65535]),
    ] {
        let probe = classify(&ports, false);
        assert_eq!(probe.topology, StunNatTopology::Symmetric);
        assert_eq!(probe.port_stride, Some(stride));
        assert_eq!(
            probe.predicted_external_addrs(),
            expected
                .into_iter()
                .map(|port| SocketAddr::from(([61, 183, 115, 203], port)))
                .collect::<Vec<_>>()
        );
    }
    for probe in [
        classify(&[40, 42, 43], false),
        classify(&[40, 50], false),
        classify(&[40, 41], true),
    ] {
        assert_eq!(probe.port_stride, None);
        assert!(probe.predicted_external_addrs().is_empty());
    }
}

/// 双端口共用一个 IP，故意逆序响应以验证步长使用发送顺序而非回包顺序。
#[tokio::test]
async fn custom_dual_port_keeps_send_order_and_ignores_duplicate_target() {
    let first = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let second = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let targets = [
        first.local_addr().unwrap(),
        second.local_addr().unwrap(),
        first.local_addr().unwrap(),
    ];
    let responder = async {
        for (socket, port) in [(&second, 41002_u16), (&first, 41000_u16)] {
            let mut packet = [0_u8; 32];
            let (_, source) = socket.recv_from(&mut packet).await.unwrap();
            packet[..4].copy_from_slice(&[1, 1, 0, 12]);
            packet[20..].copy_from_slice(&[0, 1, 0, 8, 0, 1, 0, 0, 61, 183, 115, 203]);
            packet[26..28].copy_from_slice(&port.to_be_bytes());
            socket.send_to(&packet, source).await.unwrap();
        }
    };
    let (probe, ()) = timeout(Duration::from_secs(3), async {
        tokio::join!(
            probe_stun_on_socket_with_extra(&client, &[], &targets),
            responder
        )
    })
    .await
    .unwrap();
    assert_eq!(probe.observations.len(), 2);
    assert_eq!(probe.port_stride, Some(2));
    assert_eq!(probe.external_addr.unwrap().port(), 41002);
}

/// 显式启用 Windows ICMP 错误上报，使测试真实覆盖调用方传入未配置韧性选项的套接字。
#[cfg(windows)]
fn enable_reset(socket: &UdpSocket) {
    use std::{os::windows::io::AsRawSocket, ptr};
    use windows_sys::Win32::Networking::WinSock::{SIO_UDP_CONNRESET, WSAIoctl};
    let enabled = 1_i32;
    let mut returned = 0;
    assert_eq!(
        unsafe {
            WSAIoctl(
                socket.as_raw_socket() as _,
                SIO_UDP_CONNRESET,
                ptr::from_ref(&enabled).cast(),
                size_of_val(&enabled) as u32,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
                None,
            )
        },
        0
    );
}

/// 先向已关闭端口发包，再让同一客户端接收有效事务，单个坏目标不能结束整轮探测。
#[tokio::test]
async fn closed_loopback_target_does_not_hide_valid_reply() {
    let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server.local_addr().unwrap().to_string();
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    #[cfg(windows)]
    enable_reset(&client);
    let closed = UdpSocket::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    client.send_to(b"icmp", closed).await.unwrap();
    let responder = async {
        let mut bytes = [0_u8; 32];
        let (_, peer) = server.recv_from(&mut bytes).await.unwrap();
        bytes[..4].copy_from_slice(&[1, 1, 0, 12]);
        bytes[20..].copy_from_slice(&[0, 1, 0, 8, 0, 1, 0x12, 0x34, 61, 183, 115, 203]);
        server.send_to(&bytes, peer).await.unwrap();
    };
    let servers = [server_addr.as_str()];
    let (probe, ()) = timeout(Duration::from_secs(3), async {
        tokio::join!(probe_stun_on_socket(&client, &servers), responder)
    })
    .await
    .unwrap();
    assert_eq!(
        probe.external_addr,
        Some(SocketAddr::from(([61, 183, 115, 203], 0x1234)))
    );
}

/// 用真实 Iroh 端点检查增删的准确地址，并在下次探测挂起期间取消任务。
#[tokio::test]
async fn maintainer_rotates_only_preserved_ports_and_stops_on_cancel() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .bind()
        .await
        .unwrap();
    let bound = endpoint.bound_sockets()[0].port();
    let initial = classify_stun_topology(
        bound,
        &[StunServerObservation {
            server_ip: Ipv4Addr::LOCALHOST.into(),
            mapped_addr: SocketAddr::from(([61, 183, 115, 203], bound)),
        }],
    );
    let old = initial.external_addr.unwrap();
    endpoint.add_external_addr(old).await;
    let (cache, mut observer) = watch::channel(initial);
    let cancel = CancellationToken::new();
    let (submit, samples) = mpsc::channel(1);
    let samples = std::sync::Arc::new(tokio::sync::Mutex::new(samples));
    let (started, mut starts) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_external_addr_maintainer(
        endpoint.clone(),
        cache,
        Duration::from_millis(1),
        cancel.clone(),
        move || {
            let samples = samples.clone();
            started.send(()).unwrap();
            async move { samples.lock().await.recv().await.unwrap() }
        },
    ));
    let rotated_ip = Ipv4Addr::new(61, 183, 115, 204);
    let rotated = SocketAddr::new(rotated_ip.into(), bound);
    let ephemeral_port = if bound == 49000 { 49001 } else { 49000 };
    for (mapped, preserved) in [
        (SocketAddr::new(rotated_ip.into(), ephemeral_port), true),
        ("209.95.133.75:13301".parse().unwrap(), false),
    ] {
        timeout(Duration::from_secs(2), starts.recv())
            .await
            .unwrap()
            .unwrap();
        let probe = classify_stun_topology(
            ephemeral_port,
            &[StunServerObservation {
                server_ip: Ipv4Addr::LOCALHOST.into(),
                mapped_addr: mapped,
            }],
        );
        assert_eq!(probe.port_preserved, preserved);
        submit.send(probe.clone()).await.unwrap();
        timeout(Duration::from_secs(2), observer.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*observer.borrow_and_update(), probe);
        assert!(!endpoint.remove_external_addr(&mapped).await);
        if !preserved {
            assert!(
                !endpoint
                    .remove_external_addr(&SocketAddr::new(mapped.ip(), bound))
                    .await
            );
        }
    }
    assert!(!endpoint.remove_external_addr(&old).await);
    assert!(endpoint.remove_external_addr(&rotated).await);
    timeout(Duration::from_secs(2), starts.recv())
        .await
        .unwrap()
        .unwrap();
    cancel.cancel();
    timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert!(observer.changed().await.is_err());
    endpoint.close().await;
}
