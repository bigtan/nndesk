//! 远端系统控制 Ack 驱动状态机：零假成功提交、防止连点状态反转与 8 秒超时自动清理。
//!
//! 保持纯内存状态机（无 GPUI 或异步运行时依赖），便于在 `tests/` 确定性验证所有分支与超时恢复。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_domain::PrivacyScreenMode;

#[path = "ack_tracker_apply.rs"]
mod apply;

#[cfg(test)]
#[path = "../../tests/session/virtual_attach.rs"]
mod tests;

/// 系统控制回执最长等待超时（8 秒）：若被控端未在期限内返回 Ack，则清理挂起态并提示重试。
pub const SYSTEM_CONTROL_ACK_TIMEOUT: Duration = Duration::from_secs(8);
/// 虚拟显示器 PnP 启停/插拔专用回执等待超时（18 秒，覆盖被控端 15 秒操作预算及网络往返）。
pub const VIRTUAL_DISPLAY_ACK_TIMEOUT: Duration = Duration::from_secs(18);

/// 轻状态反馈条语义色级别：区分普通等待、成功确认与失败告警。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BannerTone {
    #[default]
    Info,
    Success,
    Error,
}

/// 系统控制指令收到真实 `SystemControlAck` 或超时清理后的状态推进结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AckOutcome {
    pub tone: BannerTone,
    pub message: String,
    pub virtual_display_accepted: bool,
    pub displays_restored: bool,
}

impl AckOutcome {
    /// 构造常规无显示拓扑变化的回执反馈。
    pub(super) fn simple(tone: BannerTone, message: impl Into<String>) -> Self {
        Self {
            tone,
            message: message.into(),
            virtual_display_accepted: false,
            displays_restored: false,
        }
    }
}

/// 挂起中的单次系统控制操作，记录目标态与发出时间用于防止连点反转与 8 秒超时清理。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PendingControlOp<T: Copy = bool> {
    pub target: T,
    pub sent_at: Instant,
}

/// 挂起中的单次宿主机虚拟显示器操作类型（互斥防并发，避免创建/移除/恢复同时下发导致拓扑状态竞争）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VirtualDisplayOpKind {
    /// 新建扩展虚拟显示器。
    CreateExtend,
    /// 切换为独占虚拟屏（超级屏）。
    CreateExclusive,
    /// 单独移除指定虚拟显示器。
    Remove,
    /// 恢复物理显示器拓扑（`include_resident == true` 时一并清理常驻虚拟屏）。
    Restore { include_resident: bool },
}

/// 挂起中的单次宿主机虚拟显示器控制请求，记录操作类型与发出时间。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PendingVirtualDisplayOp {
    pub kind: VirtualDisplayOpKind,
    pub sent_at: Instant,
}

/// 远端安全、音频、显示与编解码开关的 Ack 驱动状态机：
/// 发送后仅登记带时间戳的 `pending_*`，只有收到被控端 `accepted == true` 的真实回执才提交新状态；
/// 若超过 8 秒未收到回执，自动清理挂起态并返回告警，彻底消除永久卡在「等待确认」。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SystemControlAckTracker {
    pub privacy_screen_enabled: bool,
    pub privacy_mode: PrivacyScreenMode,
    pub pending_privacy_screen: Option<PendingControlOp<PrivacyScreenMode>>,
    pub remote_input_locked: bool,
    pub pending_remote_input_lock: Option<PendingControlOp<bool>>,
    pub host_muted: bool,
    pub pending_host_mute: Option<PendingControlOp<bool>>,
    pub mic_passthrough_enabled: bool,
    pub pending_mic_passthrough: Option<PendingControlOp<bool>>,
    pub voice_intercom_enabled: bool,
    pub pending_voice_intercom: Option<PendingControlOp<bool>>,
    pub restore_host_audio: bool,
    pub hardware_codec_enabled: bool,
    pub pending_hardware_codec: Option<PendingControlOp<bool>>,
    pub pending_virtual_display_op: Option<PendingVirtualDisplayOp>,
    pub pending_display_mode: Option<Instant>,
    pub pending_display_scale: Option<Instant>,
}

