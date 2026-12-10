//! `LinkDiagPanelModel` 双端实测、会话未测被动态与单机预检五态展示模型构造子模块（由 `link_diagnostics_panel.rs` 聚合）。
//!
//! @author kongweiguang

use nndesk_application::{
    DiagHealthLevel, LinkDiagReport, LinkPathMode, diagnose_link, diagnose_local_env,
};

use super::{
    DiagCopyTarget, DiagVisualTone, LinkDiagPanelModel, format_local_probe_env_line,
    format_peer_net_env_line,
};
use crate::bridge::LocalNetProbeSnapshot;

impl LinkDiagPanelModel {
    /// 从会话报告或被动基线构造展示模型（`has_remote_peer == false` 时自动委托单机未测基线）。
    pub fn build(
        report: &LinkDiagReport,
        has_remote_peer: bool,
        running: bool,
        last_error: Option<&str>,
    ) -> Self {
        if !has_remote_peer {
            return Self::build_local(
                &LocalNetProbeSnapshot {
                    env: report.local_env.clone(),
                    probed: false,
                    probe_elapsed_ms: None,
                    reflexive_addr: None,
                    checked_at_label: None,
                },
                running,
                last_error,
            );
        }
        let diagnosis = diagnose_link(report);
        let (level, detail) = match last_error.map(str::trim).filter(|s| !s.is_empty()) {
            Some(err) => (DiagHealthLevel::Warning, format!("诊断未完成：{err}")),
            None => (diagnosis.level, diagnosis.detail),
        };
        let (tone, collapsed_badge) = if running {
            (DiagVisualTone::Probing, "检测中…")
        } else {
            let badge = match level {
                DiagHealthLevel::Good => "直连就绪",
                DiagHealthLevel::Warning => "建议优化",
                DiagHealthLevel::Critical => "需排查",
            };
            (DiagVisualTone::from_health(level), badge)
        };
        Self {
            level,
            tone,
            collapsed_badge,
            headline: diagnosis.headline,
            detail,
            local_env_line: format_peer_net_env_line(&report.local_env),
            remote_env_line: Some(format_peer_net_env_line(&report.remote_env)),
            metrics_line: format_session_metrics_line(report, running),
            probe_button_label: if running {
                "诊断中…"
            } else {
                "无感诊断"
            },
            probe_button_disabled: running,
            rules_button_label: "复制代理规则",
            ai_button_label: "复制 AI 排障提示词",
        }
    }

    /// 构造会话内未执行主动 1.5s 双端探测前的诚实被动展示模型：
    /// - 实时遥测已确认直连（局域网 / 公网直连）时如实展示直连就绪，但隐藏未探测的对端环境行；
    /// - 当前处于中继或建链中且尚未探测时，保持中性未测态，绝不拿全空 `PeerNetEnvSnapshot::default()` 伪造「对端未知 / 运营商大内网」黄灯归因。
    pub fn build_passive_session(
        report: &LinkDiagReport,
        running: bool,
        last_error: Option<&str>,
    ) -> Self {
        let is_direct = matches!(
            report.path_mode,
            LinkPathMode::Lan | LinkPathMode::DirectIpv4 | LinkPathMode::DirectIpv6
        );
        if is_direct {
            let mut direct = Self::build(report, true, running, last_error);
            direct.remote_env_line = None;
            return direct;
        }
        let trimmed_err = last_error.map(str::trim).filter(|s| !s.is_empty());
        let (level, tone, collapsed_badge) = if running {
            (DiagHealthLevel::Good, DiagVisualTone::Probing, "检测中…")
        } else if trimmed_err.is_some() {
            (DiagHealthLevel::Warning, DiagVisualTone::Warning, "待确认")
        } else if report.path_mode == LinkPathMode::Relay {
            (
                DiagHealthLevel::Warning,
                DiagVisualTone::Neutral,
                "经中继 · 待诊断",
            )
        } else {
            (DiagHealthLevel::Good, DiagVisualTone::Neutral, "待检测")
        };
        let headline = if report.path_mode == LinkPathMode::Relay {
            "当前经加密中继传输（尚未实测未直连根因）".to_owned()
        } else {
            "链路建立中（尚未执行双端实测）".to_owned()
        };
        let detail = match trimmed_err {
            Some(err) => format!("诊断未完成：{err}"),
            None => "尚未探测对端 NAT 与公网 IPv6，点击下方「无感诊断」在 1.5 秒内实测双端网络并定位直连优化方案。".to_owned(),
        };
        let local_probed = report.local_env.nat_kind != nndesk_domain::NatTopologyKind::Unknown;
        Self {
            level,
            tone,
            collapsed_badge,
            headline,
            detail,
            local_env_line: format_local_probe_env_line(&report.local_env, local_probed),
            remote_env_line: None,
            metrics_line: format_session_metrics_line(report, running),
            probe_button_label: if running {
                "诊断中…"
            } else {
                "无感诊断"
            },
            probe_button_disabled: running,
            rules_button_label: "复制代理规则",
            ai_button_label: "复制 AI 排障提示词",
        }
    }

