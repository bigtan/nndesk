//! 会话顶栏「网络与画面详情」浮层与主控台「设置 → 网络」共享的内聚极简「白话链路诊断」只读状态与数据模型。
//!
//! @author kongweiguang

#[path = "link_diagnostics_view.rs"]
mod view;

pub use view::{LinkDiagSectionSpec, diag_level_color, render_link_diagnostics_section};

use nndesk_application::{
    AiPromptRole, DiagHealthLevel, LinkDiagReport, LinkDiagnosis, LinkPathMode, LinkRootCause,
    NatTopologyKind, PeerNetEnvSnapshot, ProxyRuleFlavor, build_ai_troubleshoot_prompt,
    build_proxy_direct_rules, diagnose_link,
};
use nndesk_domain::{TelemetrySnapshot, TransportPathKind};

/// 视图持有的链路诊断折叠区交互状态（单会话窗口与主控台设置页各自持有一份）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinkDiagViewState {
    /// 是否展开链路诊断折叠区（默认收起，零视觉噪音）。
    pub expanded: bool,
    /// 是否正在后台执行 1.5s 无感双向突发诊断（单飞防重入，期间零布局增删）。
    pub running: bool,
    /// 单调递增请求代次，拒绝切换会话或快速重入后的过期异步结果回写。
    pub request_generation: u64,
    /// 最近一次完成的实测诊断报告；为 `None` 时由当前遥测与本机环境合成即时静态基线。
    pub last_report: Option<LinkDiagReport>,
    /// 最近一次探测失败的可读中文错误（不改变行结构，直接展示在说明行）。
    pub last_error: Option<String>,
}

impl LinkDiagViewState {
    /// 切换折叠区展开/收起状态。
    pub fn toggle_expanded(&mut self) {
        self.expanded = !self.expanded;
    }

    /// 尝试开始一次单飞无感诊断：已在运行中返回 `None`，否则递增并返回本次代次号。
    pub fn begin_probe(&mut self) -> Option<u64> {
        if self.running {
            return None;
        }
        self.running = true;
        self.last_error = None;
        self.request_generation = self.request_generation.saturating_add(1);
        Some(self.request_generation)
    }

    /// 按代次提交异步诊断结果；代次不匹配时静默丢弃迟到结果。
    pub fn finish_probe(
        &mut self,
        generation: u64,
        result: Result<LinkDiagReport, String>,
    ) -> bool {
        if self.request_generation != generation {
            return false;
        }
        self.running = false;
        match result {
            Ok(report) => {
                self.last_report = Some(report);
                self.last_error = None;
            }
            Err(err) => {
                self.last_error = Some(err);
            }
        }
        true
    }

    /// 会话代次切换或重连时清空旧会话残留的实测报告。
    pub fn reset_report(&mut self) {
        self.running = false;
        self.request_generation = self.request_generation.saturating_add(1);
        self.last_report = None;
        self.last_error = None;
    }
}

/// 由实时会话遥测与本机网络环境快照合成零等待静态基线报告（供点击 `[无感诊断]` 前无抖动占位与初步归因）。
pub fn synthesize_passive_link_report(
    telemetry: Option<&TelemetrySnapshot>,
    local_env: PeerNetEnvSnapshot,
) -> LinkDiagReport {
    let Some(t) = telemetry else {
        return LinkDiagReport {
            path_mode: LinkPathMode::Unknown,
            local_env,
            ..LinkDiagReport::default()
        };
    };
    let path_mode = match t.path_kind {
        TransportPathKind::DirectLan => LinkPathMode::Lan,
        TransportPathKind::DirectWan => {
            if t.remote_addr
                .as_deref()
                .is_some_and(|addr| addr.contains(':'))
            {
                LinkPathMode::DirectIpv6
            } else {
                LinkPathMode::DirectIpv4
            }
        }
        TransportPathKind::Relay => LinkPathMode::Relay,
        TransportPathKind::Connecting => LinkPathMode::Unknown,
    };
    let remote_env = PeerNetEnvSnapshot {
        hw_encode: t.host_hw_encode.unwrap_or(false),
        capture_backend: t.capture_backend.clone().unwrap_or_default(),
        ..PeerNetEnvSnapshot::default()
    };
    LinkDiagReport {
        path_mode,
        rtt_avg_ms: t.rtt_ms,
        rtt_min_ms: t.rtt_ms,
        rtt_max_ms: t.rtt_ms,
        jitter_ms: t.jitter_ms,
        uplink_mbps: t.tx_bitrate_kbps as f32 / 1000.0,
        downlink_mbps: t.bitrate_kbps as f32 / 1000.0,
        loss_percent: t.packet_loss_pct.max(0.0),
        local_env,
        remote_env,
        same_lan_mdns_missed: false,
    }
}

