//! 会话顶栏与主控制台「设置 → 网络」1.5 秒无感链路诊断桥接实现。
//!
//! 设计原因与约束：
//! - `local_net_env_snapshot` 在 GPUI 主渲染线程调用，必须 0ms 读进程级 `host_net_diag` 内存缓存；
//! - `run_link_diagnostics` 由 UI 层 `cx.background_executor()` 在后台线程调用：
//!   1. 在远控会话窗口内，直接复用当前活跃 QUIC Plane 0 与 `DiagProbeRouter` 执行 1.5s 双向吞吐/RTT/抖动实测；
//!   2. 在主控制台「设置 → 网络」内，若当前存在任一活跃远控会话则优先实测该活跃链路，否则执行本机网卡 + 代理 +
//!      公网 STUN 拓扑 + Home Relay 连通性的无感自检报告，绝不报错卡死。
//!
//! @author kongweiguang

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use nndesk_domain::{LinkDiagReport, LinkPathMode, PeerNetEnvSnapshot, TransportPathKind};
use nndesk_transport::{LinkDiagExecConfig, run_live_session_diagnostics};

use crate::{
    host_net_diag::{
        default_platform_capture_backend_label, read_local_net_env_fast, refresh_local_net_env_full,
    },
    session_bridge::DesktopSessionBridge,
    ui_bridge::{DesktopUiBridge, await_off_gui},
    viewer_session::LiveViewerSession,
};

const DIAG_BRIDGE_TIMEOUT: Duration = Duration::from_millis(2_600);

/// 在指定活跃 `LiveViewerSession` 上执行 1.5 秒有界双向链路诊断。
async fn execute_session_diagnostics(
    session: Arc<LiveViewerSession>,
) -> Result<LinkDiagReport, String> {
    let transport = session
        .active_transport()
        .ok_or_else(|| "当前会话尚未建立活跃传输连接，请稍后重试".to_owned())?;
    let peer_direct_addrs = session
        .request
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .target
        .direct_addrs
        .clone();
    let cfg = LinkDiagExecConfig {
        peer_direct_addrs,
        ..LinkDiagExecConfig::default()
    };
    run_live_session_diagnostics(transport.as_ref(), &session.diag_router, cfg)
        .await
        .map_err(|err| format!("无感链路诊断失败：{err}"))
}

impl DesktopSessionBridge {
    /// 0ms 读取控制端本机网络环境缓存快照（供会话网络浮层展开诊断区即刻渲染被动初判）。
    pub(crate) fn local_net_env_snapshot_impl(&self) -> PeerNetEnvSnapshot {
        read_local_net_env_fast(Some(&self.session.runtime))
    }

    /// 收集当前会话已知的直连 IP/端口候选列表（用于一键复制 Clash/Surge `DIRECT` 代理绕行规则）。
    pub(crate) fn diagnostic_direct_endpoints_impl(&self) -> Vec<String> {
        let mut set = BTreeSet::new();
        for addr in self.session.orchestrator.local_direct_addrs() {
            if !addr.trim().is_empty() {
                set.insert(addr);
            }
        }
        for addr in &self
            .session
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .target
            .direct_addrs
        {
            if !addr.trim().is_empty() {
                set.insert(addr.clone());
            }
        }
        let snap = self.session.snapshot();
        if snap.telemetry.path_kind != TransportPathKind::Relay
            && let Some(remote) = snap.telemetry.remote_addr
            && !remote.trim().is_empty()
        {
            set.insert(remote);
        }
        set.into_iter().collect()
    }

    /// 在后台工作线程执行当前活跃会话的 1.5 秒无感双向链路诊断。
    pub(crate) fn run_link_diagnostics_impl(&self) -> Result<LinkDiagReport, String> {
        let session = Arc::clone(&self.session);
        await_off_gui(
            &self.session.runtime,
            DIAG_BRIDGE_TIMEOUT,
            execute_session_diagnostics(session),
        )
    }
}

impl DesktopUiBridge {
    /// 0ms 读取本机网络环境缓存快照（供主控制台「设置 → 网络」诊断面板零抖动首屏展示）。
    pub(crate) fn local_net_env_snapshot_impl(&self) -> PeerNetEnvSnapshot {
        read_local_net_env_fast(Some(&self.runtime.runtime_handle))
    }

    /// 在主控制台「设置 → 网络」执行无感链路诊断，返回 `(报告, 是否实测了活跃对端会话)`。
    pub(crate) fn run_link_diagnostics_impl(&self) -> Result<(LinkDiagReport, bool), String> {
        let active_session = self
            .runtime
            .viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .rev()
            .find(|s| !s.snapshot().phase.is_terminal() && s.active_transport().is_some())
            .cloned();

        if let Some(session) = active_session {
            return await_off_gui(
                &self.runtime.runtime_handle,
                DIAG_BRIDGE_TIMEOUT,
                async move {
                    execute_session_diagnostics(session)
                        .await
                        .map(|r| (r, true))
                },
            );
        }

        let endpoint = Arc::clone(&self.runtime.endpoint);
        let hw_enc = self.runtime.codec_report.has_hardware_encoder();
        await_off_gui(
            &self.runtime.runtime_handle,
            DIAG_BRIDGE_TIMEOUT,
            async move {
                let mut local_env = refresh_local_net_env_full().await;
                local_env.hw_encode = hw_enc;
                local_env.capture_backend = default_platform_capture_backend_label().to_owned();
                let relay_snap = endpoint.relay_connection_snapshot();
                let path_mode = if relay_snap.connected {
                    LinkPathMode::Relay
                } else if local_env.has_global_ipv6 {
                    LinkPathMode::DirectIpv6
                } else {
                    LinkPathMode::Unknown
                };
                Ok((
                    LinkDiagReport {
                        path_mode,
                        local_env: local_env.clone(),
                        remote_env: local_env,
                        ..LinkDiagReport::default()
                    },
                    false,
                ))
            },
        )
    }
}
