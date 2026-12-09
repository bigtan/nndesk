//! 主控台「设置 → 网络」内聚「白话链路诊断」交互动作与输入框辅助构造（拆离以保持 `console/mod.rs` `<500` 行）。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    Context, Entity, Subscription, Window,
    component::input::{InputEvent, InputState},
    prelude::*,
};
use nndesk_application::{LinkDiagReport, ports::transport::RelayPolicy};

use crate::{
    console::{MainConsoleView, modals, port_forward_drawer},
    link_diagnostics_panel::{
        LinkDiagPanelModel, build_ai_prompt_clipboard_text, build_proxy_rules_clipboard_text,
        synthesize_passive_link_report,
    },
    session::{input_bridge::current_local_os, network_popover::format_local_os_label_for},
};

/// 端口映射四项输入框实体组（在 `MainConsoleView::new` 初始化并绑定回车提交）。
pub(super) struct ConsolePortForwardInputs {
    pub rule_name: Entity<InputState>,
    pub local_port: Entity<InputState>,
    pub remote_host: Entity<InputState>,
    pub remote_port: Entity<InputState>,
    pub subs: Vec<Subscription>,
}

/// 初始化主控台端口映射弹框的 4 个输入框与回车快捷键订阅。
pub(super) fn init_port_forward_inputs(
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) -> ConsolePortForwardInputs {
    let rule_name = cx.new(|cx| InputState::new(window, cx).placeholder("选填，如 MySQL"));
    let local_port = cx.new(|cx| InputState::new(window, cx).placeholder("15432"));
    let remote_host = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("127.0.0.1")
            .default_value("127.0.0.1")
    });
    let remote_port = cx.new(|cx| InputState::new(window, cx).placeholder("5432"));
    let mut subs = Vec::with_capacity(4);
    for pf_input in [&rule_name, &local_port, &remote_host, &remote_port] {
        subs.push(cx.subscribe_in(
            pf_input,
            window,
            |view, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && let Some(modals::ConsoleModal::PortForward { device_id }) = view.active_modal
                {
                    let target = device_id
                        .or_else(|| view.selected_device().map(|d| d.id))
                        .or_else(|| view.devices.first().map(|d| d.id));
                    port_forward_drawer::submit_add_port_forward(view, target, window, cx);
                }
            },
        ));
    }
    ConsolePortForwardInputs {
        rule_name,
        local_port,
        remote_host,
        remote_port,
        subs,
    }
}

impl MainConsoleView {
    /// 收集主控台当前配置的自建服务器与自定义/通告中继地址，供生成精确代理直连规则与 AI 排障提示词。
    pub(crate) fn collect_console_diag_endpoints(&self, cx: &Context<Self>) -> Vec<String> {
        let mut endpoints = Vec::new();
        let server_url = self.server_url_input.read(cx).value().trim().to_owned();
        if !server_url.is_empty() {
            endpoints.push(server_url);
        } else if !self.account_snapshot.server_url.trim().is_empty() {
            endpoints.push(self.account_snapshot.server_url.trim().to_owned());
        }
        if let Some(ref relay) = self.probed_relay_url {
            endpoints.push(relay.clone());
        }
        if let Some(ref relay) = self.account_snapshot.advertised_relay_url {
            endpoints.push(relay.clone());
        }
        if let RelayPolicy::Custom(ref urls) = self.settings_draft.relay_policy {
            endpoints.extend(urls.iter().cloned());
        }
        let draft_custom = self.custom_relay_input.read(cx).value().trim().to_owned();
        if !draft_custom.is_empty() {
            endpoints.push(draft_custom);
        }
        endpoints
    }

    /// 读取主控台设置页当前有效诊断报告与是否包含真实远端会话数据。
    pub(crate) fn current_console_link_diag(&self) -> (LinkDiagReport, bool) {
        match &self.link_diag.last_report {
            Some(report) => (report.clone(), self.link_diag_has_remote),
            None => (
                synthesize_passive_link_report(None, self.bridge.local_net_env_snapshot()),
                false,
            ),
        }
    }

    /// 构造主控台「设置 → 网络」链路诊断折叠区的只读展示模型。
    pub(crate) fn build_console_link_diag_model(&self) -> LinkDiagPanelModel {
        let (report, has_remote) = self.current_console_link_diag();
        LinkDiagPanelModel::build(
            &report,
            has_remote,
            self.link_diag.running,
            self.link_diag.last_error.as_deref(),
        )
    }

    /// 展开或收起主控台「设置 → 网络」链路诊断折叠区。
    pub(crate) fn toggle_console_link_diag(&mut self, cx: &mut Context<Self>) {
        self.link_diag.toggle_expanded();
        cx.notify();
    }

    /// 在后台线程执行单飞无感链路诊断（存在活跃远控会话时自动联合探测双端，否则探测本机 STUN/IPv6/TUN 环境）。
    pub(crate) fn trigger_console_link_diag(&mut self, cx: &mut Context<Self>) {
        let Some(req_gen) = self.link_diag.begin_probe() else {
            return;
        };
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.run_link_diagnostics() })
                .await;
            let _ = this.update(cx, |view, cx| match result {
                Ok((report, has_remote)) => {
                    if view.link_diag.finish_probe(req_gen, Ok(report)) {
                        view.link_diag_has_remote = has_remote;
                        cx.notify();
                    }
                }
                Err(err) => {
                    if view.link_diag.finish_probe(req_gen, Err(err)) {
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// 复制 Clash/Mihomo/Surge/sing-box `DIRECT` + `fake-ip-filter` 直连规则到系统剪贴板。
    pub(crate) fn copy_console_proxy_rules(&mut self, cx: &mut Context<Self>) {
        let endpoints = self.collect_console_diag_endpoints(cx);
        let text = build_proxy_rules_clipboard_text(&endpoints);
        self.copy_text(&text, "已复制代理软件 DIRECT + fake-ip-filter 直连规则", cx);
    }

    /// 复制附带本机/双端网络环境与归因结论的 AI 排障提示词到系统剪贴板。
    pub(crate) fn copy_console_ai_prompt(&mut self, cx: &mut Context<Self>) {
        let endpoints = self.collect_console_diag_endpoints(cx);
        let (report, _) = self.current_console_link_diag();
        let os_label = format_local_os_label_for(current_local_os(), std::env::consts::ARCH);
        let prompt = build_ai_prompt_clipboard_text(&report, &endpoints, &os_label);
        self.copy_text(&prompt, "已复制 AI 排障提示词，可直接粘贴至 AI 助手", cx);
    }
}
