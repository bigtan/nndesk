//! NNDesk 主控制台窗口视图：负责左侧导航、设备详情、远程协助、设置与文件传输抽屉编排。
//!
//! 默认尺寸 `980 × 640`（最小 `780 × 520`），精确对齐 `design.md` §2.1 与交互原型布局。
//!
//! @author kongweiguang

use std::{collections::HashSet, sync::Arc, time::Duration};

use gpui_kit::{
    Context, Entity, IntoElement, Render, Subscription, Window,
    component::input::{InputEvent, InputState},
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::{
    storage::{AppSettings, ThemePreference},
    transport::DiscoveredLanPeer,
};
use nndesk_domain::{AccessMode, Device, DeviceId, QuickLaunchPreset, StreamProfile, TransferId};

use crate::{
    bridge::{LocalNodeStatus, SessionLaunchRequest, TransferProgressItem, UiAppBridge},
    theme::{ThemeTokens, apply_theme_preference},
};

pub mod device_detail;
pub mod device_grid;
pub mod device_hero;
pub mod file_drawer;
pub mod quick_assist;
mod quick_assist_lan;
mod quick_assist_local;
pub mod settings_view;
pub mod sidebar;
pub mod titlebar;

/// 主控制台左侧导航当前激活的目标页签或设备。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConsoleNav {
    Device(DeviceId),
    AllDevices,
    QuickAssist,
    Favorites,
    Settings,
}

/// 控制台底部轻提示条语义级别，不阻塞操作也不引起正文重排。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NoticeKind {
    Info,
    Success,
    Error,
}

/// 控制台非破坏性轻反馈消息载体，带单调代次防止旧定时器提前清空新提示。
#[derive(Clone, Debug)]
pub struct ConsoleNotice {
    pub generation: u64,
    pub kind: NoticeKind,
    pub text: String,
}

/// 主控制台窗口根视图，面向 `UiAppBridge` 契约维护设备列表、草稿与浮层状态。
pub struct MainConsoleView {
    pub(crate) bridge: Arc<dyn UiAppBridge>,
    pub(crate) node_status: LocalNodeStatus,
    pub(crate) share_ticket: String,
    pub(crate) temporary_pin: String,
    pub(crate) devices: Vec<Device>,
    pub(crate) lan_peers: Vec<DiscoveredLanPeer>,
    pub(crate) transfers: Vec<TransferProgressItem>,
    pub(crate) settings_draft: AppSettings,
    pub(crate) settings_committed_revision: u64,
    pub(crate) settings_save_error: Option<String>,
    pub(crate) settings_status_note: Option<String>,
    pub(crate) active_nav: ConsoleNav,
    pub(crate) last_non_settings_nav: ConsoleNav,
    pub(crate) my_devices_expanded: bool,
    pub(crate) assist_group_expanded: bool,
    pub(crate) allow_remote_assist: bool,
    pub(crate) pin_visible: bool,
    pub(crate) recent_assist_targets: Vec<String>,
    pub(crate) starred_recent_targets: HashSet<String>,
    pub(crate) hidden_finished_transfers: HashSet<TransferId>,
    pub(crate) device_menu_open: bool,
    pub(crate) more_actions_open: bool,
    pub(crate) file_drawer_open: bool,
    pub(crate) file_drawer_device_id: Option<DeviceId>,
    pub(crate) assist_target_input: Entity<InputState>,
    pub(crate) assist_credential_input: Entity<InputState>,
    pub(crate) assist_error: Option<String>,
    pub(crate) custom_relay_input: Entity<InputState>,
    pub(crate) editing_custom_relay: bool,
    pub(crate) notice: Option<ConsoleNotice>,
    notice_generation: u64,
    _appearance_sub: Subscription,
    _assist_input_subs: Vec<Subscription>,
}

