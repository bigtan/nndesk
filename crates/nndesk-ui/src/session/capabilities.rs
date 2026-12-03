//! 远端平台能力判定、系统控制 Ack 真实状态机（零假成功）与本机物理屏规格解析。
//!
//! 全部能力判定与回执状态转换均保持为无 UI 依赖的纯函数/纯结构体，便于外置单元测试完整覆盖。
//!
//! @author kongweiguang

use nndesk_application::{
    HostPlatformCapabilities, RemotePowerAction, SystemControlKind, ViewerSessionSnapshot,
    ports::media::VirtualDisplaySpec,
};
use nndesk_domain::{AccessMode, CursorMode, DeviceOs, SessionPhase};

use crate::{
    bridge::{SessionCommandBridge, SystemControlAck},
    session::{
        input_bridge::InputBridge,
        video_canvas::{ScaleMode, ViewportGeometry},
    },
};

/// 控制中心与安全快捷卡片受远端平台能力矩阵门控的功能分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum SessionFeature {
    PrivacyScreen,
    LockRemoteInput,
    HostMute,
    VirtualDisplay,
    CtrlAltDel,
    SystemAudio,
    Clipboard,
}

/// 单项远控功能的启用决策与可读中文灰显原因。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControlCapabilityDecision {
    pub enabled: bool,
    pub disabled_reason: Option<String>,
}

impl ControlCapabilityDecision {
    /// 构造可用状态决策。
    pub const fn allowed() -> Self {
        Self {
            enabled: true,
            disabled_reason: None,
        }
    }

    /// 构造禁用状态决策及面向用户的清晰中文原因。
    pub fn disabled(reason: impl Into<String>) -> Self {
        Self {
            enabled: false,
            disabled_reason: Some(reason.into()),
        }
    }
}

/// 将 `DeviceOs` 格式化为面向终端用户的中文/通用系统名称。
pub const fn remote_os_display_name(os: Option<DeviceOs>) -> &'static str {
    match os {
        Some(DeviceOs::Windows) => "Windows",
        Some(DeviceOs::MacOs) => "macOS",
        Some(DeviceOs::Linux) => "Linux",
        Some(DeviceOs::Unknown) | None => "当前远端设备",
    }
}

/// 根据远端 `HostInfo` 下发的 `remote_os` 与 `remote_capabilities` 判定单项功能是否可用。
///
/// 在 `capabilities` 尚未到达（例如旧版本被控端）时返回可用，避免误封；
/// 一旦收到明确能力矩阵，严格按真实能力灰显并给出明确可读中文说明。
pub fn evaluate_feature_capability(
    feature: SessionFeature,
    remote_os: Option<DeviceOs>,
    capabilities: Option<&HostPlatformCapabilities>,
) -> ControlCapabilityDecision {
    let Some(caps) = capabilities else {
        return ControlCapabilityDecision::allowed();
    };
    let os_name = remote_os_display_name(remote_os);
    let missing_hint = if caps.missing_permissions.is_empty() {
        String::new()
    } else {
        format!("（缺少权限：{}）", caps.missing_permissions.join("、"))
    };

    match feature {
        SessionFeature::PrivacyScreen if !caps.supports_privacy_screen => {
            ControlCapabilityDecision::disabled(format!(
                "{os_name} 被控端暂不支持隐私防窥黑屏{missing_hint}"
            ))
        }
        SessionFeature::LockRemoteInput if !caps.supports_lock_input => {
            ControlCapabilityDecision::disabled(format!(
                "{os_name} 被控端暂不支持锁定本地键鼠{missing_hint}"
            ))
        }
        SessionFeature::HostMute if !caps.supports_host_mute => {
            ControlCapabilityDecision::disabled(format!(
                "{os_name} 被控端暂不支持远程静音外放{missing_hint}"
            ))
        }
        SessionFeature::VirtualDisplay if !caps.supports_virtual_display => {
            ControlCapabilityDecision::disabled(format!(
                "{os_name} 被控端未启用虚拟显示器，暂不支持超级屏"
            ))
        }
        SessionFeature::CtrlAltDel if !caps.supports_ctrl_alt_del => {
            ControlCapabilityDecision::disabled(format!(
                "{os_name} 被控端不支持 Ctrl+Alt+Del 安全组合键"
            ))
        }
        SessionFeature::SystemAudio if !caps.supports_system_audio => {
            ControlCapabilityDecision::disabled(format!(
                "{os_name} 被控端未就绪系统音频采集{missing_hint}"
            ))
        }
        SessionFeature::Clipboard if !caps.supports_clipboard => {
            ControlCapabilityDecision::disabled(format!("{os_name} 被控端未启用双向剪贴板同步"))
        }
        _ => ControlCapabilityDecision::allowed(),
    }
}

