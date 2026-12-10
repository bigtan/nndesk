//! 设置页「关于」分页内的应用内签名自更新卡片：展示当前版本、Ed25519 验签与 SHA-256 校验状态、
//! 检查更新、发现新版本与统一命名的「前往发布页」入口；下载/安装/错误态拆离至 `settings_update_progress.rs`。
//!
//! 严禁引入 `tokio`、`std::fs`、`std::process` 或直接网络调用，所有更新动作均通过 `UiAppBridge` 委派。
//!
//! @author kongweiguang

#[path = "settings_update_progress.rs"]
mod progress;

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};

pub(crate) use self::progress::{format_bytes, summarize_release_notes};
use self::progress::{
    render_downloading_body, render_error_body, render_installing_body,
    render_ready_to_install_body,
};
use crate::{
    bridge::UpdatePhase,
    console::{MainConsoleView, NoticeKind},
    theme::{
        ThemeTokens,
        ui_surface::{mono_meta_badge, panel_card, section_header},
    },
};

/// 跳转官方 GitHub Releases 页面的全仓统一按钮文案，消除各状态碎片化命名。
pub(crate) const RELEASE_PAGE_BUTTON_LABEL: &str = "前往发布页";

/// 渲染「关于」分页内的应用内签名自更新卡片，依据 `UpdateStatusSnapshot` 状态机展示对应信息与操作。
pub(crate) fn render_update_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let status = &view.update_status;
    let current_version = format_version_tag(&status.current_version);
    let body = if !status.configured {
        render_unconfigured_body(status.unavailable_reason.as_deref(), theme, cx)
    } else {
        match &status.phase {
            UpdatePhase::Idle => render_idle_or_up_to_date_body(None, theme, cx),
            UpdatePhase::UpToDate { checked_at } => {
                render_idle_or_up_to_date_body(Some(checked_at.as_str()), theme, cx)
            }
            UpdatePhase::Checking => render_checking_body(theme),
            UpdatePhase::Available {
                version,
                release_tag,
                notes,
                published_at,
                size_bytes,
            } => render_available_body(
                AvailableUpdateView {
                    version,
                    release_tag,
                    notes,
                    published_at,
                    size_bytes: *size_bytes,
                    can_self_install: status.can_self_install,
                    manual_update_reason: status.manual_update_reason.as_deref(),
                },
                theme,
                cx,
            ),
            UpdatePhase::Downloading {
                version,
                received_bytes,
                total_bytes,
            } => render_downloading_body(version, *received_bytes, *total_bytes, theme, cx),
            UpdatePhase::ReadyToInstall {
                version,
                release_tag,
                notes,
            } => render_ready_to_install_body(version, release_tag, notes, theme, cx),
            UpdatePhase::Installing { version } => render_installing_body(version, theme),
            UpdatePhase::Error { message } => render_error_body(message, theme, cx),
        }
    };

    panel_card(theme)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(div().flex_1().min_w_0().child(section_header(
                    theme,
                    "应用更新",
                    Some(SharedString::from("Ed25519 签名清单 · SHA-256 完整性校验")),
                )))
                .child(mono_meta_badge(
                    theme,
                    SharedString::from(format!("当前版本 {current_version}")),
                )),
        )
        .child(body)
        .into_any_element()
}

/// 渲染未配置更新信任根时的只读说明与手动前往 GitHub Releases 的入口按钮。
fn render_unconfigured_body(
    unavailable_reason: Option<&str>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let reason = unavailable_reason
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("当前构建未配置更新信任根，请前往 GitHub Releases 获取新版本")
        .to_owned();

    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(theme.radius_ctrl)
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(theme.muted)
                        .child(Icon::new(IconName::Info).size(px(14.0))),
                )
                .child(
                    div()
                        .min_w_0()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(reason),
                ),
        )
        .child(
            div().flex().items_center().gap(px(8.0)).child(
                Button::new("settings-update-open-releases-unconfigured")
                    .small()
                    .icon(IconName::ArrowRight)
                    .label(RELEASE_PAGE_BUTTON_LABEL)
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.open_releases_page();
                        run_update_action(view, res, cx);
                    })),
            ),
        )
        .into_any_element()
}

/// 渲染空闲或已是最新版本态：展示最新确认文案（含上次检查时间）、`检查更新` 与 `前往发布页`。
fn render_idle_or_up_to_date_body(
    checked_at: Option<&str>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let checked_time = checked_at.map(str::trim).filter(|text| !text.is_empty());
    let (icon, icon_color, status_text) = match checked_time {
        Some(ts) => (
            IconName::CircleCheck,
            theme.success,
            format!("当前已是最新版本 · 检查于 {ts}"),
        ),
        None => (
            IconName::Shield,
            theme.muted,
            "点击“检查更新”获取最新版本并自动校验官方签名清单".to_owned(),
        ),
    };

    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.0))
                .min_w_0()
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(icon_color)
                        .child(Icon::new(icon).size(px(14.0))),
                )
                .child(
                    div()
                        .min_w_0()
                        .text_size(theme.text_xs)
                        .text_color(if checked_time.is_some() {
                            theme.foreground
                        } else {
                            theme.muted
                        })
                        .child(status_text),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .flex_shrink_0()
                .child(
                    Button::new("settings-update-check")
                        .small()
                        .icon(IconName::RefreshCw)
                        .label("检查更新")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.check_for_updates();
                            run_update_action(view, res, cx);
                        })),
                )
                .child(
                    Button::new("settings-update-open-releases")
                        .ghost()
                        .small()
                        .label(RELEASE_PAGE_BUTTON_LABEL)
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.open_releases_page();
                            run_update_action(view, res, cx);
                        })),
                ),
        )
        .into_any_element()
}

