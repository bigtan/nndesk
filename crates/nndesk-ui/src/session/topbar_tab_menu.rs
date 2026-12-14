//! 远程会话顶栏显示器页签右键上下文菜单渲染子模块（拆离自 `topbar_tabs.rs` 以保持单文件 `< 500` 行）。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, MouseButton, assets::IconName, component::tooltip::Tooltip, div,
    prelude::*, px,
};

use crate::{
    session::{RemoteSessionView, capabilities::BannerTone, topbar::VirtualCloseButtonState},
    theme::{
        ThemeTokens,
        ui_popup::{menu_item_row, popup_divider, popup_surface},
    },
};

/// 页签右键上下文菜单渲染参数包，避免长参数列表并保持调用点自解释。
pub(super) struct TabContextMenuSpec {
    pub display_id: u16,
    pub multi_display: bool,
    pub is_detached: bool,
    pub close_state: VirtualCloseButtonState,
    pub is_super_screen: bool,
    pub is_resident: bool,
}

/// 渲染页签右键上下文菜单：支持拆分为独立副屏窗口、合并回主窗口及受能力/生命周期约束的虚拟屏移除。
pub(super) fn render_tab_context_menu(
    spec: TabContextMenuSpec,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let TabContextMenuSpec {
        display_id,
        multi_display,
        is_detached,
        close_state,
        is_super_screen,
        is_resident,
    } = spec;
    let mut panel = popup_surface(theme, px(208.0));

    if multi_display {
        if is_detached {
            panel = panel.child(
                menu_item_row(
                    "tab-ctx-merge",
                    theme,
                    IconName::Columns2,
                    "合并回主窗口",
                    None,
                    false,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.close_topbar_popovers();
                    view.merge_display_to_main_window(display_id, cx);
                    view.dismiss_menus_restoring_capture(window, cx);
                })),
            );
        } else {
            panel = panel.child(
                menu_item_row(
                    "tab-ctx-detach",
                    theme,
                    IconName::SquareArrowOutUpRight,
                    "拆分为独立副屏窗口",
                    None,
                    false,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.close_topbar_popovers();
                    view.detach_display_to_window(display_id, cx);
                    view.dismiss_menus_restoring_capture(window, cx);
                })),
            );
        }
    } else {
        panel = panel.child(
            menu_item_row(
                "tab-ctx-single-hint",
                theme,
                IconName::Info,
                "新建虚拟屏后可多屏分窗",
                None,
                false,
                false,
            )
            .opacity(0.6)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|view, _, window, cx| {
                view.dismiss_menus_restoring_capture(window, cx);
                view.show_banner_with_tone(
                    BannerTone::Info,
                    "当前仅 1 块屏幕，点击右侧 [+] 新建扩展虚拟屏后即可拆分为独立副屏窗口",
                    cx,
                );
            })),
        );
    }

    if close_state.visible {
        let close_label = if is_super_screen {
            "退出独占虚拟屏"
        } else if is_resident {
            "移除此常驻虚拟屏"
        } else {
            "销毁此虚拟屏"
        };
        let close_tip = close_state.tooltip;
        let close_item = if close_state.enabled {
            menu_item_row(
                "tab-ctx-destroy-vd",
                theme,
                IconName::Trash,
                close_label,
                None,
                false,
                true,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |view, _, window, cx| {
                view.dismiss_menus_restoring_capture(window, cx);
                if is_super_screen {
                    view.restore_physical_displays(false, window, cx);
                } else {
                    view.remove_virtual_display(display_id, window, cx);
                }
            }))
            .into_any_element()
        } else {
            menu_item_row(
                "tab-ctx-destroy-vd",
                theme,
                IconName::Trash,
                close_label,
                Some("不可移除".into()),
                false,
                false,
            )
            .opacity(0.48)
            .cursor_not_allowed()
            .tooltip(move |window, cx| Tooltip::new(close_tip).build(window, cx))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |view, _, window, cx| {
                view.dismiss_menus_restoring_capture(window, cx);
                view.show_banner_with_tone(BannerTone::Info, close_tip, cx);
            }))
            .into_any_element()
        };
        panel = panel.child(popup_divider(theme)).child(close_item);
    }

    div()
        .id("session-tab-context-popover")
        .occlude()
        .pt(px(4.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(panel)
        .into_any_element()
}
