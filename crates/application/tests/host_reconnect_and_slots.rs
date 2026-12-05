//! 被控端切网重连顶替（QUIC 20s idle timeout 前）与跨会话虚拟显示器槽位归属保护回归测试。
//!
//! 覆盖核心不变量：
//! 1. 同一 `peer_endpoint` 因 Wi-Fi↔5G 切网在旧会话超时前重连时，鉴权通过后立即还原旧会话虚拟屏、
//!    净化缓存拓扑并以 200ms 有界预算关闭黑洞旧连接，随后旧会话滞后 20s 的 `disconnect_session` 或控制请求
//!    绝不误拆新会话已挂载的虚拟屏；
//! 2. 同对端伪造/错误凭据握手失败时，绝不干扰或驱逐既有活跃会话及其虚拟屏；
//! 3. 同对端并发建立免视频 Plane 0+3 轻量工具连接（`supported_codecs = []`）时，与活跃视频远控会话互不误杀；
//! 4. 不同对端并发远控时，`AUTO_VIRTUAL_DISPLAY_SLOT` 自动分配互不冲突的空闲槽位，禁止跨会话抢占槽位或超级屏，
//!    且慢速 `transport.close()` 断连期间提前释放槽位供其他会话安全复用而不发生滞后误拆。
//!
//! @author kongweiguang

#[path = "support/reconnect_harness.rs"]
mod reconnect_harness;
#[path = "support/mod.rs"]
mod support;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AUTO_VIRTUAL_DISPLAY_SLOT, AppError, CodecCapabilities, ControlMessage, DisplayDescriptor,
    ShutdownDeadline, ports::transport::TransportEndpoint,
};
use nndesk_domain::VirtualDisplayMode;

use crate::{
    reconnect_harness::{
        NoopInjector, SlowClosePeerTransport, SpyVirtualDisplayPort, build_host,
        connect_pair_with_host_transport, endpoint_id,
    },
    support::{MemoryEndpoint, MemoryPeerTransport},
};

#[tokio::test]
async fn same_peer_reconnect_before_idle_timeout_restores_leaked_vdd_and_shields_new_session() {
    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host(Arc::clone(&vdd));
    let pin = host
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], Utc::now(), 600, false)
        .expect("pin");
    let mobile_id = endpoint_id("mobile_wifi_5g");
    let host_id = endpoint_id("pc_host_main");

    // 1. Wi-Fi 阶段建立旧会话 S1（其底层 close 模拟 1.5s 网络黑洞挂起），并挂载独占自适应超级屏。
    let (v_t1, h_t1_raw) = MemoryPeerTransport::pair(mobile_id.clone(), host_id.clone());
    let h_t1_blackhole = Box::new(SlowClosePeerTransport {
        inner: h_t1_raw,
        close_delay: Duration::from_millis(1500),
    });
    let (_v1, res1) = connect_pair_with_host_transport(
        &host,
        mobile_id.clone(),
        host_id.clone(),
        Box::new(v_t1),
        h_t1_blackhole,
        pin.code(),
        CodecCapabilities::baseline(),
    )
    .await;
    let rec1 = res1.expect("s1 connected");

    let mut inj = NoopInjector;
    host.handle_control_message(
        rec1.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1080,
            height: 2400,
            refresh_hz: 120,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        },
        &mut inj,
    )
    .expect("s1 attach super screen");
    let s1_vdd_id = host.session_virtual_displays(rec1.session_id)[0].display_id;
    host.update_displays(vec![DisplayDescriptor {
        id: s1_vdd_id,
        name: "Virtual-Super".to_owned(),
        model_name: None,
        width: 1080,
        height: 2400,
        refresh_hz: 120,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }]);
    assert_eq!(vdd.active_specs().len(), 1);

    // 2. 切 5G 在 QUIC 20s 超时前用同一 peer_endpoint 重连 S2：
    //    必须有界（~200ms，远小于 1.5s 黑洞）完成顶替、立即还原 S1 虚拟屏并恢复物理主屏 0 协商！
    let reconnect_started = Instant::now();
    let (v_t2, h_t2) = MemoryPeerTransport::pair(mobile_id.clone(), host_id.clone());
    let (v2, res2) = connect_pair_with_host_transport(
        &host,
        mobile_id.clone(),
        host_id.clone(),
        Box::new(v_t2),
        Box::new(h_t2),
        pin.code(),
        CodecCapabilities::baseline(),
    )
    .await;
    let rec2 = res2.expect("s2 connected");
    assert!(
        reconnect_started.elapsed() < Duration::from_millis(900),
        "黑洞旧连接绝不能阻塞新连接握手超过有界预算"
    );
    assert_eq!(host.active_sessions().len(), 1);
    assert_eq!(host.active_sessions()[0].session_id, rec2.session_id);
    assert!(
        vdd.active_specs().is_empty(),
        "被顶替旧会话 S1 的虚拟屏必须在新会话协商前即刻还原，严禁泄漏"
    );
    assert_eq!(
        rec2.negotiated.display_id, 0,
        "新会话 S2 必须回落协商到已恢复的物理主屏 0，不得命中已销毁虚拟屏"
    );
    assert_eq!(v2.snapshot().displays.len(), 1);
    assert!(!v2.snapshot().displays[0].is_virtual);

    // 3. S2 重新挂载槽位 0 虚拟屏；随后模拟 20s 后 S1 超时触发滞后清理与控制残留，绝不能误拆 S2 的屏幕！
    host.handle_control_message(
        rec2.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1280,
            height: 720,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut inj,
    )
    .expect("s2 attach slot 0");
    let s2_handles = host.session_virtual_displays(rec2.session_id);
    assert_eq!(s2_handles.len(), 1);

    let stale_ctrl_res =
        host.handle_control_message(rec1.session_id, &ControlMessage::RestoreDisplays, &mut inj);
    assert!(matches!(stale_ctrl_res, Err(AppError::NotFound(_))));

    let stale_disc = host
        .disconnect_session(
            rec1.session_id,
            "quic 20s idle timeout",
            ShutdownDeadline::from_timeout(Duration::from_secs(1)),
        )
        .await
        .expect("stale disconnect is noop");
    assert!(!stale_disc);
    assert_eq!(
        vdd.active_specs().len(),
        1,
        "S1 的滞后超时清理严禁误还原 S2 正在使用的槽位 0 虚拟屏"
    );
    assert!(vdd.active_specs().contains_key(&s2_handles[0].display_id));
}

