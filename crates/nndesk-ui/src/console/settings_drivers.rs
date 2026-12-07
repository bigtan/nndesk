//! 设置页「常规」分页内的「虚拟外设与驱动」卡片：极简展示本机虚拟显示器与虚拟麦克风驱动的实时就绪状态，
//! 并按就绪度提供单一明确主动作（一键安装驱动、启用 Steam 虚拟声卡、获取 VB-Cable 与刷新）。
//!
//! 严守 `xtask` 架构边界与 GPUI Kit Design Guides：零原始 hex、零嵌套卡片、零 `tokio`/`std::fs`/`std::process`，
//! 所有驱动探测、安装与外链跳转均经 `UiAppBridge` 在后台执行。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Context,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::{
        DriverReadiness, PeripheralDriverSnapshot, VirtualAudioDriverSummary,
        VirtualDisplayDriverSummary,
    },
    console::{MainConsoleView, NoticeKind, settings_tabs::setting_row},
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, section_header},
    },
};

/// 驱动设置卡片当前进行中的维护目标，按行隔离禁用与加载文案，避免单行操作误伤另一行。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DriverActionTarget {
    VirtualDisplay,
    VirtualAudio,
    Refresh,
}

/// 本地进行中的驱动维护状态（明确目标行 + 面向用户的加载文案）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DriverBusyState {
    pub target: DriverActionTarget,
    pub label: String,
}

impl DriverBusyState {
    /// 构造指定目标行的进行中状态，供 UI 精确驱动该行的禁用态与进度文案。
    pub fn new(target: DriverActionTarget, label: impl Into<String>) -> Self {
        Self {
            target,
            label: label.into(),
        }
    }

    /// 仅当当前忙碌目标覆盖指定行（自身行或全局 `Refresh`）时返回有效提示文案。
    pub fn label_for(&self, row: DriverActionTarget) -> Option<&str> {
        let applies = self.target == row || self.target == DriverActionTarget::Refresh;
        applies
            .then_some(self.label.trim())
            .filter(|text| !text.is_empty())
    }
}

/// 虚拟显示器驱动行右侧动作决策，纯数据模型便于单元测试覆盖全部就绪组合。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DisplayDriverAction {
    /// 后台维护操作进行中，禁用按钮并展示进行中文案。
    Busy(String),
    /// 未安装且随包存在可用驱动，展示主按钮「一键安装驱动」。
    InstallBundled,
    /// 驱动已存在但权限受限且随包具备修复条件，展示主按钮「一键修复驱动」。
    RepairBundled,
    /// 未安装或权限受限且无随包驱动，但存在官方安全下载链接，展示「获取虚拟屏驱动」并附轻量刷新按钮。
    OpenDownloadPage(String),
    /// 已就绪或无可用安装/下载出口，展示低调「刷新」按钮。
    Refresh,
    /// 当前平台不支持虚拟显示器驱动管理，隐藏无效动作。
    None,
}

/// 虚拟麦克风驱动行右侧动作决策，纯数据模型便于单元测试覆盖全部就绪组合。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioDriverAction {
    /// 后台维护操作进行中，禁用按钮并展示进行中文案。
    Busy(String),
    /// 检测到本机已安装 Steam 官方 WHQL 驱动，展示「启用 Steam 虚拟声卡」。
    EnableSteamAudio,
    /// 未检测到 Steam 且具备官方 VB-Cable 链接，展示「获取 VB-Cable」并附轻量刷新按钮。
    OpenVbCable(String),
    /// 已就绪或暂无外部链接，仅展示低调「刷新」按钮。
    RefreshOnly,
    /// 当前平台不支持虚拟麦克风驱动管理，隐藏无效动作。
    None,
}