impl MainConsoleView {
    /// 创建主控制台视图并应用初始三态外观偏好，监听系统外观变更自动同步浅/深主题。
    pub fn new(bridge: Arc<dyn UiAppBridge>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let node_status = bridge.local_node_status();
        let share_ticket = bridge.local_share_ticket();
        let temporary_pin = bridge.local_temporary_pin();
        let devices = bridge.devices();
        let lan_peers = bridge.discovered_lan_peers();
        let transfers = bridge.transfers();
        let settings = bridge.settings();
        let committed_revision = settings.revision;

        apply_theme_preference(
            settings.theme,
            settings.reduce_motion,
            window.appearance(),
            cx,
        );

        let initial_nav = devices
            .first()
            .map(|device| ConsoleNav::Device(device.id))
            .unwrap_or(ConsoleNav::QuickAssist);

        let assist_target_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("粘贴对端设备票据 / EndpointId / 完整分享口令")
        });
        let assist_credential_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("验证码 / PIN")
                .masked(true)
        });
        let target_sub = cx.subscribe_in(
            &assist_target_input,
            window,
            |view, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let raw = input.read(cx).value().to_string();
                    let (parsed_target, parsed_pin) = quick_assist::parse_assist_share_input(&raw);
                    if let Some(pin) = parsed_pin
                        && parsed_target != raw.trim()
                    {
                        view.assist_target_input.update(cx, |state, cx| {
                            state.set_value(parsed_target, window, cx);
                        });
                        view.assist_credential_input.update(cx, |state, cx| {
                            state.set_value(pin, window, cx);
                        });
                        view.assist_error = None;
                        view.show_notice(
                            NoticeKind::Info,
                            "已自动识别分享口令中的票据与验证码",
                            cx,
                        );
                    }
                }
                InputEvent::PressEnter { .. } => {
                    quick_assist::submit_assist_connection(view, window, cx);
                }
                _ => {}
            },
        );
        let cred_sub = cx.subscribe_in(
            &assist_credential_input,
            window,
            |view, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    quick_assist::submit_assist_connection(view, window, cx);
                }
            },
        );
        let editing_custom_relay = matches!(
            settings.relay_policy,
            nndesk_application::ports::transport::RelayPolicy::Custom(_)
        );
        let custom_relay_default = match &settings.relay_policy {
            nndesk_application::ports::transport::RelayPolicy::Custom(urls) => urls.join(", "),
            _ => String::new(),
        };
        let custom_relay_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("https://relay.example.com（多个地址以逗号分隔）")
                .default_value(custom_relay_default)
        });

        let appearance_sub = cx.observe_window_appearance(window, |view, window, cx| {
            if view.settings_draft.theme == ThemePreference::System {
                apply_theme_preference(
                    ThemePreference::System,
                    view.settings_draft.reduce_motion,
                    window.appearance(),
                    cx,
                );
                cx.notify();
            }
        });

        let allow_remote_assist = settings.access_policy.allow_incoming;
        let recent_assist_targets = devices
            .iter()
            .take(3)
            .map(|device| device.endpoint_id.as_str().to_owned())
            .collect();

        Self {
            bridge,
            node_status,
            share_ticket,
            temporary_pin,
            devices,
            lan_peers,
            transfers,
            settings_draft: settings,
            settings_committed_revision: committed_revision,
            settings_save_error: None,
            settings_status_note: None,
            active_nav: initial_nav,
            last_non_settings_nav: initial_nav,
            my_devices_expanded: true,
            assist_group_expanded: true,
            allow_remote_assist,
            pin_visible: false,
            recent_assist_targets,
            starred_recent_targets: HashSet::new(),
            hidden_finished_transfers: HashSet::new(),
            device_menu_open: false,
            more_actions_open: false,
            file_drawer_open: false,
            file_drawer_device_id: None,
            assist_target_input,
            assist_credential_input,
            assist_error: None,
            custom_relay_input,
            editing_custom_relay,
            notice: None,
            notice_generation: 0,
            _appearance_sub: appearance_sub,
            _assist_input_subs: vec![target_sub, cred_sub],
        }
    }

    /// 静默刷新设备、mDNS 发现与文件传输快照，遵循无抖动原则绝不插入临时加载占位。
    pub fn refresh_snapshots(&mut self, cx: &mut Context<Self>) {
        self.node_status = self.bridge.local_node_status();
        self.devices = self.bridge.devices();
        self.lan_peers = self.bridge.discovered_lan_peers();
        self.transfers = self.bridge.transfers();
        if let ConsoleNav::Device(id) = self.active_nav
            && !self.devices.iter().any(|item| item.id == id)
        {
            self.active_nav = self
                .devices
                .first()
                .map(|device| ConsoleNav::Device(device.id))
                .unwrap_or(ConsoleNav::QuickAssist);
        }
        cx.notify();
    }

    /// 切换左侧导航目标并收起残留的设备上下文浮层；进入设置前记住原页面便于顶部按钮二次切回。
    pub(crate) fn select_nav(&mut self, nav: ConsoleNav, cx: &mut Context<Self>) {
        if nav != ConsoleNav::Settings {
            self.last_non_settings_nav = nav;
        } else if self.active_nav != ConsoleNav::Settings {
            self.last_non_settings_nav = self.active_nav;
        }
        self.active_nav = nav;
        self.device_menu_open = false;
        self.more_actions_open = false;
        cx.notify();
    }

    /// 顶部设置图标切换：非设置页时进入设置，已在设置页时切回先前页面。
    pub(crate) fn toggle_settings_nav(&mut self, cx: &mut Context<Self>) {
        if self.active_nav == ConsoleNav::Settings {
            let fallback = self.last_non_settings_nav;
            self.select_nav(fallback, cx);
        } else {
            self.select_nav(ConsoleNav::Settings, cx);
        }
    }

    /// 记录最近一次手动发起远程协助的目标并去重截断（最多保留 6 条）。
    pub(crate) fn record_recent_assist_target(&mut self, target: &str) {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return;
        }
        self.recent_assist_targets
            .retain(|item| !item.eq_ignore_ascii_case(trimmed));
        self.recent_assist_targets.insert(0, trimmed.to_owned());
        self.recent_assist_targets.truncate(6);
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

    /// 按指定快速启动预设发起远程桌面连接。
    pub(crate) fn launch_preset(
        &mut self,
        device_id: DeviceId,
        preset: &QuickLaunchPreset,
        cx: &mut Context<Self>,
    ) {
        self.launch_device_session(
            device_id,
            preset.access_mode,
            preset.profile.clone(),
            preset.preferred_display_id,
            cx,
        );
    }

    /// 打开指定设备对应的右侧文件传输抽屉并同步最新任务快照。
    pub(crate) fn open_file_drawer(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        self.file_drawer_device_id = Some(device_id);
        self.file_drawer_open = true;
        self.transfers = self.bridge.transfers();
        cx.notify();
    }

    /// 关闭文件传输抽屉。
    pub(crate) fn close_file_drawer(&mut self, cx: &mut Context<Self>) {
        self.file_drawer_open = false;
        cx.notify();
    }

    /// 取消进行中的文件传输并刷新任务列表。
    pub(crate) fn cancel_transfer(&mut self, transfer_id: TransferId, cx: &mut Context<Self>) {
        match self.bridge.cancel_transfer(transfer_id) {
            Ok(()) => {
                self.transfers = self.bridge.transfers();
                self.show_notice(NoticeKind::Info, "已取消文件传输任务", cx);
            }
            Err(err) => self.show_notice(NoticeKind::Error, err, cx),
        }
    }

    /// 重试失败或取消的文件传输任务并刷新任务列表。
    pub(crate) fn retry_transfer(&mut self, transfer_id: TransferId, cx: &mut Context<Self>) {
        match self.bridge.retry_transfer(transfer_id) {
            Ok(_) => {
                self.transfers = self.bridge.transfers();
                self.show_notice(NoticeKind::Success, "已重新加入传输队列", cx);
            }
            Err(err) => self.show_notice(NoticeKind::Error, err, cx),
        }
    }

    /// 修改设置草稿后立即触发乐观 revision 自动保存；失败时保留草稿并在固定提示区告警。
    pub(crate) fn commit_settings_change(
        &mut self,
        mutator: impl FnOnce(&mut AppSettings),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut next = self.settings_draft.clone();
        mutator(&mut next);
        self.settings_draft = next.clone();
        apply_theme_preference(
            self.settings_draft.theme,
            self.settings_draft.reduce_motion,
            window.appearance(),
            cx,
        );
        match self
            .bridge
            .save_settings(next, self.settings_committed_revision)
        {
            Ok(saved) => {
                self.settings_committed_revision = saved.revision;
                self.settings_draft = saved;
                self.settings_save_error = None;
                self.settings_status_note = Some(format!(
                    "已自动保存（修订号 #{}）",
                    self.settings_committed_revision
                ));
            }
            Err(err) => {
                self.settings_save_error = Some(err);
                self.settings_status_note = None;
            }
        }
        cx.notify();
    }
}