    /// 从主控台本机单端预检快照构造五态诚实展示模型（未探测显示中性灰点「待检测」，隐藏「对端：」行）。
    pub fn build_local(
        probe: &LocalNetProbeSnapshot,
        running: bool,
        last_error: Option<&str>,
    ) -> Self {
        let local_diag = diagnose_local_env(&probe.env, probe.probed);
        let trimmed_err = last_error.map(str::trim).filter(|s| !s.is_empty());
        let level = if trimmed_err.is_some() {
            DiagHealthLevel::Warning
        } else {
            local_diag.level
        };
        let detail = match trimmed_err {
            Some(err) => format!("诊断未完成：{err}"),
            None => local_diag.detail.clone(),
        };
        let (tone, collapsed_badge) = if running {
            (DiagVisualTone::Probing, "检测中…")
        } else if trimmed_err.is_some() {
            (DiagVisualTone::Warning, "待确认")
        } else if local_diag.is_unprobed() {
            (DiagVisualTone::Neutral, local_diag.badge)
        } else {
            (
                DiagVisualTone::from_health(local_diag.level),
                local_diag.badge,
            )
        };
        let metrics_line = if running {
            "正在并发探测异源 STUN 节点与本机网卡拓扑…".to_owned()
        } else if probe.probed {
            format_local_probe_metrics(probe)
        } else {
            "尚未执行公网探测 · 点击「无感诊断」实测本机 NAT 与直连环境".to_owned()
        };
        Self {
            level,
            tone,
            collapsed_badge,
            headline: if running && local_diag.is_unprobed() {
                "正在检测本机 NAT 与公网环境…".to_owned()
            } else {
                local_diag.headline
            },
            detail,
            local_env_line: format_local_probe_env_line(&probe.env, probe.probed),
            remote_env_line: None,
            metrics_line,
            probe_button_label: if running {
                "诊断中…"
            } else {
                "无感诊断"
            },
            probe_button_disabled: running,
            rules_button_label: "复制代理规则",
            ai_button_label: "复制 AI 排障提示词",
        }
    }

    /// 叠加复制按钮 1.5 秒 `"已复制 ✓"` 瞬时反馈文案。
    pub fn with_copy_feedback(mut self, copied: Option<DiagCopyTarget>) -> Self {
        match copied {
            Some(DiagCopyTarget::ProxyRules) => self.rules_button_label = "已复制 ✓",
            Some(DiagCopyTarget::AiPrompt) => self.ai_button_label = "已复制 ✓",
            None => {}
        }
        self
    }
}

fn format_session_metrics_line(report: &LinkDiagReport, running: bool) -> String {
    if running && report.rtt_avg_ms == 0 {
        "正在实测双端 RTT、抖动与双向突发吞吐…".to_owned()
    } else if report.rtt_avg_ms > 0 || report.uplink_mbps > 0.0 || report.downlink_mbps > 0.0 {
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
    }
}

fn format_local_probe_metrics(probe: &LocalNetProbeSnapshot) -> String {
    let elapsed = match probe.probe_elapsed_ms {
        Some(ms) => format!("STUN 探测 {ms} ms"),
        None => "本机探测已完成".to_owned(),
    };
    let mapped = match probe
        .reflexive_addr
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(addr) => format!("公网映射 {addr}"),
        None => "公网映射 未检出".to_owned(),
    };
    match probe
        .checked_at_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(ts) => format!("{elapsed} · {mapped} · 检测于 {ts}"),
        None => format!("{elapsed} · {mapped}"),
    }
}