/// 将虚拟显示器驱动摘要格式化为克制、无重复前缀的实时状态说明文案。
pub fn format_virtual_display_status(summary: &VirtualDisplayDriverSummary) -> String {
    let label = summary.driver_label.trim();
    let detail = summary.detail.trim();
    match summary.readiness {
        DriverReadiness::Ready => {
            if !label.is_empty() && !label.starts_with("已就绪") {
                format!("已就绪 · {label}")
            } else if !detail.is_empty() {
                detail.to_owned()
            } else {
                "已就绪".to_owned()
            }
        }
        DriverReadiness::NeedsInstall => {
            if detail.is_empty() {
                "未安装 · 启用后可使用超级屏与无头远控".to_owned()
            } else if detail.starts_with("未安装") {
                detail.to_owned()
            } else {
                format!("未安装 · {detail}")
            }
        }
        DriverReadiness::ActionAvailable => {
            if !detail.is_empty() {
                detail.to_owned()
            } else if !label.is_empty() {
                format!("可修复 · {label}")
            } else {
                "可一键安装或修复虚拟显示器驱动".to_owned()
            }
        }
        DriverReadiness::Unsupported => {
            if !detail.is_empty() {
                detail.to_owned()
            } else {
                "当前平台暂不支持内置虚拟显示器驱动".to_owned()
            }
        }
    }
}

/// 将虚拟麦克风驱动摘要格式化为克制、无重复前缀的实时状态说明文案；
/// `Ready` 态优先保留 `detail` 中的完整采集设备名（如 `已就绪 · VB-Cable（CABLE Output）`），不再丢弃括号信息。
pub fn format_virtual_audio_status(summary: &VirtualAudioDriverSummary) -> String {
    let label = summary.driver_label.trim();
    let detail = summary.detail.trim();
    match summary.readiness {
        DriverReadiness::Ready => {
            if !detail.is_empty() {
                if detail.starts_with("已就绪") {
                    detail.to_owned()
                } else {
                    format!("已就绪 · {detail}")
                }
            } else if !label.is_empty() && !label.starts_with("已就绪") {
                format!("已就绪 · {label}")
            } else if !label.is_empty() {
                label.to_owned()
            } else {
                "已就绪".to_owned()
            }
        }
        DriverReadiness::ActionAvailable => {
            if !detail.is_empty() {
                detail.to_owned()
            } else if summary.can_enable_steam_audio {
                "检测到本机 Steam 驱动 · 可一键启用虚拟声卡".to_owned()
            } else {
                "可一键启用虚拟麦克风驱动".to_owned()
            }
        }
        DriverReadiness::NeedsInstall => {
            if detail.is_empty() {
                "未配置 · 仅可使用扬声器对讲".to_owned()
            } else if detail.starts_with("未配置") || detail.starts_with("未安装") {
                detail.to_owned()
            } else {
                format!("未配置 · {detail}")
            }
        }
        DriverReadiness::Unsupported => {
            if !detail.is_empty() {
                detail.to_owned()
            } else {
                "当前平台暂不支持虚拟麦克风驱动管理".to_owned()
            }
        }
    }
}

/// 依据快照与按行隔离的本地操作态解析虚拟显示器驱动行的单一动作。
///
/// 设计取舍：无随包 VDD 时不再退化成孤立的「刷新」按钮，而是与 VB-Cable 行对称提供「获取虚拟屏驱动」外链入口；
/// `ActionAvailable`（含权限受限）且有随包时提供「一键修复驱动」入口。
pub fn resolve_display_driver_action(
    snapshot: &PeripheralDriverSnapshot,
    local_busy: Option<&DriverBusyState>,
) -> DisplayDriverAction {
    if let Some(busy) = active_busy_label(snapshot, local_busy, DriverActionTarget::VirtualDisplay)
    {
        return DisplayDriverAction::Busy(busy);
    }
    let display = &snapshot.virtual_display;
    match display.readiness {
        DriverReadiness::Ready => DisplayDriverAction::Refresh,
        DriverReadiness::NeedsInstall => {
            if display.can_install_bundled {
                DisplayDriverAction::InstallBundled
            } else if let Some(url) = non_empty_url(display.download_url.as_deref()) {
                DisplayDriverAction::OpenDownloadPage(url.to_owned())
            } else {
                DisplayDriverAction::Refresh
            }
        }
        DriverReadiness::ActionAvailable => {
            if display.can_install_bundled {
                DisplayDriverAction::RepairBundled
            } else if let Some(url) = non_empty_url(display.download_url.as_deref()) {
                DisplayDriverAction::OpenDownloadPage(url.to_owned())
            } else {
                DisplayDriverAction::Refresh
            }
        }
        DriverReadiness::Unsupported => DisplayDriverAction::None,
    }
}