/// 轻状态反馈条语义色级别：区分普通等待、成功确认与失败告警。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BannerTone {
    #[default]
    Info,
    Success,
    Error,
}

/// 系统控制指令收到真实 `SystemControlAck` 后的状态推进结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AckOutcome {
    pub tone: BannerTone,
    pub message: String,
    pub virtual_display_accepted: bool,
    pub displays_restored: bool,
}

/// 远端安全与电源开关的 Ack 驱动状态机：发送后仅登记 `pending_*`，
/// 只有收到被控端 `accepted == true` 的真实回执才提交新状态，彻底消除假成功。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SystemControlAckTracker {
    pub privacy_screen_enabled: bool,
    pub pending_privacy_screen: Option<bool>,
    pub remote_input_locked: bool,
    pub pending_remote_input_lock: Option<bool>,
    pub host_muted: bool,
    pub pending_host_mute: Option<bool>,
    pub pending_virtual_display: bool,
    pub pending_restore_displays: bool,
}

impl SystemControlAckTracker {
    /// 登记隐私防窥黑屏目标态（不提前翻转 `privacy_screen_enabled`），返回等待提示文案。
    pub fn begin_privacy_screen(&mut self, target: bool) -> &'static str {
        self.pending_privacy_screen = Some(target);
        if target {
            "正在请求开启隐私防窥黑屏…"
        } else {
            "正在请求关闭隐私防窥黑屏…"
        }
    }

    /// 登记锁定远端键鼠目标态（不提前翻转 `remote_input_locked`），返回等待提示文案。
    pub fn begin_lock_remote_input(&mut self, target: bool) -> &'static str {
        self.pending_remote_input_lock = Some(target);
        if target {
            "正在请求锁定远端键鼠…"
        } else {
            "正在请求解锁远端键鼠…"
        }
    }

    /// 登记被控端外放静音目标态（不提前翻转 `host_muted`），返回等待提示文案。
    pub fn begin_host_mute(&mut self, target: bool) -> &'static str {
        self.pending_host_mute = Some(target);
        if target {
            "正在请求静音被控端外放…"
        } else {
            "正在请求取消被控端静音…"
        }
    }

    /// 登记虚拟显示器或恢复物理显示器请求进入等待回执状态。
    pub fn begin_virtual_display(&mut self) {
        self.pending_virtual_display = true;
    }

    /// 登记恢复物理显示器拓扑请求进入等待回执状态。
    pub fn begin_restore_displays(&mut self) {
        self.pending_restore_displays = true;
    }

    /// 消费一条来自被控端的 `ControlMessage::SystemControlAck` 回执，按 `accepted` 真值提交或丢弃挂起态。
    pub fn apply_ack(&mut self, ack: &SystemControlAck) -> AckOutcome {
        let custom_detail = ack
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        match ack.action {
            SystemControlKind::PrivacyScreen => {
                let target = self.pending_privacy_screen.take();
                if ack.accepted {
                    let committed = target.unwrap_or(!self.privacy_screen_enabled);
                    self.privacy_screen_enabled = committed;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if committed {
                            "隐私防窥黑屏已开启".to_owned()
                        } else {
                            "隐私防窥黑屏已关闭".to_owned()
                        }
                    });
                    AckOutcome {
                        tone: BannerTone::Success,
                        message: msg,
                        virtual_display_accepted: false,
                        displays_restored: false,
                    }
                } else {
                    let msg = custom_detail
                        .map(|d| format!("隐私防窥黑屏操作失败：{d}"))
                        .unwrap_or_else(|| "被控端拒绝切换隐私防窥黑屏".to_owned());
                    AckOutcome {
                        tone: BannerTone::Error,
                        message: msg,
                        virtual_display_accepted: false,
                        displays_restored: false,
                    }
                }
            }
            SystemControlKind::LockRemoteInput => {
                let target = self.pending_remote_input_lock.take();
                if ack.accepted {
                    let committed = target.unwrap_or(!self.remote_input_locked);
                    self.remote_input_locked = committed;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if committed {
                            "已锁定远端键鼠".to_owned()
                        } else {
                            "已解锁远端键鼠".to_owned()
                        }
                    });
                    AckOutcome {
                        tone: BannerTone::Success,
                        message: msg,
                        virtual_display_accepted: false,
                        displays_restored: false,
                    }
                } else {
                    let msg = custom_detail
                        .map(|d| format!("锁定远端键鼠失败：{d}"))
                        .unwrap_or_else(|| "被控端拒绝切换键鼠锁定".to_owned());
                    AckOutcome {
                        tone: BannerTone::Error,
                        message: msg,
                        virtual_display_accepted: false,
                        displays_restored: false,
                    }
                }
            }
            SystemControlKind::MuteHostAudio => {
                let target = self.pending_host_mute.take();
                if ack.accepted {
                    let committed = target.unwrap_or(!self.host_muted);
                    self.host_muted = committed;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if committed {
                            "已静音被控端外放".to_owned()
                        } else {
                            "已取消被控端静音".to_owned()
                        }
                    });
                    AckOutcome {
                        tone: BannerTone::Success,
                        message: msg,
                        virtual_display_accepted: false,
                        displays_restored: false,
                    }
                } else {
                    let msg = custom_detail
                        .map(|d| format!("被控端静音切换失败：{d}"))
                        .unwrap_or_else(|| "被控端拒绝切换静音状态".to_owned());
                    AckOutcome {
                        tone: BannerTone::Error,
                        message: msg,
                        virtual_display_accepted: false,
                        displays_restored: false,
                    }
                }
            }
            SystemControlKind::VirtualDisplay => {
                self.pending_virtual_display = false;
                if ack.accepted {
                    AckOutcome {
                        tone: BannerTone::Success,
                        message: custom_detail.unwrap_or("超级屏虚拟显示器已启用").to_owned(),
                        virtual_display_accepted: true,
                        displays_restored: false,
                    }
                } else {
                    AckOutcome {
                        tone: BannerTone::Error,
                        message: custom_detail
                            .map(|d| format!("启用超级屏失败：{d}"))
                            .unwrap_or_else(|| "被控端不支持或拒绝创建虚拟显示器".to_owned()),
                        virtual_display_accepted: false,
                        displays_restored: false,
                    }
                }
            }
            SystemControlKind::RestoreDisplays => {
                self.pending_restore_displays = false;
                if ack.accepted {
                    AckOutcome {
                        tone: BannerTone::Success,
                        message: custom_detail.unwrap_or("已恢复物理显示器拓扑").to_owned(),
                        virtual_display_accepted: false,
                        displays_restored: true,
                    }
                } else {
                    AckOutcome {
                        tone: BannerTone::Error,
                        message: custom_detail
                            .map(|d| format!("恢复物理显示器失败：{d}"))
                            .unwrap_or_else(|| "被控端未能恢复物理显示器拓扑".to_owned()),
                        virtual_display_accepted: false,
                        displays_restored: false,
                    }
                }
            }
            SystemControlKind::PowerAction(power) => {
                let action_label = match power {
                    RemotePowerAction::LockScreen => "远端锁屏",
                    RemotePowerAction::SignOut => "注销远端会话",
                    RemotePowerAction::Restart => "重启远端设备",
                    RemotePowerAction::Shutdown => "关闭远端设备",
                    RemotePowerAction::SendCtrlAltDel => "发送 Ctrl+Alt+Del",
                };
                if ack.accepted {
                    AckOutcome {
                        tone: BannerTone::Success,
                        message: custom_detail
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("被控端已执行：{action_label}")),
                        virtual_display_accepted: false,
                        displays_restored: false,
                    }
                } else {
                    AckOutcome {
                        tone: BannerTone::Error,
                        message: custom_detail
                            .map(|d| format!("{action_label}失败：{d}"))
                            .unwrap_or_else(|| format!("被控端拒绝执行：{action_label}")),
                        virtual_display_accepted: false,
                        displays_restored: false,
                    }
                }
            }
        }
    }

    /// 在断线或会话代次切换时清空所有未确认挂起状态，避免旧会话状态串扰。
    pub fn reset_pending(&mut self) {
        self.pending_privacy_screen = None;
        self.pending_remote_input_lock = None;
        self.pending_host_mute = None;
        self.pending_virtual_display = false;
        self.pending_restore_displays = false;
    }
}