#[tokio::test]
async fn failed_auth_and_video_free_tool_sessions_preserve_active_video_session() {
    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host(Arc::clone(&vdd));
    let pin = host
        .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], Utc::now(), 600, false)
        .expect("pin");
    let peer_id = endpoint_id("peer_dual_mode");
    let host_id = endpoint_id("host_dual_mode");

    let (v_t1, h_t1) = MemoryPeerTransport::pair(peer_id.clone(), host_id.clone());
    let (_v1, res1) = connect_pair_with_host_transport(
        &host,
        peer_id.clone(),
        host_id.clone(),
        Box::new(v_t1),
        Box::new(h_t1),
        pin.code(),
        CodecCapabilities::baseline(),
    )
    .await;
    let rec_video = res1.expect("video session");

    let mut inj = NoopInjector;
    host.handle_control_message(
        rec_video.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut inj,
    )
    .expect("attach vdd");

    // 1. 同对端提交错误 PIN 鉴权失败：既有活跃会话与虚拟屏必须完好无损。
    let (v_bad, h_bad) = MemoryPeerTransport::pair(peer_id.clone(), host_id.clone());
    let (_v_bad_orch, bad_res) = connect_pair_with_host_transport(
        &host,
        peer_id.clone(),
        host_id.clone(),
        Box::new(v_bad),
        Box::new(h_bad),
        "000000",
        CodecCapabilities::baseline(),
    )
    .await;
    assert!(matches!(bad_res, Err(AppError::AuthFailed(_))));
    assert_eq!(host.active_sessions().len(), 1);
    assert_eq!(vdd.active_specs().len(), 1);

    // 2. 同对端并发建立免视频 Plane 0+3 工具连接（supported_codecs = []）：与视频远控会话和谐并存。
    let mut tool_caps = CodecCapabilities::baseline();
    tool_caps.supported_codecs.clear();
    let (v_tool, h_tool) = MemoryPeerTransport::pair(peer_id.clone(), host_id.clone());
    let (_v_tool_orch, tool_res) = connect_pair_with_host_transport(
        &host,
        peer_id,
        host_id,
        Box::new(v_tool),
        Box::new(h_tool),
        pin.code(),
        tool_caps,
    )
    .await;
    let rec_tool = tool_res.expect("video-free tool session");
    assert_eq!(host.active_sessions().len(), 2);
    assert_eq!(vdd.active_specs().len(), 1);

    host.disconnect_session(
        rec_tool.session_id,
        "tool closed",
        ShutdownDeadline::from_timeout(Duration::from_secs(1)),
    )
    .await
    .expect("close tool");
    assert_eq!(host.active_sessions().len(), 1);
    assert_eq!(vdd.active_specs().len(), 1);
}