/// 依据快照与按行隔离的本地操作态解析虚拟麦克风驱动行的动作。
pub fn resolve_audio_driver_action(
    snapshot: &PeripheralDriverSnapshot,
    local_busy: Option<&DriverBusyState>,
) -> AudioDriverAction {
    if let Some(busy) = active_busy_label(snapshot, local_busy, DriverActionTarget::VirtualAudio) {
        return AudioDriverAction::Busy(busy);
    }
    let audio = &snapshot.virtual_audio;
    match audio.readiness {
        DriverReadiness::Ready => AudioDriverAction::RefreshOnly,
        DriverReadiness::NeedsInstall | DriverReadiness::ActionAvailable => {
            if audio.can_enable_steam_audio {
                AudioDriverAction::EnableSteamAudio
            } else if let Some(url) = non_empty_url(audio.vb_cable_url.as_deref()) {
                AudioDriverAction::OpenVbCable(url.to_owned())
            } else {
                AudioDriverAction::RefreshOnly
            }
        }
        DriverReadiness::Unsupported => AudioDriverAction::None,
    }
}

/// 提取非空裁剪后的外部驱动链接。
fn non_empty_url(url: Option<&str>) -> Option<&str> {
    url.map(str::trim).filter(|u| !u.is_empty())
}

/// 提取当前针对指定行生效的进行中动作提示文案（本地按行态优先；本地另一行忙碌时不误伤本行）。
fn active_busy_label(
    snapshot: &PeripheralDriverSnapshot,
    local_busy: Option<&DriverBusyState>,
    row: DriverActionTarget,
) -> Option<String> {
    if let Some(busy) = local_busy {
        return busy.label_for(row).map(str::to_owned);
    }
    snapshot
        .busy_action
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// 渲染设置页「常规」中的「虚拟外设与驱动」卡片：仅保留虚拟显示器与虚拟麦克风两行核心配置及必要错误条。
pub(crate) fn render_drivers_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let snapshot = &view.peripheral_drivers;
    let local_busy = view.peripheral_driver_busy.as_ref();
    let display_status = format_virtual_display_status(&snapshot.virtual_display);
    let audio_status = format_virtual_audio_status(&snapshot.virtual_audio);
    let display_action = resolve_display_driver_action(snapshot, local_busy);
    let audio_action = resolve_audio_driver_action(snapshot, local_busy);
    let last_error = snapshot
        .last_error
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);

    let display_control = render_display_action_control(display_action, cx);
    let audio_control = render_audio_action_control(audio_action, cx);

    panel_card(theme)
        .child(section_header(theme, "虚拟外设与驱动", None))
        .child(setting_row(
            "虚拟显示器驱动",
            display_status,
            true,
            theme,
            display_control,
        ))
        .child(setting_row(
            "虚拟麦克风驱动",
            audio_status,
            false,
            theme,
            audio_control,
        ))
        .when_some(last_error, |card, err| {
            card.child(render_driver_error_bar(err, theme))
        })
        .into_any_element()
}

/// 渲染虚拟显示器驱动行右侧的单一动作控件（一键安装、一键修复、获取驱动 + 轻量刷新、或低调刷新）。
fn render_display_action_control(
    action: DisplayDriverAction,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    match action {
        DisplayDriverAction::Busy(label) => Button::new("settings-driver-display-busy")
            .small()
            .disabled(true)
            .icon(IconName::RefreshCw)
            .label(label)
            .into_any_element(),
        DisplayDriverAction::InstallBundled => Button::new("settings-driver-display-install")
            .primary()
            .small()
            .icon(IconName::Download)
            .label("一键安装驱动")
            .on_click(cx.listener(|view, _, _, cx| {
                trigger_install_virtual_display_driver(view, false, cx);
            }))
            .into_any_element(),
        DisplayDriverAction::RepairBundled => Button::new("settings-driver-display-repair")
            .primary()
            .small()
            .icon(IconName::Wrench)
            .label("一键修复驱动")
            .on_click(cx.listener(|view, _, _, cx| {
                trigger_install_virtual_display_driver(view, true, cx);
            }))
            .into_any_element(),
        DisplayDriverAction::OpenDownloadPage(url) => div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("settings-driver-display-download")
                    .small()
                    .icon(IconName::SquareArrowOutUpRight)
                    .label("获取虚拟屏驱动")
                    .on_click(cx.listener(move |view, _, _, cx| {
                        trigger_open_driver_url(
                            view,
                            url.clone(),
                            "已打开虚拟显示器驱动官方页面，安装完成后请点击刷新",
                            cx,
                        );
                    })),
            )
            .child(
                Button::new("settings-driver-display-download-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .tooltip("刷新驱动状态")
                    .on_click(cx.listener(|view, _, _, cx| {
                        trigger_refresh_peripheral_drivers(view, cx);
                    })),
            )
            .into_any_element(),
        DisplayDriverAction::Refresh => Button::new("settings-driver-display-refresh")
            .ghost()
            .small()
            .icon(IconName::RefreshCw)
            .label("刷新")
            .on_click(cx.listener(|view, _, _, cx| {
                trigger_refresh_peripheral_drivers(view, cx);
            }))
            .into_any_element(),
        DisplayDriverAction::None => div().into_any_element(),
    }
}