/// 解析本机物理显示器规格：优先消费桥接注入的真实显示器规格，其次由窗口逻辑尺寸 × DPI 倍率推算，
/// 彻底替换历史硬编码的 `2560×1440@144Hz`。
pub fn resolve_local_display_spec(
    bridge_spec: Option<VirtualDisplaySpec>,
    display_logical_size: Option<(f32, f32)>,
    scale_factor: f32,
    refresh_hz: Option<u16>,
) -> VirtualDisplaySpec {
    if let Some(spec) = bridge_spec
        && spec.width >= 640
        && spec.height >= 480
    {
        return VirtualDisplaySpec {
            width: spec.width,
            height: spec.height,
            refresh_hz: spec.refresh_hz.clamp(30, 360),
            make_primary: true,
        };
    }

    let sf = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let (width, height) = display_logical_size
        .and_then(|(w, h)| {
            if w.is_finite() && h.is_finite() && w >= 320.0 && h >= 240.0 {
                let pw = (w * sf).round().clamp(640.0, 7680.0) as u32;
                let ph = (h * sf).round().clamp(480.0, 4320.0) as u32;
                Some((pw, ph))
            } else {
                None
            }
        })
        .unwrap_or((1920, 1080));

    let hz = refresh_hz.unwrap_or(60).clamp(30, 360);
    VirtualDisplaySpec {
        width,
        height,
        refresh_hz: hz,
        make_primary: true,
    }
}

