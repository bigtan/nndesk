//! `InMemoryUiBridge` 的账号同步、扩展界面偏好与服务器探测校验逻辑辅助模块。
//!
//! @author kongweiguang

use chrono::Utc;
use nndesk_application::ports::{storage::AppSettings, transport::RelayPolicy};
use nndesk_domain::{DeviceId, PortForwardDirection, PortMappingRule, PortProtocol};
use uuid::Uuid;

use super::{
    AccountSessionSnapshot, InMemoryBridgeState, PortForwardRuleView, ServerProbeResult,
    UiExtraPreferences,
};

/// 校验服务器地址、用户名与密码并建立内存态账号会话。
pub(super) fn login_account(
    state: &mut InMemoryBridgeState,
    server_url: &str,
    username: &str,
    password: &str,
) -> Result<AccountSessionSnapshot, String> {
    let server = server_url.trim();
    let user = username.trim();
    if server.is_empty() {
        return Err("请先在「设置 → 网络」配置自建服务器地址".to_owned());
    }
    if user.is_empty() || password.is_empty() {
        return Err("请输入用户名与密码".to_owned());
    }
    let advertised_relay_url = Some(server.trim_end_matches('/').to_owned());
    let snap = AccountSessionSnapshot {
        signed_in: true,
        username: Some(user.to_owned()),
        server_url: server.to_owned(),
        sync_summary: format!("已同步 {} 台设备", state.devices.len()),
        last_synced_at: Some(Utc::now().format("%H:%M:%S").to_string()),
        advertised_relay_url,
        relay_quic_port: Some(7842),
    };
    state.account = snap.clone();
    state.ui_prefs.server_url = server.to_owned();
    Ok(snap)
}

/// 退出内存态账号会话并恢复未登录状态。
pub(super) fn logout_account(state: &mut InMemoryBridgeState) {
    let server_url = state.ui_prefs.server_url.clone();
    state.account = AccountSessionSnapshot {
        server_url,
        ..AccountSessionSnapshot::default()
    };
}

/// 模拟立即同步账号下设备并返回已同步设备数。
pub(super) fn sync_account_devices(state: &mut InMemoryBridgeState) -> Result<usize, String> {
    if !state.account.signed_in {
        return Err("请先登录账号后再同步设备".to_owned());
    }
    let count = state.devices.len();
    state.account.sync_summary = format!("已同步 {count} 台设备");
    state.account.last_synced_at = Some(Utc::now().format("%H:%M:%S").to_string());
    Ok(count)
}

/// 校验自建服务器地址格式并返回模拟探测延迟。
pub(super) fn test_server_connection(server_url: &str) -> Result<ServerProbeResult, String> {
    let trimmed = server_url.trim();
    if trimmed.is_empty() {
        return Err(
            "请输入自建服务器地址（如 https://nndesk.example.com 或 192.168.1.10:8787）".to_owned(),
        );
    }
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") && !trimmed.contains(':')
    {
        return Err("服务器地址需以 http://、https:// 开头或包含 IP:端口".to_owned());
    }
    Ok(ServerProbeResult {
        latency_ms: 8,
        relay_status: "自建中继就绪".to_owned(),
        relay_url: Some(trimmed.trim_end_matches('/').to_owned()),
        relay_quic_port: Some(7842),
    })
}

/// 一键更新内存态 `settings.relay_policy` 为指定自建私有中继并递增修订号。
pub(super) fn apply_custom_relay(
    state: &mut InMemoryBridgeState,
    relay_url: &str,
) -> Result<AppSettings, String> {
    let trimmed = relay_url.trim();
    if trimmed.is_empty() {
        return Err("自建中继地址不能为空".to_owned());
    }
    state.settings.relay_policy = RelayPolicy::Custom(vec![trimmed.to_owned()]);
    state.settings.revision = state.settings.revision.saturating_add(1);
    Ok(state.settings.clone())
}

/// 保存扩展界面偏好，并同步未登录快照中的服务器地址。
pub(super) fn save_ui_preferences(state: &mut InMemoryBridgeState, prefs: UiExtraPreferences) {
    state.account.server_url = prefs.server_url.clone();
    state.ui_prefs = prefs;
}

/// 校验端口范围与绑定冲突，并在内存态新增一条已激活的 TCP 端口映射规则。
pub(super) fn add_port_forward_rule(
    state: &mut InMemoryBridgeState,
    device_id: DeviceId,
    local_port: u16,
    remote_host: String,
    remote_port: u16,
) -> Result<PortForwardRuleView, String> {
    if !state.devices.iter().any(|item| item.id == device_id) {
        return Err("未找到目标设备".to_owned());
    }
    let target_host = remote_host.trim().to_owned();
    let rule = PortMappingRule {
        id: Uuid::new_v4(),
        name: format!("TCP :{local_port} → {target_host}:{remote_port}"),
        protocol: PortProtocol::Tcp,
        direction: PortForwardDirection::LocalToRemote,
        bind_host: "127.0.0.1".to_owned(),
        bind_port: local_port,
        target_host,
        target_port: remote_port,
        enabled: true,
    };
    rule.validate().map_err(|err| err.to_string())?;
    if state
        .port_forward_rules
        .iter()
        .any(|existing| existing.rule.conflicts_with(&rule))
    {
        return Err(format!(
            "本地端口 {local_port} 已被其他映射规则占用，请更换监听端口"
        ));
    }
    let active_local_addr = Some(format!("{}:{}", rule.bind_host, rule.bind_port));
    let view = PortForwardRuleView {
        rule,
        active_local_addr,
    };
    state.port_forward_rules.push(view.clone());
    Ok(view)
}

/// 启停指定内存态端口映射规则，并同步更新活跃本地监听地址。
pub(super) fn toggle_port_forward_rule(
    state: &mut InMemoryBridgeState,
    device_id: DeviceId,
    rule_id: Uuid,
    enabled: bool,
) -> Result<PortForwardRuleView, String> {
    if !state.devices.iter().any(|item| item.id == device_id) {
        return Err("未找到目标设备".to_owned());
    }
    let entry = state
        .port_forward_rules
        .iter_mut()
        .find(|item| item.rule.id == rule_id)
        .ok_or_else(|| "未找到目标端口映射规则".to_owned())?;
    entry.rule.enabled = enabled;
    entry.active_local_addr = if enabled {
        Some(format!("{}:{}", entry.rule.bind_host, entry.rule.bind_port))
    } else {
        None
    };
    Ok(entry.clone())
}

/// 移除指定内存态端口映射规则。
pub(super) fn remove_port_forward_rule(
    state: &mut InMemoryBridgeState,
    rule_id: Uuid,
) -> Result<(), String> {
    let before = state.port_forward_rules.len();
    state
        .port_forward_rules
        .retain(|item| item.rule.id != rule_id);
    if state.port_forward_rules.len() == before {
        return Err("未找到目标端口映射规则".to_owned());
    }
    Ok(())
}