/// 渲染虚拟麦克风驱动行右侧动作控件（Steam 启用、VB-Cable 获取 + 轻量刷新、或低调刷新）。
fn render_audio_action_control(
    action: AudioDriverAction,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    match action {
        AudioDriverAction::Busy(label) => Button::new("settings-driver-audio-busy")
            .small()
            .disabled(true)
            .icon(IconName::RefreshCw)
            .label(label)
            .into_any_element(),
        AudioDriverAction::EnableSteamAudio => Button::new("settings-driver-audio-steam")
            .primary()
            .small()
            .icon(IconName::Volume2)
            .label("启用 Steam 虚拟声卡")
            .on_click(cx.listener(|view, _, _, cx| {
                trigger_enable_steam_virtual_audio(view, cx);
            }))
            .into_any_element(),
        AudioDriverAction::OpenVbCable(url) => div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("settings-driver-audio-vbcable")
                    .small()
                    .icon(IconName::SquareArrowOutUpRight)
                    .label("获取 VB-Cable")
                    .on_click(cx.listener(move |view, _, _, cx| {
                        trigger_open_driver_url(
                            view,
                            url.clone(),
                            "已打开 VB-Cable 官方页面，安装完成后请点击刷新",
                            cx,
                        );
                    })),
            )
            .child(
                Button::new("settings-driver-audio-vbcable-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .tooltip("刷新驱动状态")
                    .on_click(cx.listener(|view, _, _, cx| {
                        trigger_refresh_peripheral_drivers(view, cx);
                    })),
            )
            .into_any_element(),
        AudioDriverAction::RefreshOnly => Button::new("settings-driver-audio-refresh")
            .ghost()
            .small()
            .icon(IconName::RefreshCw)
            .label("刷新")
            .on_click(cx.listener(|view, _, _, cx| {
                trigger_refresh_peripheral_drivers(view, cx);
            }))
            .into_any_element(),
        AudioDriverAction::None => div().into_any_element(),
    }
}