/// 判定是否允许在画布上叠加 0ms 远端硬件光标所需的无窗口纯状态参数。
#[derive(Clone, Copy, Debug)]
pub struct CustomCursorGateInput {
    pub supports_local_cursor_hiding: bool,
    pub is_streaming: bool,
    pub cursor_mode: CursorMode,
    pub cursor_overlay_active: bool,
    pub has_blocking_overlay: bool,
    pub canvas_size: Option<(f32, f32)>,
    pub pointer_canvas: Option<(f32, f32)>,
    pub remote_resolution: (u32, u32),
    pub scale_mode: ScaleMode,
    pub window_scale_factor: f32,
    pub native_scroll: (f32, f32),
}

/// 判定当前会话状态是否应叠加 0ms 远端硬件光标并隐藏冗余本地系统光标。
///
/// 首要守卫：当宿主机不支持可靠隐藏本地系统光标（`supports_local_cursor_hiding == false`）时，
/// 即使收到 `CursorShapeUpdate` 且指针位于画布有效区域内也必须返回 `false`，彻底杜绝双光标。
pub fn evaluate_custom_cursor_render(input: CustomCursorGateInput) -> bool {
    if !input.supports_local_cursor_hiding
        || !input.is_streaming
        || input.cursor_mode != CursorMode::DesktopLocal
        || !input.cursor_overlay_active
        || input.has_blocking_overlay
    {
        return false;
    }
    let (Some((width, height)), Some(pointer)) = (input.canvas_size, input.pointer_canvas) else {
        return false;
    };
    let geometry = ViewportGeometry::new_with_scale_factor(
        width,
        height,
        input.remote_resolution.0,
        input.remote_resolution.1,
        input.scale_mode,
        input.window_scale_factor,
    );
    let geometry = if input.scale_mode == ScaleMode::NativeOneToOne {
        geometry.with_native_scroll(input.native_scroll)
    } else {
        geometry
    };
    geometry.map_to_normalized(pointer.0, pointer.1).is_some()
}

/// 将最新会话快照与桥接当前的 `MacKeyMapping` 热同步至 `InputBridge`。
///
/// 供 `RemoteSessionView::apply_snapshot()` 复用，确保用户在设置页切换跨平台按键映射后，
/// 已打开的远控会话无需重连即可立即生效。
pub fn sync_input_bridge_from_snapshot(
    input_bridge: &mut InputBridge,
    bridge: &dyn SessionCommandBridge,
    snapshot: &ViewerSessionSnapshot,
    effective_access_mode: AccessMode,
    capture_system_combos: bool,
) {
    input_bridge.set_remote_os(snapshot.remote_os);
    input_bridge.set_mac_key_mapping(bridge.mac_key_mapping());
    let should_capture = snapshot.phase == SessionPhase::Streaming
        && effective_access_mode == AccessMode::FullControl
        && capture_system_combos;
    input_bridge.set_capturing(should_capture);
}

/// 判定窗口 DPI 缩放因子是否发生超过阈值的变化，避免 60/144fps `render()` 热路径每帧枚举显示器。
pub fn should_refresh_local_display_spec(
    previous_scale_factor: f32,
    current_scale_factor: f32,
) -> bool {
    (previous_scale_factor - current_scale_factor).abs() > 0.001
}
