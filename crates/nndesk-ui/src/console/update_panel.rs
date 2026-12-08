//! 主控制台右下角轻量非阻塞应用更新浮层（对齐 `GMark` 更新面板体验）：
//! - 后台静默检测到新版本（`Available`）或下载校验完成（`ReadyToInstall`）时自动柔和浮出；
//! - 点击「稍后」、右上角关闭按钮或按 `Esc` 仅收起当前阶段浮层，**保留底层更新状态与顶栏「更新」图标**，
//!   点击顶栏「更新」图标可随时再次唤出浮层继续下载或重启安装；
//! - 全部颜色、圆角与字号均取自 `ThemeTokens`，动作按钮统一使用 `gpui_kit` 标准语义 `Button`。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, SharedString,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px, relative,
};

use crate::{
    bridge::{UpdatePhase, UpdateStatusSnapshot},
    console::{
        MainConsoleView,
        settings_update::{
            format_bytes, format_version_tag, run_update_action, summarize_release_notes,
        },
    },
    theme::{ThemeTokens, ui_surface::mono_meta_badge},
};

/// 主控制台轻量更新浮层的可见性与单阶段“稍后”收起记忆状态机。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UpdatePanelUiState {
    open: bool,
    dismissed_token: Option<String>,
}

impl UpdatePanelUiState {
    /// 按初始更新快照构造浮层状态（启动即命中待提示更新且未停留在「设置 → 关于」时自动展开）。
    pub fn from_initial_snapshot(
        snapshot: &UpdateStatusSnapshot,
        suppress_auto_open: bool,
    ) -> Self {
        let mut state = Self::default();
        state.sync_with_snapshot(snapshot, suppress_auto_open);
        state
    }

    /// 返回更新浮层当前是否处于可见展开态。
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// 返回当前已记录的“稍后”阶段抑制令牌（仅用于状态诊断与测试断言）。
    pub fn dismissed_token(&self) -> Option<&str> {
        self.dismissed_token.as_deref()
    }

    /// 计算给定快照对应的阶段幂等令牌（下载阶段故意不包含实时字节数，保证点“后台下载”收起后不被进度刷新重新弹开）。
    pub fn stage_token(snapshot: &UpdateStatusSnapshot) -> Option<String> {
        if !snapshot.has_titlebar_indicator() {
            return None;
        }
        match &snapshot.phase {
            UpdatePhase::Available { version, .. } => {
                Some(format!("available:{}", format_version_tag(version)))
            }
            UpdatePhase::Downloading { version, .. } => {
                Some(format!("downloading:{}", format_version_tag(version)))
            }
            UpdatePhase::ReadyToInstall { version, .. } => {
                Some(format!("ready:{}", format_version_tag(version)))
            }
            UpdatePhase::Installing { version } => {
                Some(format!("installing:{}", format_version_tag(version)))
            }
            UpdatePhase::Error { message } => Some(format!("error:{}", message.trim())),
            UpdatePhase::Idle | UpdatePhase::Checking | UpdatePhase::UpToDate { .. } => None,
        }
    }

    /// 与最新 `UpdateStatusSnapshot` 对齐浮层可见性：
    /// - 无顶栏指示态时彻底收起并清空抑制令牌；
    /// - 同阶段已被用户点「稍后」收起时保持静默，绝不在周期快照刷新中反复弹窗；
    /// - 阶段推进（例如后台下载完成进入 `ReadyToInstall` 或发现更高版本）时自动解除旧令牌并重新浮出提醒。
    pub fn sync_with_snapshot(
        &mut self,
        snapshot: &UpdateStatusSnapshot,
        suppress_auto_open: bool,
    ) {
        let Some(token) = Self::stage_token(snapshot) else {
            self.open = false;
            self.dismissed_token = None;
            return;
        };
        if self.dismissed_token.as_deref() == Some(token.as_str()) {
            self.open = false;
            return;
        }
        self.dismissed_token = None;
        let should_auto_open = matches!(
            snapshot.phase,
            UpdatePhase::Available { .. }
                | UpdatePhase::ReadyToInstall { .. }
                | UpdatePhase::Error { .. }
        );
        if !self.open && !suppress_auto_open && should_auto_open {
            self.open = true;
        }
    }

    /// 用户点击「稍后」、右上角 `×` 或按 `Esc` 收起浮层：记录当前阶段令牌，保留顶栏更新图标常亮可再次点开。
    pub fn dismiss(&mut self, snapshot: &UpdateStatusSnapshot) {
        self.dismissed_token = Self::stage_token(snapshot);
        self.open = false;
    }

