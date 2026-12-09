//! 远程会话顶栏「网络与画面详情」浮层底部内聚「白话链路诊断」交互动作。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::Context;
use nndesk_application::LinkDiagReport;

use crate::{
    link_diagnostics_panel::{
        LinkDiagPanelModel, build_ai_prompt_clipboard_text, build_proxy_rules_clipboard_text,
        synthesize_passive_link_report,
    },
    session::{
        RemoteSessionView, input_bridge::current_local_os,
        network_popover::format_local_os_label_for,
    },
};

impl RemoteSessionView {
    /// 获取当前会话有效的链路诊断报告（优先使用最近一次 1.5s 实测报告，否则以实时遥测与本机环境零等待合成）。
    pub(crate) fn current_link_diag_report(&self) -> LinkDiagReport {
        self.link_diag.last_report.clone().unwrap_or_else(|| {
            synthesize_passive_link_report(
                Some(&self.snapshot.telemetry),
                self.bridge.local_net_env_snapshot(),
            )
        })
    }

    /// 构造会话顶栏浮层底部链路诊断折叠区的只读展示模型。
    pub(crate) fn build_session_link_diag_model(&self) -> LinkDiagPanelModel {
        let report = self.current_link_diag_report();
        LinkDiagPanelModel::build(
            &report,
            true,
            self.link_diag.running,
            self.link_diag.last_error.as_deref(),
        )
    }

    /// 展开或收起会话顶栏「网络与画面详情」底部的白话链路诊断折叠区。
    pub(crate) fn toggle_session_link_diag(&mut self, cx: &mut Context<Self>) {
        self.link_diag.toggle_expanded();
        cx.notify();
    }

    /// 在后台线程池单飞执行 1.5s 无感双向突发链路诊断，加载期间零布局抖动、绝不阻塞渲染线程。
    pub(crate) fn trigger_session_link_diag(&mut self, cx: &mut Context<Self>) {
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
            let _ = this.update(cx, |view, cx| {
                if view.link_diag.finish_probe(req_gen, result) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 一键复制当前会话关联服务器与中继的 Clash/Mihomo/Surge/sing-box `DIRECT` + `fake-ip-filter` 直连规则。
    pub(crate) fn copy_session_proxy_rules(&mut self, cx: &mut Context<Self>) {
        let mut endpoints = self.bridge.diagnostic_direct_endpoints();
        if let Some(remote_addr) = self.snapshot.telemetry.remote_addr.clone() {
            endpoints.push(remote_addr);
        }
        let rules = build_proxy_rules_clipboard_text(&endpoints);
        match self.bridge.copy_to_clipboard(&rules) {
            Ok(()) => self.show_banner_note("已复制代理软件 DIRECT + fake-ip-filter 直连规则", cx),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 一键复制附带双端网络环境与 8 分支归因结论的 AI 排障提示词。
    pub(crate) fn copy_session_ai_prompt(&mut self, cx: &mut Context<Self>) {
        let report = self.current_link_diag_report();
        let mut endpoints = self.bridge.diagnostic_direct_endpoints();
        if let Some(remote_addr) = self.snapshot.telemetry.remote_addr.clone() {
            endpoints.push(remote_addr);
        }
        let os_label = format_local_os_label_for(current_local_os(), std::env::consts::ARCH);
        let prompt = build_ai_prompt_clipboard_text(&report, &endpoints, &os_label);
        match self.bridge.copy_to_clipboard(&prompt) {
            Ok(()) => self.show_banner_note("已复制 AI 排障提示词，可直接粘贴至 AI 助手", cx),
            Err(err) => self.show_error_banner(err, cx),
        }
    }
}
