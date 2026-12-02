//! `InMemoryUiBridge` 的账号同步、扩展界面偏好与服务器探测校验逻辑辅助模块。
//!
//! @author kongweiguang

use chrono::Utc;

use super::{AccountSessionSnapshot, InMemoryBridgeState, ServerProbeResult, UiExtraPreferences};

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
    let snap = AccountSessionSnapshot {
        signed_in: true,
        username: Some(user.to_owned()),
        server_url: server.to_owned(),
        sync_summary: format!("已同步 {} 台设备", state.devices.len()),
        last_synced_at: Some(Utc::now().format("%H:%M:%S").to_string()),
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
    })
}

/// 保存扩展界面偏好，并同步未登录快照中的服务器地址。
pub(super) fn save_ui_preferences(state: &mut InMemoryBridgeState, prefs: UiExtraPreferences) {
    state.account.server_url = prefs.server_url.clone();
    state.ui_prefs = prefs;
}
