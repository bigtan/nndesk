//! 主控制台「虚拟外设与驱动」桥接实现（`ui_bridge` 子模块）：
//! - 将基础设施层只读 `DriverHealthReport` 映射为 UI 层 `PeripheralDriverSnapshot`；
//! - 在刷新与驱动安装/启用完成后实时回写本机 `host_orchestrator` 的 `HostPlatformCapabilities`，
//!   让用户装完虚拟屏或虚拟声卡后无需重启应用即可立即生效；
//! - 严格校验外部驱动下载链接仅允许 `https://` 并复用受控浏览器打开入口。
//!
//! @author kongweiguang

use nndesk_infrastructure::{
    DriverHealthReport, DriverSetupAction, MTT_VDD_OFFICIAL_URL, VB_CABLE_OFFICIAL_URL,
    VirtualAudioDriverHealth, VirtualDisplayDriverHealth, launch_elevated_host_driver_setup,
    probe_driver_health, updater::open_url_in_browser,
};
use nndesk_media::{
    has_audio_capture_endpoint, has_audio_playback_endpoint, has_paired_virtual_mic_endpoint,
};
use nndesk_protocol::HostPlatformCapabilities;
use nndesk_ui::{
    DriverReadiness, PeripheralDriverSnapshot, VirtualAudioDriverSummary,
    VirtualDisplayDriverSummary,
};

use super::DesktopUiBridge;

/// 纯函数：将底层 `DriverHealthReport` 映射为设置页展示所需的 `PeripheralDriverSnapshot`。
///
/// 设计取舍：保持纯数据转换无副作用，使 `PermissionRestricted` 映射为 `ActionAvailable`（便于引导一键修复），
/// 并严格避免把未安装或单边声卡误标为 `Ready`。
pub fn map_driver_health_to_snapshot(report: &DriverHealthReport) -> PeripheralDriverSnapshot {
    let virtual_display = match &report.virtual_display {
        VirtualDisplayDriverHealth::Ready { driver_name } => VirtualDisplayDriverSummary {
            readiness: DriverReadiness::Ready,
            driver_label: driver_name.clone(),
            detail: format!("已就绪 · {driver_name}"),
            can_install_bundled: report.bundled_vdd_available,
            download_url: None,
        },
        VirtualDisplayDriverHealth::PermissionRestricted {
            driver_name,
            detail,
        } => VirtualDisplayDriverSummary {
            readiness: DriverReadiness::ActionAvailable,
            driver_label: driver_name.clone(),
            detail: detail.clone(),
            can_install_bundled: report.bundled_vdd_available,
            download_url: Some(MTT_VDD_OFFICIAL_URL.to_owned()),
        },
        VirtualDisplayDriverHealth::NotInstalled => VirtualDisplayDriverSummary {
            readiness: DriverReadiness::NeedsInstall,
            driver_label: String::new(),
            detail: if report.bundled_vdd_available {
                "未安装 · 点击右侧可一键安装内置虚拟屏驱动".to_owned()
            } else {
                "未安装 · 启用后可使用超级屏与无头远控".to_owned()
            },
            can_install_bundled: report.bundled_vdd_available,
            download_url: Some(MTT_VDD_OFFICIAL_URL.to_owned()),
        },
        VirtualDisplayDriverHealth::UnsupportedPlatform { detail } => VirtualDisplayDriverSummary {
            readiness: DriverReadiness::Unsupported,
            driver_label: String::new(),
            detail: detail.clone(),
            can_install_bundled: false,
            download_url: None,
        },
    };

    let virtual_audio = match &report.virtual_audio {
        VirtualAudioDriverHealth::Ready {
            family_name,
            capture_device_name,
            ..
        } => VirtualAudioDriverSummary {
            readiness: DriverReadiness::Ready,
            driver_label: family_name.clone(),
            detail: format!("已就绪 · {family_name}（{capture_device_name}）"),
            can_enable_steam_audio: false,
            vb_cable_url: None,
        },
        VirtualAudioDriverHealth::SteamDriverAvailable { .. } => VirtualAudioDriverSummary {
            readiness: DriverReadiness::ActionAvailable,
            driver_label: "Steam 虚拟声卡".to_owned(),
            detail: "检测到本机 Steam 驱动 · 可一键启用虚拟声卡".to_owned(),
            can_enable_steam_audio: true,
            vb_cable_url: Some(VB_CABLE_OFFICIAL_URL.to_owned()),
        },
        VirtualAudioDriverHealth::NotConfigured { download_url } => VirtualAudioDriverSummary {
            readiness: DriverReadiness::NeedsInstall,
            driver_label: String::new(),
            detail: "未配置 · 仅可使用扬声器对讲".to_owned(),
            can_enable_steam_audio: false,
            vb_cable_url: Some(download_url.clone()).filter(|url| !url.trim().is_empty()),
        },
        VirtualAudioDriverHealth::UnsupportedPlatform { detail } => VirtualAudioDriverSummary {
            readiness: DriverReadiness::Unsupported,
            driver_label: String::new(),
            detail: detail.clone(),
            can_enable_steam_audio: false,
            vb_cable_url: None,
        },
    };

    PeripheralDriverSnapshot {
        virtual_display,
        virtual_audio,
        busy_action: None,
        last_error: None,
    }
}

