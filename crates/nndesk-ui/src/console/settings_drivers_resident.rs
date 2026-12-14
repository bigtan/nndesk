//! 设置页「驱动」分页的常驻虚拟显示器配置与一键清空渲染子模块（拆离自 `settings_drivers_view.rs` 保持 `<500` 行）。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, SharedString,
    assets::IconName,
    component::{Disableable as _, Sizable as _, button::Button, switch::Switch},
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::VirtualDisplayDriverSummary,
    console::{
        MainConsoleView,
        settings_drivers::{
            DriverActionTarget, DriverBusyState, RESIDENT_DISPLAY_COUNT_OPTIONS,
            RESIDENT_DISPLAY_RESOLUTION_PRESETS, should_show_purge_virtual_displays_action,
        },
        settings_drivers_actions::trigger_purge_all_virtual_displays,
        settings_tabs::{choice_button, setting_row},
    },
    theme::ThemeTokens,
};

/// 渲染「虚拟显示器驱动」卡片内的常驻虚拟显示器配置组、断线保留晋升开关与全量清空按钮。
pub(super) fn render_resident_virtual_display_section(
    view: &MainConsoleView,
    display: &VirtualDisplayDriverSummary,
    local_busy: Option<&DriverBusyState>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let resident_cfg = view.ui_prefs.resident_virtual_display.normalized();
    let keep_on_disconnect = view.ui_prefs.keep_virtual_displays_on_disconnect;
    let purge_busy = local_busy
        .and_then(|busy| busy.label_for(DriverActionTarget::PurgeVirtualDisplays))
        .is_some();
    let any_busy = local_busy.is_some();

    let resident_switch = Switch::new("settings-resident-virtual-display-enabled")
        .checked(resident_cfg.enabled)
        .on_click(cx.listener(|view, checked: &bool, _window, cx| {
            let enabled = *checked;
            view.commit_ui_prefs_change(
                |p| {
                    let mut next = p.resident_virtual_display.normalized();
                    next.enabled = enabled;
                    p.resident_virtual_display = next;
                },
                cx,
            );
        }))
        .into_any_element();

    let keep_switch = Switch::new("settings-keep-virtual-displays-on-disconnect")
        .checked(keep_on_disconnect)
        .on_click(cx.listener(|view, checked: &bool, _window, cx| {
            let enabled = *checked;
            view.commit_ui_prefs_change(|p| p.keep_virtual_displays_on_disconnect = enabled, cx);
        }))
        .into_any_element();

    let show_purge = should_show_purge_virtual_displays_action(
        display.readiness,
        resident_cfg.enabled,
        keep_on_disconnect,
    );

    let mut section = div().flex().flex_col().gap(px(12.0)).child(setting_row(
        "常驻虚拟显示器",
        "开启后宿主机独立维持常驻虚拟显示器，不受远控会话断开或应用重启影响",
        true,
        theme,
        resident_switch,
    ));

    if resident_cfg.enabled {
        let mut count_row = div().flex().items_center().gap(px(6.0));
        for count in RESIDENT_DISPLAY_COUNT_OPTIONS {
            count_row = count_row.child(choice_button(
                format!("settings-resident-vd-count-{count}"),
                match count {
                    1 => "1 块",
                    2 => "2 块",
                    _ => "3 块",
                },
                resident_cfg.count == count,
                theme,
                cx.listener(move |view, _, _, cx| {
                    view.commit_ui_prefs_change(
                        |p| {
                            let mut next = p.resident_virtual_display.normalized();
                            next.count = count;
                            p.resident_virtual_display = next.normalized();
                        },
                        cx,
                    );
                }),
            ));
        }

        let mut res_row = div().flex().flex_wrap().items_center().gap(px(6.0));
        for (idx, (width, height, refresh_hz, label)) in
            RESIDENT_DISPLAY_RESOLUTION_PRESETS.into_iter().enumerate()
        {
            let active = resident_cfg.width == width && resident_cfg.height == height;
            res_row = res_row.child(choice_button(
                SharedString::from(format!("settings-resident-vd-res-{idx}")),
                label,
                active,
                theme,
                cx.listener(move |view, _, _, cx| {
                    view.commit_ui_prefs_change(
                        |p| {
                            let mut next = p.resident_virtual_display.normalized();
                            next.width = width;
                            next.height = height;
                            next.refresh_hz = refresh_hz;
                            p.resident_virtual_display = next.normalized();
                        },
                        cx,
                    );
                }),
            ));
        }

        section = section
            .child(setting_row(
                "常驻虚拟屏数量",
                "宿主机同时保持在线的常驻虚拟显示器数量（1～3 块）",
                true,
                theme,
                count_row.into_any_element(),
            ))
            .child(setting_row(
                "常驻分辨率预设",
                "新建常驻虚拟显示器默认使用的桌面分辨率（60Hz）",
                true,
                theme,
                res_row.into_any_element(),
            ));
    }

    section = section.child(setting_row(
        "断开远控后保留虚拟显示器",
        "开启后远控断开时将临时虚拟屏自动晋升为常驻虚拟屏，供下次重连继续使用",
        true,
        theme,
        keep_switch,
    ));

    if show_purge {
        let purge_btn = Button::new("settings-purge-all-virtual-displays")
            .small()
            .disabled(any_busy)
            .icon(IconName::Trash)
            .label(if purge_busy {
                "正在清空…"
            } else {
                "立即清空全部虚拟屏"
            })
            .on_click(cx.listener(|view, _, window, cx| {
                trigger_purge_all_virtual_displays(view, window, cx);
            }))
            .into_any_element();
        section = section.child(setting_row(
            "清空虚拟显示器",
            "立即卸载宿主机上全部受管虚拟屏（含常驻与临时虚拟屏，不影响物理屏与外部虚拟屏）",
            true,
            theme,
            purge_btn,
        ));
    }

    section.into_any_element()
}
