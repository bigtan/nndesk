//! 主控制台业务动作与状态协调方法：导航切换、快照刷新、无阻塞终端/文件传输/端口映射调度。
//!
//! 设置自动保存与自定义中继切换拆分至 `console/actions_settings.rs`，保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use gpui_kit::Context;
use nndesk_domain::{AccessMode, Device, DeviceId, StreamProfile};

pub use super::actions_settings::relay_policy_matches_url;
use crate::{
    bridge::SessionLaunchRequest,
    console::{
        ConsoleNav, ConsoleNotice, MainConsoleView, NoticeKind,
        controlled_view::reconcile_controlled_nav_transition, modals::ConsoleModal,
    },
};

impl MainConsoleView {
    /// 解析退出「设置 / 账号 / 本机被控中」后的安全回退页面（设备已删除时自动回落首台设备或「开始协助」）。
    pub(crate) fn resolve_fallback_nav(&self) -> ConsoleNav {
        match self.last_non_settings_nav {
            ConsoleNav::Device(id) if self.devices.iter().any(|d| d.id == id) => {
                ConsoleNav::Device(id)
            }
            ConsoleNav::AllDevices | ConsoleNav::QuickAssist | ConsoleNav::Favorites => {
                self.last_non_settings_nav
            }
            _ => self
                .devices
                .first()
                .map(|device| ConsoleNav::Device(device.id))
                .unwrap_or(ConsoleNav::QuickAssist),
        }
    }

