//! 会话窗口本地的路径反馈，不写入协商结果。@author kongweiguang

use nndesk_domain::{
    P2pUpgradePhase, TelemetrySnapshot,
    TransportPathKind::{DirectLan, DirectWan, Relay},
};
use std::time::{Duration, Instant};

/// 只比较同代连续推流快照；短暂错过探测帧时以操作起点限定等待时间。
pub fn path_banner(
    previous: &TelemetrySnapshot,
    next: &TelemetrySnapshot,
    forced: bool,
    pending: &mut Option<Instant>,
    saw_probing: &mut bool,
    now: Instant,
) -> Option<String> {
    match (previous.path_kind, next.path_kind) {
        (Relay, DirectLan | DirectWan) => {
            let prefix = if pending.take().is_some() {
                "已切换至 P2P 直连"
            } else {
                "已自动切换至 P2P 直连"
            };
            *saw_probing = false;
            Some(match (previous.rtt_ms, next.rtt_ms) {
                (0, _) | (_, 0) => prefix.into(),
                (before, after) => format!("{prefix}（延迟 {before}ms → {after}ms）"),
            })
        }
        (DirectLan | DirectWan, Relay) if !forced => {
            Some("直连链路波动，已无缝切回加密中转".into())
        }
        (_, Relay) if let Some(started) = *pending => {
            if next.p2p_upgrade_phase == P2pUpgradePhase::Probing {
                *saw_probing = true;
            } else if *saw_probing
                || now.saturating_duration_since(started) >= Duration::from_secs(12)
            {
                *pending = None;
                *saw_probing = false;
                return Some("本次直连穿透未成功，当前继续使用加密中转".into());
            }
            None
        }
        _ => None,
    }
}