#[tokio::test]
async fn cross_peer_slot_isolation_and_slow_disconnect_never_tears_down_reassigned_slot() {
    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host(Arc::clone(&vdd));
    let pin = host
        .rotate_temporary_pin([3, 1, 4, 1, 5, 9, 2, 6], Utc::now(), 600, false)
        .expect("pin");
    let peer_a = endpoint_id("peer_alpha");
    let peer_b = endpoint_id("peer_bravo");
    let host_id = endpoint_id("host_shared");

    let (va_t, ha_t_raw) = MemoryPeerTransport::pair(peer_a.clone(), host_id.clone());
    let ha_t_slow = Box::new(SlowClosePeerTransport {
        inner: ha_t_raw,
        close_delay: Duration::from_millis(250),
    });
    let (_va, res_a) = connect_pair_with_host_transport(
        &host,
        peer_a,
        host_id.clone(),
        Box::new(va_t),
        ha_t_slow,
        pin.code(),
        CodecCapabilities::baseline(),
    )
    .await;
    let rec_a = res_a.expect("peer A");

    let (vb_ep, hb_ep) = MemoryEndpoint::pair(peer_b.clone(), host_id.clone());
    let host_for_b = Arc::clone(&host);
    let pin_b = pin.code().to_owned();
    let hb_task = tokio::spawn(async move {
        let incoming = hb_ep.accept().await.expect("accept B");
        host_for_b
            .handle_incoming_peer(
                incoming,
                Utc::now(),
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
            .expect("peer B")
    });
    let viewer_b = nndesk_application::ViewerSessionOrchestrator::new(
        vb_ep,
        host_id.clone(),
        None,
        nndesk_domain::AccessMode::FullControl,
        nndesk_domain::StreamProfile::balanced(),
    )
    .expect("viewer B");
    viewer_b
        .connect(
            nndesk_application::ViewerConnectRequest {
                target: nndesk_application::ports::transport::PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: nndesk_domain::AccessMode::FullControl,
                profile: nndesk_domain::StreamProfile::balanced(),
                auth_method: nndesk_application::AuthMethod::TemporaryPin,
                credential: pin_b.into_bytes(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "PeerB".to_owned(),
                client_os: nndesk_domain::DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await
        .expect("connect B");
    let rec_b = hb_task.await.expect("join B");

    let mut inj = NoopInjector;
    host.handle_control_message(
        rec_a.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: AUTO_VIRTUAL_DISPLAY_SLOT,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut inj,
    )
    .expect("peer A auto slot");
    assert_eq!(host.session_virtual_displays(rec_a.session_id)[0].slot, 0);

    // Peer B 请求 AUTO_VIRTUAL_DISPLAY_SLOT 必须自动跳过已被 Peer A 占用的槽位 0，分配槽位 1！
    host.handle_control_message(
        rec_b.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: AUTO_VIRTUAL_DISPLAY_SLOT,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut inj,
    )
    .expect("peer B auto slot");
    assert_eq!(host.session_virtual_displays(rec_b.session_id)[0].slot, 1);

    // Peer B 企图强占槽位 0 或独占超级屏时必须返回 Conflict 拒绝。
    let steal_slot = host.handle_control_message(
        rec_b.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut inj,
    );
    assert!(matches!(steal_slot, Err(AppError::Conflict(_))));

    let steal_super = host.handle_control_message(
        rec_b.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 2560,
            height: 1440,
            refresh_hz: 120,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        },
        &mut inj,
    );
    assert!(matches!(steal_super, Err(AppError::Conflict(_))));

    // 启动 Peer A 的慢速 disconnect_session（内部先同步释放槽位 0 再等待 250ms close）：
    // Peer B 在 40ms 后即可合法挂载槽位 0，且 Peer A 在 250ms 结束时绝不会误拆 Peer B 的槽位 0！
    let host_for_disc = Arc::clone(&host);
    let disc_task = tokio::spawn(async move {
        host_for_disc
            .disconnect_session(
                rec_a.session_id,
                "peer A dropped",
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await
            .expect("disconnect A")
    });

    tokio::time::sleep(Duration::from_millis(40)).await;
    host.handle_control_message(
        rec_b.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1600,
            height: 900,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut inj,
    )
    .expect("peer B claims freed slot 0 while A transport is still closing");

    assert!(disc_task.await.expect("join disc A"));
    let b_handles = host.session_virtual_displays(rec_b.session_id);
    assert_eq!(b_handles.len(), 2);
    assert_eq!(
        vdd.active_specs().len(),
        2,
        "Peer A 慢速 close 收尾后，Peer B 持有的槽位 0 与槽位 1 虚拟屏必须全部存活"
    );
}