/// 渲染低调语义错误提示条，仅使用 `ThemeTokens::danger` 语义色反馈最近一次驱动维护失败原因。
fn render_driver_error_bar(error_text: String, theme: ThemeTokens) -> AnyElement {
    div()
        .px(px(10.0))
        .py(px(8.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(theme.danger)
        .bg(theme.background)
        .flex()
        .items_center()
        .gap(px(8.0))
        .child(
            div()
                .flex_shrink_0()
                .text_color(theme.danger)
                .child(Icon::new(IconName::CircleAlert).size(px(14.0))),
        )
        .child(
            div()
                .min_w_0()
                .text_size(theme.text_xs)
                .text_color(theme.danger)
                .child(error_text),
        )
        .into_any_element()
}

/// 在后台线程刷新本机虚拟外设驱动快照并即时更新视图，失败时展示语义错误条与底部通知。
pub(crate) fn trigger_refresh_peripheral_drivers(
    view: &mut MainConsoleView,
    cx: &mut Context<MainConsoleView>,
) {
    if view.peripheral_driver_busy.is_some() {
        return;
    }
    view.peripheral_driver_busy = Some(DriverBusyState::new(
        DriverActionTarget::Refresh,
        "正在刷新…",
    ));
    cx.notify();

    let bridge = Arc::clone(&view.bridge);
    cx.spawn(async move |this, cx| {
        let result = cx
            .background_executor()
            .spawn(async move { bridge.refresh_peripheral_drivers() })
            .await;
        let _ = this.update(cx, |view, cx| {
            view.peripheral_driver_busy = None;
            match result {
                Ok(snapshot) => {
                    view.peripheral_drivers = snapshot;
                    view.show_notice(NoticeKind::Info, "已刷新虚拟外设驱动状态", cx);
                }
                Err(err) => {
                    view.peripheral_drivers.last_error = Some(err.clone());
                    view.show_notice(NoticeKind::Error, err, cx);
                }
            }
        });
    })
    .detach();
}

/// 在后台线程触发随包虚拟显示器驱动一键安装或修复；完成后直接读取桥接已刷新的缓存快照，避免重复全量探测。
pub(crate) fn trigger_install_virtual_display_driver(
    view: &mut MainConsoleView,
    is_repair: bool,
    cx: &mut Context<MainConsoleView>,
) {
    if view.peripheral_driver_busy.is_some() {
        return;
    }
    view.peripheral_driver_busy = Some(DriverBusyState::new(
        DriverActionTarget::VirtualDisplay,
        if is_repair {
            "正在修复…"
        } else {
            "正在安装…"
        },
    ));
    view.peripheral_drivers.last_error = None;
    view.show_notice(
        NoticeKind::Info,
        if is_repair {
            "正在修复虚拟显示器驱动…"
        } else {
            "正在安装虚拟显示器驱动…"
        },
        cx,
    );

    let bridge = Arc::clone(&view.bridge);
    cx.spawn(async move |this, cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                let outcome = bridge.install_virtual_display_driver();
                let snapshot = bridge.peripheral_driver_snapshot();
                (outcome, snapshot)
            })
            .await;
        let _ = this.update(cx, |view, cx| {
            view.peripheral_driver_busy = None;
            let (outcome, mut snapshot) = result;
            match outcome {
                Ok(msg) => {
                    snapshot.last_error = None;
                    view.peripheral_drivers = snapshot;
                    view.show_notice(NoticeKind::Success, msg, cx);
                }
                Err(err) => {
                    snapshot.last_error = Some(err.clone());
                    view.peripheral_drivers = snapshot;
                    view.show_notice(NoticeKind::Error, err, cx);
                }
            }
        });
    })
    .detach();
}

/// 在后台线程启用本机 Steam 官方 WHQL 虚拟音频驱动；完成后直接读取桥接已刷新的缓存快照，避免重复全量探测。
pub(crate) fn trigger_enable_steam_virtual_audio(
    view: &mut MainConsoleView,
    cx: &mut Context<MainConsoleView>,
) {
    if view.peripheral_driver_busy.is_some() {
        return;
    }
    view.peripheral_driver_busy = Some(DriverBusyState::new(
        DriverActionTarget::VirtualAudio,
        "正在启用…",
    ));
    view.peripheral_drivers.last_error = None;
    view.show_notice(NoticeKind::Info, "正在启用 Steam 虚拟声卡…", cx);

    let bridge = Arc::clone(&view.bridge);
    cx.spawn(async move |this, cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                let outcome = bridge.enable_steam_virtual_audio();
                let snapshot = bridge.peripheral_driver_snapshot();
                (outcome, snapshot)
            })
            .await;
        let _ = this.update(cx, |view, cx| {
            view.peripheral_driver_busy = None;
            let (outcome, mut snapshot) = result;
            match outcome {
                Ok(msg) => {
                    snapshot.last_error = None;
                    view.peripheral_drivers = snapshot;
                    view.show_notice(NoticeKind::Success, msg, cx);
                }
                Err(err) => {
                    snapshot.last_error = Some(err.clone());
                    view.peripheral_drivers = snapshot;
                    view.show_notice(NoticeKind::Error, err, cx);
                }
            }
        });
    })
    .detach();
}

/// 通过桥接安全打开外部驱动官方下载页，失败时在卡片错误条与通知栏清晰提示。
pub(crate) fn trigger_open_driver_url(
    view: &mut MainConsoleView,
    url: String,
    success_notice: &'static str,
    cx: &mut Context<MainConsoleView>,
) {
    match view.bridge.open_external_driver_url(&url) {
        Ok(()) => {
            view.peripheral_drivers.last_error = None;
            view.show_notice(NoticeKind::Info, success_notice, cx);
        }
        Err(err) => {
            view.peripheral_drivers.last_error = Some(err.clone());
            view.show_notice(NoticeKind::Error, err, cx);
        }
    }
}