    /// 响应顶栏「更新」快捷图标点击：未展开时清除抑制令牌并唤出浮层，已展开时收起浮层。
    pub fn toggle_from_titlebar(&mut self, snapshot: &UpdateStatusSnapshot) {
        if !snapshot.has_titlebar_indicator() {
            self.open = false;
            return;
        }
        if self.open {
            self.dismiss(snapshot);
        } else {
            self.dismissed_token = None;
            self.open = true;
        }
    }
}

/// 渲染主控制台右下角 `360px` 轻量非阻塞应用更新浮层。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> Option<AnyElement> {
    let status = &view.update_status;
    if !view.update_panel.is_open() || !status.has_titlebar_indicator() {
        return None;
    }

    let (header_icon, header_color, title, badge_text) = match &status.phase {
        UpdatePhase::Available {
            version,
            size_bytes,
            ..
        } => (
            IconName::CircleArrowUp,
            theme.accent,
            format!("发现新版本 {}", format_version_tag(version)),
            Some(format_bytes(*size_bytes)),
        ),
        UpdatePhase::Downloading { version, .. } => (
            IconName::Download,
            theme.accent,
            format!("正在下载 {}", format_version_tag(version)),
            None,
        ),
        UpdatePhase::ReadyToInstall { version, .. } => (
            IconName::Shield,
            theme.success,
            format!("更新 {} 已就绪", format_version_tag(version)),
            None,
        ),
        UpdatePhase::Installing { version } => (
            IconName::RotateCw,
            theme.accent,
            format!("正在安装 {}…", format_version_tag(version)),
            None,
        ),
        UpdatePhase::Error { .. } => (
            IconName::CircleAlert,
            theme.danger,
            "应用更新遇到问题".to_owned(),
            None,
        ),
        UpdatePhase::Idle | UpdatePhase::Checking | UpdatePhase::UpToDate { .. } => return None,
    };

    let border_color = if status.is_error() {
        theme.danger
    } else {
        theme.popup_border
    };

    let body = render_panel_body(status, theme);
    let footer = render_panel_footer(status, cx);

    Some(
        div()
            .id("console-update-panel")
            .absolute()
            .right(px(16.0))
            .bottom(px(16.0))
            .w(px(360.0))
            .occlude()
            .p(px(14.0))
            .rounded(theme.radius_panel)
            .border_1()
            .border_color(border_color)
            .bg(theme.popup_surface)
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(7.0))
                            .min_w_0()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(header_color)
                                    .child(Icon::new(header_icon).size(px(15.0))),
                            )
                            .child(
                                div()
                                    .text_size(theme.text_sm)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .truncate()
                                    .child(title),
                            )
                            .when_some(badge_text, |row, text| {
                                row.child(mono_meta_badge(theme, SharedString::from(text)))
                            }),
                    )
                    .child(
                        Button::new("update-panel-close")
                            .ghost()
                            .xsmall()
                            .icon(IconName::X)
                            .tooltip("稍后处理 (Esc)")
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.dismiss_update_panel(cx);
                            })),
                    ),
            )
            .child(body)
            .child(footer)
            .into_any_element(),
    )
}

/// 渲染轻量更新浮层的中部摘要、下载进度条或错误提示。
fn render_panel_body(status: &UpdateStatusSnapshot, theme: ThemeTokens) -> AnyElement {
    match &status.phase {
        UpdatePhase::Available { notes, .. } => {
            let lines = summarize_release_notes(notes);
            let mut col = div().flex().flex_col().gap(px(3.0));
            if lines.is_empty() {
                col = col.child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child("已通过 Ed25519 签名清单校验，下载后将自动校验 SHA-256 完整性。"),
                );
            } else {
                for line in lines {
                    col = col.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(line),
                    );
                }
            }
            if !status.can_self_install {
                let reason = status
                    .manual_update_reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("当前安装形态需前往 GitHub Releases 手动下载安装");
                col = col.child(
                    div()
                        .mt(px(2.0))
                        .text_size(theme.text_xs)
                        .text_color(theme.subtle)
                        .child(reason.to_owned()),
                );
            }
            col.into_any_element()
        }
        UpdatePhase::Downloading {
            received_bytes,
            total_bytes,
            ..
        } => {
            let ratio = if *total_bytes > 0 {
                (*received_bytes as f32 / *total_bytes as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let progress_label = if *total_bytes > 0 {
                let pct = (ratio * 100.0).round() as u32;
                format!(
                    "{} / {} · {}%",
                    format_bytes(*received_bytes),
                    format_bytes(*total_bytes),
                    pct
                )
            } else {
                format!("已下载 {}", format_bytes(*received_bytes))
            };
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(theme.text_xs)
                        .text_color(theme.accent)
                        .child(progress_label),
                )
                .child(
                    div()
                        .h(px(6.0))
                        .w_full()
                        .rounded_full()
                        .bg(theme.hover)
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(ratio))
                                .rounded_full()
                                .bg(theme.accent),
                        ),
                )
                .into_any_element()
        }
        UpdatePhase::ReadyToInstall { notes, .. } => {
            let mut col = div().flex().flex_col().gap(px(3.0)).child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.foreground)
                    .child("已通过 Ed25519 验签与 SHA-256 校验，重启后即刻完成升级。"),
            );
            for line in summarize_release_notes(notes).into_iter().take(2) {
                col = col.child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(line),
                );
            }
            col.into_any_element()
        }
        UpdatePhase::Installing { .. } => div()
            .text_size(theme.text_xs)
            .text_color(theme.muted)
            .child("正在应用更新载荷并请求优雅退出当前实例…")
            .into_any_element(),
        UpdatePhase::Error { message } => {
            let text = if message.trim().is_empty() {
                "检查或下载更新失败，请稍后重试或前往发布页手动下载。"
            } else {
                message.trim()
            };
            div()
                .text_size(theme.text_xs)
                .text_color(theme.danger)
                .child(text.to_owned())
                .into_any_element()
        }
        UpdatePhase::Idle | UpdatePhase::Checking | UpdatePhase::UpToDate { .. } => {
            div().into_any_element()
        }
    }
}