impl Default for SystemControlAckTracker {
    /// 构造默认会话控制态：安全开关初始关闭，远控结束后默认恢复被控端声音、默认开启硬件编解码。
    fn default() -> Self {
        Self {
            privacy_screen_enabled: false,
            privacy_mode: PrivacyScreenMode::Off,
            pending_privacy_screen: None,
            remote_input_locked: false,
            pending_remote_input_lock: None,
            host_muted: false,
            pending_host_mute: None,
            mic_passthrough_enabled: false,
            pending_mic_passthrough: None,
            voice_intercom_enabled: false,
            pending_voice_intercom: None,
            restore_host_audio: true,
            hardware_codec_enabled: true,
            pending_hardware_codec: None,
            pending_virtual_display_op: None,
            pending_display_mode: None,
            pending_display_scale: None,
        }
    }
}

impl SystemControlAckTracker {
    /// 登记隐私防窥黑屏开关目标态（默认映射到 `BlackoutCurtain` / `Off`），保持布尔入口兼容。
    pub fn begin_privacy_screen(&mut self, target: bool) -> &'static str {
        let mode = if target {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.begin_privacy_mode_at(mode, Instant::now())
    }

    /// 登记精细防窥模式目标态（不提前翻转已确认态），返回等待提示文案。
    pub fn begin_privacy_mode(&mut self, target: PrivacyScreenMode) -> &'static str {
        self.begin_privacy_mode_at(target, Instant::now())
    }

    /// 在指定时间戳登记防窥模式目标态，便于单元测试确定性校验 8 秒超时。
    pub fn begin_privacy_mode_at(
        &mut self,
        target: PrivacyScreenMode,
        now: Instant,
    ) -> &'static str {
        self.pending_privacy_screen = Some(PendingControlOp {
            target,
            sent_at: now,
        });
        match target {
            PrivacyScreenMode::Off => "正在请求关闭防窥模式…",
            PrivacyScreenMode::BlackoutCurtain => "正在请求开启隐私黑屏…",
            PrivacyScreenMode::MonitorPowerOff => "正在请求关闭物理屏…",
        }
    }

    /// 登记锁定远端键鼠目标态（不提前翻转 `remote_input_locked`），返回等待提示文案。
    pub fn begin_lock_remote_input(&mut self, target: bool) -> &'static str {
        self.begin_lock_remote_input_at(target, Instant::now())
    }

    /// 在指定时间戳登记锁定远端键鼠目标态。
    pub fn begin_lock_remote_input_at(&mut self, target: bool, now: Instant) -> &'static str {
        self.pending_remote_input_lock = Some(PendingControlOp {
            target,
            sent_at: now,
        });
        if target {
            "正在请求锁定远端键鼠…"
        } else {
            "正在请求解锁远端键鼠…"
        }
    }

    /// 登记被控端外放静音目标态（不提前翻转 `host_muted`），返回等待提示文案。
    pub fn begin_host_mute(&mut self, target: bool) -> &'static str {
        self.begin_host_mute_at(target, Instant::now())
    }

    /// 在指定时间戳登记被控端外放静音目标态。
    pub fn begin_host_mute_at(&mut self, target: bool, now: Instant) -> &'static str {
        self.pending_host_mute = Some(PendingControlOp {
            target,
            sent_at: now,
        });
        if target {
            "正在请求静音被控端外放…"
        } else {
            "正在请求取消被控端静音…"
        }
    }

    /// 登记虚拟麦克风透传目标态（不提前翻转 `mic_passthrough_enabled`），开启时清理冲突的语音对讲挂起项。
    pub fn begin_mic_passthrough(&mut self, target: bool) -> &'static str {
        self.begin_mic_passthrough_at(target, Instant::now())
    }

    /// 在指定时间戳登记虚拟麦克风透传目标态。
    pub fn begin_mic_passthrough_at(&mut self, target: bool, now: Instant) -> &'static str {
        if target {
            self.pending_voice_intercom = None;
        }
        self.pending_mic_passthrough = Some(PendingControlOp {
            target,
            sent_at: now,
        });
        if target {
            "正在请求开启虚拟麦克风…"
        } else {
            "正在请求关闭虚拟麦克风…"
        }
    }

    /// 登记扬声器语音对讲目标态（不提前翻转 `voice_intercom_enabled`），开启时清理冲突的虚拟麦克风挂起项。
    pub fn begin_voice_intercom(&mut self, target: bool) -> &'static str {
        self.begin_voice_intercom_at(target, Instant::now())
    }

    /// 在指定时间戳登记扬声器语音对讲目标态。
    pub fn begin_voice_intercom_at(&mut self, target: bool, now: Instant) -> &'static str {
        if target {
            self.pending_mic_passthrough = None;
        }
        self.pending_voice_intercom = Some(PendingControlOp {
            target,
            sent_at: now,
        });
        if target {
            "正在请求开启语音对讲…"
        } else {
            "正在请求关闭语音对讲…"
        }
    }

    /// 登记本次会话硬件编解码偏好切换目标态，返回等待提示文案。
    pub fn begin_hardware_codec(&mut self, target: bool) -> &'static str {
        self.begin_hardware_codec_at(target, Instant::now())
    }

    /// 在指定时间戳登记硬件编解码偏好目标态。
    pub fn begin_hardware_codec_at(&mut self, target: bool, now: Instant) -> &'static str {
        self.pending_hardware_codec = Some(PendingControlOp {
            target,
            sent_at: now,
        });
        if target {
            "正在请求启用硬件编解码…"
        } else {
            "正在请求切换为软件编解码…"
        }
    }

    /// 登记虚拟显示器互斥操作进入等待回执状态；若当前已有在途操作则返回 `false` 防止并发冲突。
    pub fn begin_virtual_display_op(&mut self, kind: VirtualDisplayOpKind) -> bool {
        self.begin_virtual_display_op_at(kind, Instant::now())
    }

    /// 在指定时间戳登记虚拟显示器互斥操作；已有挂起操作时保留原发送时间并返回 `false`。
    pub fn begin_virtual_display_op_at(
        &mut self,
        kind: VirtualDisplayOpKind,
        now: Instant,
    ) -> bool {
        if self.pending_virtual_display_op.is_some() {
            return false;
        }
        self.pending_virtual_display_op = Some(PendingVirtualDisplayOp { kind, sent_at: now });
        true
    }

    /// 返回当前在途虚拟显示器操作对应的等待提示文案（无挂起操作时返回 `None`）。
    pub fn virtual_display_wait_message(&self) -> Option<&'static str> {
        self.pending_virtual_display_op.map(|op| match op.kind {
            VirtualDisplayOpKind::CreateExtend => "正在新建虚拟屏，请稍候…",
            VirtualDisplayOpKind::CreateExclusive => "正在切换独占虚拟屏，请稍候…",
            VirtualDisplayOpKind::Remove => "正在移除虚拟显示器，请稍候…",
            VirtualDisplayOpKind::Restore {
                include_resident: true,
            } => "正在清除全部虚拟屏，请稍候…",
            VirtualDisplayOpKind::Restore {
                include_resident: false,
            } => "正在恢复物理显示器，请稍候…",
        })
    }

    /// 清空在途虚拟显示器操作标志（用于断线、换代或离开推流阶段时防止旧请求跨代污染）。
    pub fn clear_virtual_display_op(&mut self) {
        self.pending_virtual_display_op = None;
    }

    /// 登记远端分辨率切换请求进入等待回执状态。
    pub fn begin_display_mode(&mut self) {
        self.pending_display_mode = Some(Instant::now());
    }

    /// 在指定时间戳登记远端分辨率切换请求。
    pub fn begin_display_mode_at(&mut self, now: Instant) {
        self.pending_display_mode = Some(now);
    }

    /// 登记远端缩放比例切换请求进入等待回执状态。
    pub fn begin_display_scale(&mut self) {
        self.pending_display_scale = Some(Instant::now());
    }

    /// 在指定时间戳登记远端缩放比例切换请求。
    pub fn begin_display_scale_at(&mut self, now: Instant) {
        self.pending_display_scale = Some(now);
    }

    /// 返回是否存在任意待被控端确认的系统控制请求（用于按需驱动后台超时巡检）。
    pub const fn has_any_pending(&self) -> bool {
        self.pending_privacy_screen.is_some()
            || self.pending_remote_input_lock.is_some()
            || self.pending_host_mute.is_some()
            || self.pending_mic_passthrough.is_some()
            || self.pending_voice_intercom.is_some()
            || self.pending_hardware_codec.is_some()
            || self.pending_virtual_display_op.is_some()
            || self.pending_display_mode.is_some()
            || self.pending_display_scale.is_some()
    }

    /// 只按各自的发送时间回收请求，旧定时器和无关操作超时都不能提前释放新槽位。
    pub fn expire_stale_pending(&mut self, now: Instant) -> Vec<AckOutcome> {
        let mut outcomes = Vec::new();
        let is_expired =
            |sent_at: Instant| now.saturating_duration_since(sent_at) >= SYSTEM_CONTROL_ACK_TIMEOUT;

        if let Some(op) = self.pending_privacy_screen
            && is_expired(op.sent_at)
        {
            self.pending_privacy_screen = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "被控端防窥模式确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(op) = self.pending_remote_input_lock
            && is_expired(op.sent_at)
        {
            self.pending_remote_input_lock = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "锁定远端键鼠确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(op) = self.pending_host_mute
            && is_expired(op.sent_at)
        {
            self.pending_host_mute = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "被控端静音确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(op) = self.pending_mic_passthrough
            && is_expired(op.sent_at)
        {
            self.pending_mic_passthrough = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "虚拟麦克风确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(op) = self.pending_voice_intercom
            && is_expired(op.sent_at)
        {
            self.pending_voice_intercom = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "语音对讲确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(op) = self.pending_hardware_codec
            && is_expired(op.sent_at)
        {
            self.pending_hardware_codec = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "硬件编解码切换确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(op) = self.pending_virtual_display_op
            && now.saturating_duration_since(op.sent_at) >= VIRTUAL_DISPLAY_ACK_TIMEOUT
        {
            self.pending_virtual_display_op = None;
            let message = match op.kind {
                VirtualDisplayOpKind::CreateExtend => {
                    "新建虚拟屏确认超时（超过 18 秒未响应），请重试"
                }
                VirtualDisplayOpKind::CreateExclusive => {
                    "切换独占虚拟屏确认超时（超过 18 秒未响应），请重试"
                }
                VirtualDisplayOpKind::Remove => {
                    "移除虚拟显示器确认超时（超过 18 秒未响应），请重试"
                }
                VirtualDisplayOpKind::Restore {
                    include_resident: true,
                } => "清除全部虚拟屏确认超时（超过 18 秒未响应），请重试",
                VirtualDisplayOpKind::Restore {
                    include_resident: false,
                } => "恢复物理显示器确认超时（超过 18 秒未响应），请重试",
            };
            outcomes.push(AckOutcome::simple(BannerTone::Error, message));
        }
        if let Some(sent_at) = self.pending_display_mode
            && is_expired(sent_at)
        {
            self.pending_display_mode = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "切换远端分辨率确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(sent_at) = self.pending_display_scale
            && is_expired(sent_at)
        {
            self.pending_display_scale = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "修改远端缩放比例确认超时（超过 8 秒未响应），请重试",
            ));
        }

        outcomes
    }

    /// 断线或换代时清空全部挂起系统控制请求，避免旧会话迟到回执污染新状态。
    pub fn reset_pending(&mut self) {
        self.pending_privacy_screen = None;
        self.pending_remote_input_lock = None;
        self.pending_host_mute = None;
        self.pending_mic_passthrough = None;
        self.pending_voice_intercom = None;
        self.pending_hardware_codec = None;
        self.clear_virtual_display_op();
        self.pending_display_mode = None;
        self.pending_display_scale = None;
    }

    /// 在重连或新会话代次建立时重置全部主机作用域的已提交开关态并清空挂起队列，
    /// 彻底杜绝旧会话的防窥/静音/锁键鼠/麦克风/硬解状态残留到新会话。
    pub fn reset_for_new_session(&mut self) {
        self.privacy_screen_enabled = false;
        self.privacy_mode = PrivacyScreenMode::Off;
        self.host_muted = false;
        self.remote_input_locked = false;
        self.mic_passthrough_enabled = false;
        self.voice_intercom_enabled = false;
        self.hardware_codec_enabled = true;
        self.restore_host_audio = true;
        self.reset_pending();
    }
}