    /// 静默刷新设备、mDNS 发现、入站被控会话、权限状态、协助票据/PIN、设置修订号、账号、更新与文件/端口快照。
    ///
    /// 设计约束：逐项做变更比对（diff-gate），仅当至少一项展示态数据发生实质变化时才调用 `cx.notify()`，
    /// 杜绝后台常驻主控台窗口在无变化轮询周期内反复触发 Metal/DX12 GPU 重绘。
    pub fn refresh_snapshots(&mut self, cx: &mut Context<Self>) {
        let mut ui_changed = false;

        let next_node_status = self.bridge.local_node_status();
        if next_node_status != self.node_status {
            self.node_status = next_node_status;
            ui_changed = true;
        }
        let next_perm = self.bridge.platform_permission_state();
        if next_perm != self.permission_state {
            self.permission_state = next_perm;
            ui_changed = true;
        }
        let next_ticket = self.bridge.local_share_ticket();
        if next_ticket != self.share_ticket {
            self.share_ticket = next_ticket;
            ui_changed = true;
        }
        let next_pin = self.bridge.local_temporary_pin();
        if next_pin != self.temporary_pin {
            self.temporary_pin = next_pin;
            ui_changed = true;
        }
        let persisted_settings = self.bridge.settings();
        if persisted_settings.revision != self.settings_committed_revision {
            self.settings_committed_revision = persisted_settings.revision;
            self.allow_remote_assist = persisted_settings.access_policy.allow_incoming;
            self.settings_draft = persisted_settings;
            ui_changed = true;
        }
        let next_devices = self.bridge.devices();
        if next_devices != self.devices {
            self.devices = next_devices;
            ui_changed = true;
        }
        let next_lan_peers = self.bridge.discovered_lan_peers();
        if next_lan_peers != self.lan_peers {
            self.lan_peers = next_lan_peers;
            ui_changed = true;
        }
        let was_controllers_empty = self.incoming_controllers.is_empty();
        let next_controllers = self.bridge.incoming_controllers();
        let now_controllers_empty = next_controllers.is_empty();
        if next_controllers != self.incoming_controllers {
            self.incoming_controllers = next_controllers;
            ui_changed = true;
        }
        let next_transfers = self.bridge.transfers();
        if next_transfers != self.transfers {
            self.transfers = next_transfers;
            ui_changed = true;
        }
        let pf_target = match self.active_modal {
            Some(ConsoleModal::PortForward { device_id }) => device_id
                .or_else(|| self.selected_device().map(|d| d.id))
                .or_else(|| self.devices.first().map(|d| d.id)),
            _ => self
                .port_forward_drawer_device_id
                .or_else(|| self.selected_device().map(|d| d.id)),
        };
        let next_pf_rules = match pf_target {
            Some(id) => self.bridge.port_forward_rules_for(id),
            None => self.bridge.port_forward_rules(),
        };
        if next_pf_rules != self.port_forward_rules {
            self.port_forward_rules = next_pf_rules;
            ui_changed = true;
        }
        let next_account = self.bridge.account_snapshot();
        if next_account != self.account_snapshot {
            self.account_snapshot = next_account;
            ui_changed = true;
        }
        let next_update = self.bridge.update_status();
        let update_changed = next_update != self.update_status;
        if update_changed {
            self.update_status = next_update;
            ui_changed = true;
        }
        let suppress_update_panel = self.is_viewing_about_settings();
        let panel_was_open = self.update_panel.is_open();
        self.update_panel
            .sync_with_snapshot(&self.update_status, suppress_update_panel);
        if self.update_panel.is_open() != panel_was_open {
            ui_changed = true;
        }
        if self.update_panel.take_up_to_date_notice() {
            self.show_notice(NoticeKind::Success, "当前已是最新版本", cx);
            ui_changed = true;
        }
        let next_host_service = self.bridge.host_service_status();
        if next_host_service != self.host_service_status {
            self.host_service_status = next_host_service;
            ui_changed = true;
        }
        if self.peripheral_driver_busy.is_none() {
            let mut next_drivers = self.bridge.peripheral_driver_snapshot();
            let preserve_error = next_drivers.last_error.is_none()
                && self.peripheral_drivers.last_error.is_some()
                && next_drivers.virtual_display == self.peripheral_drivers.virtual_display
                && next_drivers.virtual_audio == self.peripheral_drivers.virtual_audio;
            let changed = next_drivers.virtual_display != self.peripheral_drivers.virtual_display
                || next_drivers.virtual_audio != self.peripheral_drivers.virtual_audio;
            if preserve_error {
                next_drivers.last_error = self.peripheral_drivers.last_error.clone();
            }
            if next_drivers != self.peripheral_drivers {
                self.peripheral_drivers = next_drivers;
                ui_changed = true;
            }
            if changed {
                self.driver_selects_dirty = true;
            }
        }
        if let ConsoleNav::Device(id) = self.active_nav
            && !self.devices.iter().any(|item| item.id == id)
        {
            self.active_nav = self
                .devices
                .first()
                .map(|device| ConsoleNav::Device(device.id))
                .unwrap_or(ConsoleNav::QuickAssist);
            ui_changed = true;
        }
        if was_controllers_empty
            && !now_controllers_empty
            && !matches!(
                self.active_nav,
                ConsoleNav::Settings | ConsoleNav::Account | ConsoleNav::BeingControlled
            )
        {
            self.last_non_settings_nav = self.active_nav;
        }
        let fallback = self.resolve_fallback_nav();
        let (next_nav, next_dismissed) = reconcile_controlled_nav_transition(
            was_controllers_empty,
            now_controllers_empty,
            self.active_nav,
            self.active_modal.is_some(),
            self.controlled_view_dismissed,
            fallback,
        );
        if next_nav != self.active_nav || next_dismissed != self.controlled_view_dismissed {
            self.active_nav = next_nav;
            self.controlled_view_dismissed = next_dismissed;
            ui_changed = true;
        }
        if ui_changed {
            cx.notify();
        }
    }

    /// 按指定设备 ID 刷新端口映射规则列表（未指定时回退全局规则列表）。
    pub(crate) fn refresh_port_forward_rules_for(&mut self, device_id: Option<DeviceId>) {
        self.port_forward_rules = match device_id {
            Some(id) => self.bridge.port_forward_rules_for(id),
            None => self.bridge.port_forward_rules(),
        };
    }