/// 渲染轻量更新浮层底部操作栏：左侧安静直达「更新详情」，右侧呈现当前阶段主次动作。
fn render_panel_footer(
    status: &UpdateStatusSnapshot,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let detail_btn = Button::new("update-panel-open-about")
        .ghost()
        .small()
        .label("更新详情")
        .on_click(cx.listener(|view, _, _, cx| {
            view.open_about_settings_tab(cx);
        }));

    let right_actions = match &status.phase {
        UpdatePhase::Available { .. } if status.can_self_install => div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("update-panel-later")
                    .ghost()
                    .small()
                    .label("稍后")
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.dismiss_update_panel(cx);
                    })),
            )
            .child(
                Button::new("update-panel-download")
                    .primary()
                    .small()
                    .icon(IconName::Download)
                    .label("下载更新")
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.download_update();
                        run_update_action(view, res, cx);
                    })),
            ),
        UpdatePhase::Available { .. } => div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("update-panel-later-manual")
                    .ghost()
                    .small()
                    .label("稍后")
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.dismiss_update_panel(cx);
                    })),
            )
            .child(
                Button::new("update-panel-open-releases")
                    .primary()
                    .small()
                    .icon(IconName::ArrowRight)
                    .label("前往发布页")
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.open_releases_page();
                        run_update_action(view, res, cx);
                    })),
            ),
        UpdatePhase::Downloading { .. } => div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("update-panel-background")
                    .ghost()
                    .small()
                    .label("后台下载")
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.dismiss_update_panel(cx);
                    })),
            )
            .child(
                Button::new("update-panel-cancel")
                    .small()
                    .icon(IconName::X)
                    .label("取消下载")
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.cancel_update_download();
                        run_update_action(view, res, cx);
                    })),
            ),
        UpdatePhase::ReadyToInstall { .. } => div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("update-panel-later-ready")
                    .ghost()
                    .small()
                    .label("稍后")
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.dismiss_update_panel(cx);
                    })),
            )
            .child(
                Button::new("update-panel-install")
                    .primary()
                    .small()
                    .icon(IconName::RotateCw)
                    .label("重启并安装")
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.install_update_and_restart();
                        run_update_action(view, res, cx);
                    })),
            ),
        UpdatePhase::Installing { .. } => div().flex().items_center().child(
            Button::new("update-panel-installing")
                .primary()
                .small()
                .disabled(true)
                .icon(IconName::RotateCw)
                .label("正在安装并重启…"),
        ),
        UpdatePhase::Error { .. } => div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("update-panel-manual-dl")
                    .ghost()
                    .small()
                    .label("发布页")
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.open_releases_page();
                        run_update_action(view, res, cx);
                    })),
            )
            .child(
                Button::new("update-panel-retry")
                    .small()
                    .icon(IconName::RefreshCw)
                    .label("重试检查")
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.check_for_updates();
                        run_update_action(view, res, cx);
                    })),
            ),
        UpdatePhase::Idle | UpdatePhase::Checking | UpdatePhase::UpToDate { .. } => div(),
    };

    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(detail_btn)
        .child(right_actions)
        .into_any_element()
}