/// 格式化单端（本机或被控端）NAT 类型 / 公网 IPv6 / TUN 虚拟网卡三要素精炼摘要。
pub fn format_peer_net_env_line(env: &PeerNetEnvSnapshot) -> String {
    let ipv6 = if env.has_global_ipv6 { "有" } else { "无" };
    let tun = env
        .tun_interface
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("无");
    format!("{} · IPv6 {ipv6} · TUN {tun}", env.nat_kind.label_zh())
}

/// 生成可直接粘贴至 Clash/Mihomo（含 `fake-ip-filter`）、Surge 与 sing-box 的直连规则合集。
pub fn build_proxy_rules_clipboard_text(endpoints: &[String]) -> String {
    let clash = build_proxy_direct_rules(ProxyRuleFlavor::ClashMihomo, endpoints);
    let surge = build_proxy_direct_rules(ProxyRuleFlavor::Surge, endpoints);
    let sing_box = build_proxy_direct_rules(ProxyRuleFlavor::SingBox, endpoints);
    format!("{clash}\n\n{surge}\n\n{sing_box}")
}

/// 按根因自动匹配最优 AI 角色（本机代理/TUN 走 `Agent` 自动备份改配，光猫/路由器/NAT 走 `Chat` 对话引导）并生成完整排障提示词。
pub fn build_ai_prompt_clipboard_text(
    report: &LinkDiagReport,
    endpoints: &[String],
    local_os_label: &str,
) -> String {
    let diagnosis = diagnose_link(report);
    let preferred_role = match diagnosis.cause {
        LinkRootCause::LocalTunHijack
        | LinkRootCause::SameLanMissed
        | LinkRootCause::DirectHealthy
            if report.local_env.has_tun() || report.local_env.proxy_detected =>
        {
            AiPromptRole::Agent
        }
        _ => AiPromptRole::Chat,
    };
    build_ai_troubleshoot_prompt(
        preferred_role,
        report,
        &diagnosis,
        endpoints,
        local_os_label,
    )
}

/// 面向 UI 与外置单测的纯只读链路诊断面板展示模型。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinkDiagPanelModel {
    pub level: DiagHealthLevel,
    pub collapsed_badge: &'static str,
    pub headline: String,
    pub detail: String,
    pub local_env_line: String,
    pub remote_env_line: String,
    pub metrics_line: String,
    pub probe_button_label: &'static str,
    pub probe_button_disabled: bool,
}