    /// 切换导航目标并收起残留的设备上下文浮层与右侧抽屉；进入账号、设置或被控页前记住原页面便于二次切回。
    pub fn select_nav(&mut self, nav: ConsoleNav, cx: &mut Context<Self>) {
        let is_transient = matches!(
            nav,
            ConsoleNav::Settings | ConsoleNav::Account | ConsoleNav::BeingControlled
        );
        if !is_transient {
            self.last_non_settings_nav = nav;
        } else if !matches!(
            self.active_nav,
            ConsoleNav::Settings | ConsoleNav::Account | ConsoleNav::BeingControlled
        ) {
            self.last_non_settings_nav = self.active_nav;
        }
        self.active_nav = nav;
        if nav == ConsoleNav::QuickAssist {
            self.permission_state = self.bridge.platform_permission_state();
        } else if nav == ConsoleNav::Settings && self.peripheral_driver_busy.is_none() {
            self.peripheral_drivers = self.bridge.peripheral_driver_snapshot();
            self.driver_selects_dirty = true;
            if self.settings_tab == crate::console::settings_view::SettingsTab::Drivers {
                self.pending_driver_silent_refresh = true;
            }
        }
        if self.is_viewing_about_settings() && self.update_panel.is_open() {
            self.update_panel.dismiss(&self.update_status);
        }
        self.device_menu_open = false;
        self.more_actions_open = false;
        self.file_drawer_open = false;
        self.port_forward_drawer_open = false;
        self.confirming_cancel_transfer = None;
        cx.notify();
    }

    /// 供会话控制中心「配置快捷键」跨窗直达主控台「设置 → 键盘」分页，同时收起残留弹窗并归还控制台焦点。
    pub fn open_keyboard_settings_tab(&mut self, cx: &mut Context<Self>) {
        self.active_modal = None;
        self.pending_root_focus = true;
        self.update_status = self.bridge.update_status();
        self.settings_tab = crate::console::settings_view::SettingsTab::Keyboard;
        self.select_nav(ConsoleNav::Settings, cx);
    }

    /// 供桌面被控置顶胶囊点击「详情」或侧栏折叠卡片点击时直达主控台「本机被控中」展开视图。
    pub fn open_being_controlled_view(&mut self, cx: &mut Context<Self>) {
        self.active_modal = None;
        self.pending_root_focus = true;
        self.incoming_controllers = self.bridge.incoming_controllers();
        self.controlled_view_dismissed = false;
        self.select_nav(ConsoleNav::BeingControlled, cx);
    }

    /// 顶部账号图标切换：非账号页时进入「账号与同步」，已在账号页时切回先前页面。
    pub(crate) fn toggle_account_nav(&mut self, cx: &mut Context<Self>) {
        if self.active_nav == ConsoleNav::Account {
            let fallback = self.resolve_fallback_nav();
            self.select_nav(fallback, cx);
        } else {
            self.account_snapshot = self.bridge.account_snapshot();
            self.select_nav(ConsoleNav::Account, cx);
        }
    }

    /// 侧栏底部唯一设置入口切换：非设置页时进入 6 分页设置并同步更新状态快照，已在设置页时切回先前页面。
    pub(crate) fn toggle_settings_nav(&mut self, cx: &mut Context<Self>) {
        if self.active_nav == ConsoleNav::Settings {
            let fallback = self.resolve_fallback_nav();
            self.select_nav(fallback, cx);
        } else {
            self.update_status = self.bridge.update_status();
            if self.peripheral_driver_busy.is_none() {
                self.peripheral_drivers = self.bridge.peripheral_driver_snapshot();
                self.driver_selects_dirty = true;
            }
            self.select_nav(ConsoleNav::Settings, cx);
        }
    }

    /// 判断当前主视图是否正停留在「设置 → 关于」完整更新卡片页（此时抑制右下角小浮层自动重复弹出）。
    pub(crate) fn is_viewing_about_settings(&self) -> bool {
        self.active_nav == ConsoleNav::Settings
            && self.settings_tab == crate::console::settings_view::SettingsTab::About
    }

    /// 响应标题栏按需「更新」图标点击：刷新更新快照并切换右下角非阻塞更新浮层的展开/收起。
    pub(crate) fn toggle_update_panel_from_titlebar(&mut self, cx: &mut Context<Self>) {
        self.update_status = self.bridge.update_status();
        self.update_panel.toggle_from_titlebar(&self.update_status);
        cx.notify();
    }