/// 渲染检查更新进行中状态：显示禁用态 `正在检查…` 按钮防止重复发起请求。
fn render_checking_body(theme: ThemeTokens) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child("正在拉取官方签名更新清单并校验版本元数据…"),
        )
        .child(
            Button::new("settings-update-checking")
                .small()
                .disabled(true)
                .icon(IconName::RefreshCw)
                .label("正在检查…"),
        )
        .into_any_element()
}

/// `UpdatePhase::Available` 视图渲染参数集合，收口版本元数据与当前安装形态能力。
struct AvailableUpdateView<'a> {
    version: &'a str,
    release_tag: &'a str,
    notes: &'a str,
    published_at: &'a str,
    size_bytes: u64,
    can_self_install: bool,
    manual_update_reason: Option<&'a str>,
}

/// 渲染发现新版本高亮提示区：按 `can_self_install` 决定展示“下载更新”或“前往发布页”引导。
fn render_available_body(
    info: AvailableUpdateView<'_>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let version_tag = format_version_tag(info.version);
    let size_label = format_bytes(info.size_bytes);
    let published = info.published_at.trim();
    let tag_trimmed = info.release_tag.trim();
    let meta_suffix = if !published.is_empty() {
        format!("发布于 {published}")
    } else if !tag_trimmed.is_empty() && tag_trimmed != version_tag {
        tag_trimmed.to_owned()
    } else {
        "已通过 Ed25519 签名清单校验".to_owned()
    };

    let note_lines = summarize_release_notes(info.notes);
    let mut notes_box = div().flex().flex_col().gap(px(2.0));
    if note_lines.is_empty() {
        notes_box = notes_box.child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child("包含稳定性与性能优化，下载完成后将自动校验 SHA-256 摘要。"),
        );
    } else {
        for line in note_lines {
            notes_box = notes_box.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(line),
            );
        }
    }

    let action_row = if info.can_self_install {
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(
                Button::new("settings-update-download")
                    .primary()
                    .small()
                    .icon(IconName::Download)
                    .label("下载更新")
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.download_update();
                        run_update_action(view, res, cx);
                    })),
            )
            .child(
                Button::new("settings-update-open-releases-avail")
                    .ghost()
                    .small()
                    .label(RELEASE_PAGE_BUTTON_LABEL)
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.open_releases_page();
                        run_update_action(view, res, cx);
                    })),
            )
    } else {
        let manual_hint = info
            .manual_update_reason
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("当前安装形态不支持应用内自动覆盖，请前往 GitHub Releases 手动下载安装");
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(theme.radius_ctrl)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(theme.muted)
                            .child(Icon::new(IconName::Info).size(px(14.0))),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(manual_hint.to_owned()),
                    ),
            )
            .child(
                div().flex().items_center().gap(px(8.0)).child(
                    Button::new("settings-update-open-releases-manual")
                        .primary()
                        .small()
                        .icon(IconName::ArrowRight)
                        .label(RELEASE_PAGE_BUTTON_LABEL)
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.open_releases_page();
                            run_update_action(view, res, cx);
                        })),
                ),
            )
    };

    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .px(px(12.0))
                .py(px(10.0))
                .rounded(theme.radius_ctrl)
                .border_1()
                .border_color(theme.accent)
                .bg(theme.accent_soft)
                .flex()
                .flex_col()
                .gap(px(6.0))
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
                                .gap(px(8.0))
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(theme.text_sm)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.foreground)
                                        .child(format!("发现新版本 {version_tag}")),
                                )
                                .child(mono_meta_badge(theme, SharedString::from(size_label))),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(theme.text_xs)
                                .text_color(theme.subtle)
                                .child(meta_suffix),
                        ),
                )
                .child(notes_box),
        )
        .child(action_row)
        .into_any_element()
}

/// 在点击更新动作后立即同步桥接状态快照与浮层可见性；失败时通过底部错误轻提示反馈并刷新界面。
pub(crate) fn run_update_action(
    view: &mut MainConsoleView,
    result: Result<(), String>,
    cx: &mut Context<MainConsoleView>,
) {
    view.update_status = view.bridge.update_status();
    let suppress_auto_open = view.is_viewing_about_settings();
    view.update_panel
        .sync_with_snapshot(&view.update_status, suppress_auto_open);
    if view.update_panel.take_up_to_date_notice() {
        view.show_notice(NoticeKind::Success, "当前已是最新版本", cx);
    }
    if let Err(err) = result {
        view.show_notice(NoticeKind::Error, err, cx);
    }
    cx.notify();
}

/// 将版本号规范化为单 `v` 前缀标签，统一委托应用层规范化逻辑避免重复实现。
pub(crate) fn format_version_tag(version: &str) -> String {
    nndesk_application::normalize_version_tag(version)
}