impl LinkDiagPanelModel {
    /// 从有效报告、`has_remote_peer`（主控台无活跃远控会话时为 `false`）、运行态与错误构造稳定高度展示模型。
    pub fn build(
        report: &LinkDiagReport,
        has_remote_peer: bool,
        running: bool,
        last_error: Option<&str>,
    ) -> Self {
        let diagnosis: LinkDiagnosis = if has_remote_peer {
            diagnose_link(report)
        } else {
            diagnose_local_only_env(&report.local_env)
        };
        let (level, detail) = match last_error.map(str::trim).filter(|s| !s.is_empty()) {
            Some(err) => (DiagHealthLevel::Warning, format!("诊断未完成：{err}")),
            None => (diagnosis.level, diagnosis.detail),
        };
        let collapsed_badge = match level {
            DiagHealthLevel::Good => "直连就绪",
            DiagHealthLevel::Warning => "建议优化",
            DiagHealthLevel::Critical => "需排查",
        };
        let local_env_line = format_peer_net_env_line(&report.local_env);
        let remote_env_line = if has_remote_peer {
            format_peer_net_env_line(&report.remote_env)
        } else {
            "未建立远控会话（连接后联合探测对端环境）".to_owned()
        };
        let metrics_line =
            if report.rtt_avg_ms > 0 || report.uplink_mbps > 0.0 || report.downlink_mbps > 0.0 {
                format!(
                    "RTT {} ms · 抖动 {} ms · 上/下行 {:.1}/{:.1} Mbps · 丢包 {:.1}%",
                    report.rtt_avg_ms,
                    report.jitter_ms,
                    report.uplink_mbps.max(0.0),
                    report.downlink_mbps.max(0.0),
                    report.loss_percent.max(0.0),
                )
            } else {
                "RTT -- · 抖动 -- · 点击「无感诊断」实测双端吞吐与 NAT".to_owned()
            };
        Self {
            level,
            collapsed_badge,
            headline: diagnosis.headline,
            detail,
            local_env_line,
            remote_env_line,
            metrics_line,
            probe_button_label: if running {
                "诊断中…"
            } else {
                "无感诊断"
            },
            probe_button_disabled: running,
        }
    }
}

/// 主控台「设置 → 网络」在尚未建立远端会话时，仅针对本机真实 NAT / IPv6 / TUN 环境给出诚实白话预检结论（绝不伪造对端 CGNAT 告警）。
fn diagnose_local_only_env(local: &PeerNetEnvSnapshot) -> LinkDiagnosis {
    if let Some(tun) = local.tun_interface.as_deref().filter(|_| local.has_tun()) {
        return LinkDiagnosis {
            cause: LinkRootCause::LocalTunHijack,
            level: DiagHealthLevel::Warning,
            headline: "检测到本机代理 TUN 虚拟网卡".to_owned(),
            detail: format!(
                "本机虚拟网卡「{tun}」可能接管 UDP 打洞流量导致远控退回中继。建议点击下方「复制代理规则」为 NNDesk 进程与 STUN 添加 DIRECT 直连规则。"
            ),
            suggest_guides: true,
        };
    }
    if local.nat_kind == NatTopologyKind::UdpBlocked {
        return LinkDiagnosis {
            cause: LinkRootCause::UdpBlocked,
            level: DiagHealthLevel::Critical,
            headline: "当前网络封禁了 UDP 出站".to_owned(),
            detail:
                "本机网络拦截了 UDP 探测（常见于企业/校园网防火墙），远控将自动回退加密中继传输。"
                    .to_owned(),
            suggest_guides: true,
        };
    }
    if local.nat_kind == NatTopologyKind::Symmetric && !local.has_global_ipv6 {
        return LinkDiagnosis {
            cause: LinkRootCause::SingleSymmetricNat,
            level: DiagHealthLevel::Warning,
            headline: "本机为对称 NAT4 且无公网 IPv6".to_owned(),
            detail: "跨网打洞依赖对端具备锥形 NAT；建议在路由器开启 UPnP 或启用 IPv6 提升直连率。"
                .to_owned(),
            suggest_guides: true,
        };
    }
    let detail = if local.proxy_detected {
        "本机网络无 TUN 劫持；检测到系统代理开启，如需更稳直连可为 NNDesk 添加直连规则。".to_owned()
    } else if local.nat_kind == NatTopologyKind::Unknown {
        "点击「无感诊断」探测本机 NAT 类型、公网 IPv6 与代理 TUN 状态（全程无感，不中断连接）。"
            .to_owned()
    } else {
        "本机 NAT 与网络环境良好，具备点对点 P2P 打洞直连条件。".to_owned()
    };
    LinkDiagnosis {
        cause: LinkRootCause::DirectHealthy,
        level: DiagHealthLevel::Good,
        headline: "本机 P2P 网络环境良好".to_owned(),
        detail,
        suggest_guides: false,
    }
}