    /// 点击更新浮层「稍后 / 后台下载 / ×」或按 `Esc` 收起当前阶段浮层，保留顶栏更新图标以便随时再次点开。
    pub(crate) fn dismiss_update_panel(&mut self, cx: &mut Context<Self>) {
        self.update_panel.dismiss(&self.update_status);
        cx.notify();
    }

    /// 从轻量更新浮层点击「更新详情」直达主控台「设置 → 关于」完整应用更新卡片，并收起右下角浮层避免双卡片重叠。
    pub fn open_about_settings_tab(&mut self, cx: &mut Context<Self>) {
        self.active_modal = None;
        self.pending_root_focus = true;
        self.update_status = self.bridge.update_status();
        self.update_panel.dismiss(&self.update_status);
        self.settings_tab = crate::console::settings_view::SettingsTab::About;
        self.select_nav(ConsoleNav::Settings, cx);
    }

    /// 记录最近一次手动发起远程协助的目标并按对端 `EndpointIdentity` 保序去重（最多保留 6 条），同步持久化。
    pub(crate) fn record_recent_assist_target(&mut self, target: &str) {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return;
        }
        let target_key = extract_recent_endpoint_key(trimmed);
        self.recent_assist_targets.retain(|existing| {
            if let (Some(a), Some(b)) = (&target_key, extract_recent_endpoint_key(existing)) {
                a != &b
            } else {
                !existing.eq_ignore_ascii_case(trimmed)
            }
        });
        self.recent_assist_targets.insert(0, trimmed.to_owned());
        self.recent_assist_targets.truncate(6);
        self.persist_recent_assist_targets();
    }

    /// 将当前最近协助记录同步写入桥接持久化端口。
    pub(crate) fn persist_recent_assist_targets(&self) {
        let _ = self
            .bridge
            .save_recent_assist_targets(self.recent_assist_targets.clone());
    }

    /// 返回当前选中的设备引用；当未停留在单设备页时返回 `None`。
    pub(crate) fn selected_device(&self) -> Option<&Device> {
        match self.active_nav {
            ConsoleNav::Device(id) => self.devices.iter().find(|item| item.id == id),
            _ => None,
        }
    }

    /// 展示底部自动淡出的轻提示条，每次展示递增代次防止旧定时器误清后续消息。
    pub(crate) fn show_notice(
        &mut self,
        kind: NoticeKind,
        text: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.notice_generation = self.notice_generation.saturating_add(1);
        let generation = self.notice_generation;
        self.notice = Some(ConsoleNotice {
            generation,
            kind,
            text: text.into(),
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2800))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view
                    .notice
                    .as_ref()
                    .is_some_and(|item| item.generation == generation)
                {
                    view.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// 复制文本到剪贴板并反馈结果，不伪造复制成功态。
    pub(crate) fn copy_text(
        &mut self,
        text: &str,
        success_message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        match self.bridge.copy_to_clipboard(text) {
            Ok(()) => self.show_notice(NoticeKind::Success, success_message, cx),
            Err(err) => self.show_notice(NoticeKind::Error, format!("复制失败：{err}"), cx),
        }
    }

    /// 按设备与指定模式/画质发起远程桌面连接。
    pub(crate) fn launch_device_session(
        &mut self,
        device_id: DeviceId,
        access_mode: AccessMode,
        profile: StreamProfile,
        preferred_display_id: Option<u16>,
        cx: &mut Context<Self>,
    ) {
        let Some(device) = self
            .devices
            .iter()
            .find(|item| item.id == device_id)
            .cloned()
        else {
            self.show_notice(NoticeKind::Error, "未找到目标设备", cx);
            return;
        };
        let req = SessionLaunchRequest {
            device_id: Some(device.id),
            target_input: device.endpoint_id.as_str().to_owned(),
            credential: None,
            access_mode,
            profile,
            preferred_display_id,
        };
        match self.bridge.open_session(req) {
            Ok(()) => {
                let mode_text = match access_mode {
                    AccessMode::FullControl => "远控会话",
                    AccessMode::ViewOnly => "观看模式会话",
                };
                self.show_notice(
                    NoticeKind::Success,
                    format!("正在打开 {} 的{}", device.name, mode_text),
                    cx,
                );
            }
            Err(err) => self.show_notice(NoticeKind::Error, err, cx),
        }
    }

    /// 在后台线程拉起指定设备的独立原生远程终端窗口（未建链时自动按需建立轻量 Plane 0+3 会话，绝不阻塞 UI）。
    pub(crate) fn open_terminal_for(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        if self.terminal_opening_for.is_some() {
            return;
        }
        self.device_menu_open = false;
        self.more_actions_open = false;
        self.terminal_opening_for = Some(device_id);
        let target_name = self
            .devices
            .iter()
            .find(|d| d.id == device_id)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "远端设备".to_owned());
        self.show_notice(
            NoticeKind::Info,
            format!("正在连接 {target_name} 的远程持久化终端…"),
            cx,
        );

        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.open_terminal(device_id) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.terminal_opening_for = None;
                match result {
                    Ok(()) => view.show_notice(
                        NoticeKind::Success,
                        format!("已打开 {target_name} 的远程终端窗口"),
                        cx,
                    ),
                    Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                }
            });
        })
        .detach();
    }

    /// 优先异步拉起独立双栏文件传输窗口；仅当桥接层尚未接入独立窗口时回退到右侧文件传输抽屉。
    pub(crate) fn open_file_transfer_for(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        self.device_menu_open = false;
        self.more_actions_open = false;
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.open_file_transfer_window(device_id) })
                .await;
            let _ = this.update(cx, |view, cx| match result {
                Ok(()) => cx.notify(),
                Err(err) if err.contains("尚未接入独立文件传输窗口") => {
                    view.open_file_drawer(device_id, cx);
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 打开指定设备对应的右侧文件传输抽屉并启动进度刷新轮询。
    pub(crate) fn open_file_drawer(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        self.open_file_drawer_for(Some(device_id), cx);
    }

    /// 供组合根或控制台内打开文件传输抽屉，可选指定目标设备并在打开期间刷新流式进度。
    pub fn open_file_drawer_for(&mut self, device_id: Option<DeviceId>, cx: &mut Context<Self>) {
        let resolved = device_id
            .or_else(|| self.selected_device().map(|device| device.id))
            .or_else(|| self.devices.first().map(|device| device.id));
        self.port_forward_drawer_open = false;
        self.device_menu_open = false;
        self.more_actions_open = false;
        self.confirming_cancel_transfer = None;
        self.file_drawer_device_id = resolved;
        let was_open = self.file_drawer_open;
        self.file_drawer_open = true;
        self.pending_root_focus = true;
        self.transfers = self.bridge.transfers();
        if !was_open {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(450))
                        .await;
                    let keep_polling = this
                        .update(cx, |view, cx| {
                            if !view.file_drawer_open {
                                return false;
                            }
                            let next = view.bridge.transfers();
                            if next != view.transfers {
                                view.transfers = next;
                                cx.notify();
                            }
                            true
                        })
                        .unwrap_or(false);
                    if !keep_polling {
                        break;
                    }
                }
            })
            .detach();
        }
        cx.notify();
    }

    /// 关闭文件传输抽屉并将键盘焦点安全交还控制台根节点。
    pub(crate) fn close_file_drawer(&mut self, cx: &mut Context<Self>) {
        self.file_drawer_open = false;
        self.confirming_cancel_transfer = None;
        self.pending_root_focus = true;
        cx.notify();
    }
}

/// 从 `nnd1:...` 分享票据或裸 `EndpointId` 提取归一化节点标识键，用于最近连接去重。
fn extract_recent_endpoint_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with("nnd1:") {
        nndesk_application::ShareTicket::decode(trimmed)
            .ok()
            .map(|t| t.address.endpoint_id.as_str().to_ascii_lowercase())
    } else {
        nndesk_domain::EndpointIdentity::parse(trimmed)
            .ok()
            .map(|ep| ep.as_str().to_ascii_lowercase())
    }
}