/// 纯函数：将最新驱动健康探测结果实时同步至宿主机 `HostPlatformCapabilities`，确保免重启即刻生效。
///
/// 设计原因：冷启动与手动刷新驱动共用同一套纯映射，同时更新虚拟屏、虚拟麦、语音对讲与系统音频环回能力位，
/// 消除冷启动 `PermissionRestricted` 漂移与无头主机刚启用虚拟声卡后系统音频位滞后。
pub fn sync_host_capabilities_from_driver_report(
    caps: &mut HostPlatformCapabilities,
    report: &DriverHealthReport,
    media_paired_virtual_mic_ready: bool,
    has_playback_endpoint: bool,
    has_capture_endpoint: bool,
) {
    caps.supports_virtual_display = matches!(
        report.virtual_display,
        VirtualDisplayDriverHealth::Ready { .. }
    );
    caps.supports_mic_passthrough =
        matches!(report.virtual_audio, VirtualAudioDriverHealth::Ready { .. })
            || media_paired_virtual_mic_ready;
    caps.supports_voice_intercom = has_playback_endpoint;
    caps.supports_system_audio = has_capture_endpoint;
}

/// 严格校验外部驱动下载链接：仅放行非空、无空白或控制字符的安全 `https://` URL，拒绝 `http://`、`file://` 等协议。
pub fn validate_external_driver_url(url: &str) -> Result<&str, String> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || !trimmed.starts_with("https://")
        || trimmed.len() <= "https://".len()
        || trimmed
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err("仅允许打开安全的 HTTPS 驱动官方页面链接".to_owned());
    }
    Ok(trimmed)
}

impl DesktopUiBridge {
    /// 0ms 读取内存缓存的虚拟外设与驱动健康快照（供 GPUI 主线程高频刷新使用）。
    pub(super) fn peripheral_driver_snapshot_impl(&self) -> PeripheralDriverSnapshot {
        self.runtime
            .cached_peripheral_drivers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 主动探测本机虚拟外设驱动健康状态、更新缓存并实时同步本机 `host_orchestrator` 能力位。
    pub(super) fn refresh_peripheral_drivers_impl(
        &self,
    ) -> Result<PeripheralDriverSnapshot, String> {
        let report = probe_driver_health();
        let snapshot = map_driver_health_to_snapshot(&report);
        *self
            .runtime
            .cached_peripheral_drivers
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = snapshot.clone();

        let mut caps = self.runtime.host_orchestrator.platform_capabilities();
        sync_host_capabilities_from_driver_report(
            &mut caps,
            &report,
            has_paired_virtual_mic_endpoint(),
            has_audio_playback_endpoint(),
            has_audio_capture_endpoint(),
        );
        self.runtime
            .host_orchestrator
            .set_platform_capabilities(caps);
        let host_service = std::sync::Arc::clone(&self.runtime.host_service);
        self.runtime.runtime_handle.spawn(async move {
            let _ = host_service.broadcast_host_info().await;
        });
        Ok(snapshot)
    }

    /// 通过受控 UAC 提权执行 `nndesk-host.exe --setup-vdd` 安装/修复随包虚拟屏驱动，并实时刷新能力位。
    pub(super) fn install_virtual_display_driver_impl(&self) -> Result<String, String> {
        launch_elevated_host_driver_setup(DriverSetupAction::SetupVdd)
            .map_err(|err| format!("安装虚拟显示器驱动失败：{err}"))?;
        let snapshot = self.refresh_peripheral_drivers_impl()?;
        if snapshot.virtual_display.readiness == DriverReadiness::Ready {
            let label = snapshot.virtual_display.driver_label.trim();
            if label.is_empty() {
                Ok("虚拟显示器驱动已安装并就绪，无需重启即可使用".to_owned())
            } else {
                Ok(format!("虚拟显示器驱动已就绪：{label}（无需重启即可使用）"))
            }
        } else {
            Ok("已执行虚拟显示器驱动安装，若系统仍在初始化请稍后点击刷新".to_owned())
        }
    }

    /// 通过受控 UAC 提权执行 `nndesk-host.exe --setup-steam-audio` 启用本机 Steam 虚拟声卡，并实时刷新能力位。
    pub(super) fn enable_steam_virtual_audio_impl(&self) -> Result<String, String> {
        launch_elevated_host_driver_setup(DriverSetupAction::SetupSteamAudio)
            .map_err(|err| format!("启用 Steam 虚拟声卡失败：{err}"))?;
        let snapshot = self.refresh_peripheral_drivers_impl()?;
        if snapshot.virtual_audio.readiness == DriverReadiness::Ready {
            let label = snapshot.virtual_audio.driver_label.trim();
            if label.is_empty() {
                Ok("Steam 虚拟声卡已启用并就绪，无需重启即可使用虚拟麦克风".to_owned())
            } else {
                Ok(format!(
                    "Steam 虚拟声卡已就绪：{label}（无需重启即可使用虚拟麦克风）"
                ))
            }
        } else {
            Ok("已执行 Steam 虚拟声卡启用，若音频端点尚未就绪请稍后点击刷新".to_owned())
        }
    }

    /// 安全校验 `https://` 协议后使用系统默认浏览器打开外部驱动官方下载页。
    pub(super) fn open_external_driver_url_impl(&self, url: &str) -> Result<(), String> {
        let safe_url = validate_external_driver_url(url)?;
        open_url_in_browser(safe_url).map_err(|err| format!("打开外部驱动页面失败：{err}"))
    }
}