impl Render for MainConsoleView {
    /// 组装无框标题栏、固定侧栏、主内容区、右侧文件传输抽屉与底部非破坏性轻提示。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let main_pane = match self.active_nav {
            ConsoleNav::Device(id) => device_detail::render_device_detail(self, id, theme, cx),
            ConsoleNav::AllDevices => device_detail::render_device_grid(self, false, theme, cx),
            ConsoleNav::Favorites => device_detail::render_device_grid(self, true, theme, cx),
            ConsoleNav::QuickAssist => quick_assist::render(self, theme, cx),
            ConsoleNav::Settings => settings_view::render(self, theme, cx),
        };

        div()
            .id("nndesk-console-window")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(titlebar::render(self, theme, window, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .child(sidebar::render(self, theme, cx))
                    .child(main_pane),
            )
            .when(self.file_drawer_open, |root| {
                root.child(file_drawer::render(self, theme, cx))
            })
            .when_some(self.notice.clone(), |root, notice| {
                let border_color = match notice.kind {
                    NoticeKind::Info => theme.border_strong,
                    NoticeKind::Success => theme.success,
                    NoticeKind::Error => theme.danger,
                };
                root.child(
                    div()
                        .absolute()
                        .bottom(px(20.0))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .px(px(16.0))
                                .py(px(8.0))
                                .rounded_full()
                                .border_1()
                                .border_color(border_color)
                                .bg(theme.success_pill_bg)
                                .text_color(theme.primary_foreground)
                                .text_size(theme.text_xs)
                                .shadow_lg()
                                .child(notice.text),
                        ),
                )
            })
    }
}
