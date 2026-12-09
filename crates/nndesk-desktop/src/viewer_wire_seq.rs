//! 主控端 Plane 2 按 `display_id` 独立的线缆帧序号缺口跟踪器。
//!
//! 设计原因：单连接多屏分窗（`SubscribeDisplay`）时，被控端主屏泵与每块副屏泵各自维护独立的
//! `frame_seq` 递增序列（见 `host_pumps_subordinate.rs` 的独立 `wire_seq`），并与 `@transport-net`
//! 按 `display_id` 分槽的 GoP / IDR 隔离对齐。旧实现用全局单个 `last_wire_seq` 交错比对两条独立序列，
//! 主副屏帧交替到达即被误判为「序号缺口」，把全部解码门禁打成 `awaiting_idr` 并引发 IDR 风暴。
//! 本跟踪器按屏分槽，缺口只归属到发生缺口的那块屏幕。
//!
//! @author kongweiguang

use std::collections::HashMap;

/// 单次观测结果：是否在该屏的序列内检测到真实丢帧缺口。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireSeqObservation {
    /// 该屏首帧或流重置后的首帧，仅建立基线。
    Baseline,
    /// 序号严格连续（`prev + 1`）。
    Contiguous,
    /// 序号向前跳跃，中间至少丢失一帧。
    Gap {
        /// 丢失的帧数（`seq - prev - 1`）。
        missing: u64,
    },
    /// 序号回退或重复（被控端编码泵重建 / 重复投递），重建基线且不判缺口。
    Rewound,
}

impl WireSeqObservation {
    /// 是否需要把对应屏幕的恢复门禁标记为线缆缺口。
    pub const fn is_gap(self) -> bool {
        matches!(self, Self::Gap { .. })
    }
}

/// 按 `display_id` 分槽的线缆帧序号跟踪器（纯内存状态，不持有任何 I/O 句柄）。
#[derive(Debug, Default, Clone)]
pub struct DisplayWireSeqTracker {
    last_seq: HashMap<u16, u64>,
}

impl DisplayWireSeqTracker {
    /// 创建空跟踪器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 观测指定屏幕的一帧线缆序号并返回判定；各屏序列互不干扰。
    pub fn observe(&mut self, display_id: u16, frame_seq: u64) -> WireSeqObservation {
        let result = match self.last_seq.get(&display_id).copied() {
            None => WireSeqObservation::Baseline,
            Some(prev) if frame_seq == prev.saturating_add(1) => WireSeqObservation::Contiguous,
            Some(prev) if frame_seq > prev => WireSeqObservation::Gap {
                missing: frame_seq - prev - 1,
            },
            Some(_) => WireSeqObservation::Rewound,
        };
        self.last_seq.insert(display_id, frame_seq);
        result
    }

    /// 某屏收到 `StreamReset` 或被退订时清理其基线，下一帧重新建立基线而不误判缺口。
    pub fn reset_display(&mut self, display_id: u16) {
        self.last_seq.remove(&display_id);
    }

    /// 整体重置（会话代际切换 / 全局 Plane 2 重置）。
    pub fn clear(&mut self) {
        self.last_seq.clear();
    }

    /// 返回某屏最近一次观测到的序号（供诊断与测试）。
    pub fn last_seq(&self, display_id: u16) -> Option<u64> {
        self.last_seq.get(&display_id).copied()
    }
}
