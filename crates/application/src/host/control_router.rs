//! 被控端已建链会话可靠控制消息路由：执行 `FullControl` 权限门禁、宿主机单一权威虚拟屏编排与多屏订阅。
//!
//! @author kongweiguang

use nndesk_domain::{
    AccessMode, SessionId, StreamProfile, VirtualDisplayLifetime, VirtualDisplayMode,
};
use nndesk_protocol::{
    CodecCapabilities, ControlMessage, DisplayDescriptor, PeerCapabilitiesExtInfo,
};

use crate::{
    error::AppError,
    host::{
        auth::{apply_software_codec_clamp, negotiate_stream_for_display},
        host_orchestrator::{ActiveHostSession, HostInternalState, HostSessionOrchestrator},
        slot_ownership::{ensure_primary_display, purge_virtual_displays_by_lifetime},
    },
    ports::media::{InputInjector, VirtualDisplaySpec, VirtualDisplayTarget},
};

impl HostSessionOrchestrator {
    /// 处理已建链会话的可靠控制消息：严格拦截 `ViewOnly` 修改指令，并将全部虚拟屏创建/移除/还原请求
    /// 经由 `virtual_display_op_lock` 统一路由至宿主机 `VirtualDisplayPort` 单一权威处理。
    pub fn handle_control_message(
        &self,
        session_id: SessionId,
        message: &ControlMessage,
        input_injector: &mut dyn InputInjector,
    ) -> Result<(), AppError> {
        if matches!(message, ControlMessage::SessionClosing { .. }) {
            let Some((removed, restore)) = self.remove_session_and_restore(session_id, false)
            else {
                return Ok(());
            };
            if removed.record.is_desktop_video_session()
                && removed.record.granted_mode == AccessMode::FullControl
            {
                let release = input_injector.release_all_modifiers();
                return restore.and(release);
            }
            return restore;
        }

        // 涉及宿主机虚拟显示器拓扑的消息统一先获取 `virtual_display_op_lock`，严格遵守 `virtual_display_op_lock -> state` 单向锁序。
        let changes_virtual_displays = matches!(
            message,
            ControlMessage::CreateVirtualDisplay { .. }
                | ControlMessage::RemoveVirtualDisplay { .. }
                | ControlMessage::RestoreDisplays { .. }
        );
        let _vdd_guard = changes_virtual_displays.then(|| {
            self.virtual_display_op_lock
                .lock()
                .expect("virtual display op mutex poisoned")
        });

        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let (purpose, granted_mode, is_desktop_video) = {
            let entry = state_entry_mut(&mut guard, session_id)?;
            (
                entry.record.connection_purpose,
                entry.record.granted_mode,
                entry.record.is_desktop_video_session(),
            )
        };
        if !purpose.allows_host_control(message) {
            return Err(AppError::PermissionDenied(
                "该连接用途不允许此控制消息".into(),
            ));
        }
        if purpose == crate::ports::transport::ConnectionPurpose::StandaloneApp {
            if let ControlMessage::UpdateProfile(profile) = message {
                profile.validate()?;
                let entry = state_entry_mut(&mut guard, session_id)?;
                entry.record.current_profile = profile.clone();
            }
            return Ok(());
        }
        if !is_desktop_video
            && (changes_virtual_displays
                || matches!(
                    message,
                    ControlMessage::InputReliable(_)
                        | ControlMessage::LockRemoteInput { .. }
                        | ControlMessage::RequestInputElevation
                        | ControlMessage::PrivacyScreen { .. }
                        | ControlMessage::SetPrivacyMode { .. }
                        | ControlMessage::SwitchDisplay { .. }
                        | ControlMessage::SubscribeDisplay { .. }
                        | ControlMessage::UnsubscribeDisplay { .. }
                        | ControlMessage::UpdateProfile(_)
                        | ControlMessage::SetDisplayMode { .. }
                        | ControlMessage::SetDisplayScale { .. }
                        | ControlMessage::SetDisplayDpiScale { .. }
                        | ControlMessage::MobileViewportFitRequest { .. }
                ))
        {
            return Err(AppError::PermissionDenied("此操作需要桌面视频会话".into()));
        }

        if changes_virtual_displays {
            drop(guard);
            return self.handle_virtual_display_control(session_id, granted_mode, message);
        }

        let state = &mut *guard;
        let host_caps = state.config.capabilities.clone();
        let displays_snapshot = state.config.displays.clone();
        let entry = state_entry_mut(state, session_id)?;

        match message {
            ControlMessage::InputReliable(event) => {
                require_full_control(entry.record.granted_mode, "注入键鼠输入事件")?;
                input_injector.inject_reliable(event)
            }
            ControlMessage::SwitchDisplay { display_id } => {
                entry.record.active_display_id = *display_id;
                recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
                Ok(())
            }
            ControlMessage::UpdateProfile(profile) => {
                profile.validate()?;
                let prev = entry.record.current_profile.clone();
                entry.record.current_profile = profile.clone();
                recompute_session_negotiation(
                    entry,
                    Some(&prev),
                    &host_caps,
                    &displays_snapshot,
                    None,
                );
                let active_id = entry.record.active_display_id;
                entry
                    .display_subscriptions
                    .subscribe_display(active_id, profile.clone())?;
                entry.record.subscribed_displays =
                    entry.display_subscriptions.subscribed_displays().clone();
                Ok(())
            }
            ControlMessage::SetHardwareCodec { enabled } => {
                entry.prefer_hardware_codec = *enabled;
                recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
                Ok(())
            }
            ControlMessage::SubscribeDisplay {
                display_id,
                profile,
            } => {
                entry
                    .display_subscriptions
                    .subscribe_display(*display_id, profile.clone())?;
                entry.record.subscribed_displays =
                    entry.display_subscriptions.subscribed_displays().clone();
                Ok(())
            }
            ControlMessage::UnsubscribeDisplay { display_id } => {
                entry.display_subscriptions.unsubscribe_display(*display_id);
                entry.record.subscribed_displays =
                    entry.display_subscriptions.subscribed_displays().clone();
                Ok(())
            }
            ControlMessage::SetForceRelay { enabled } => {
                entry.record.force_relay = *enabled;
                Ok(())
            }
            ControlMessage::SelectAudioOutputDevice { device_id } => {
                require_full_control(entry.record.granted_mode, "切换被控端音频输出采集设备")?;
                entry.record.selected_audio_output_device = device_id.clone();
                Ok(())
            }
            ControlMessage::SelectAudioInputDevice { device_id } => {
                require_full_control(entry.record.granted_mode, "切换被控端麦克风注入设备")?;
                entry.record.selected_audio_input_device = device_id.clone();
                Ok(())
            }
            ControlMessage::PrivacyScreen { .. } | ControlMessage::SetPrivacyMode { .. } => {
                require_full_control(entry.record.granted_mode, "切换隐私黑屏")
            }
            ControlMessage::LockRemoteInput { .. } => {
                require_full_control(entry.record.granted_mode, "锁定远端键鼠")
            }
            ControlMessage::MuteHostAudio { .. } | ControlMessage::SetRestoreHostAudio { .. } => {
                require_full_control(entry.record.granted_mode, "切换被控端物理扬声器静音")
            }
            ControlMessage::SetMicPassthrough { .. } => {
                require_full_control(entry.record.granted_mode, "切换麦克风透传")
            }
            ControlMessage::SetVoiceIntercom { .. } => {
                require_full_control(entry.record.granted_mode, "切换语音对讲")
            }
            ControlMessage::SetDisplayMode { .. } => {
                require_full_control(entry.record.granted_mode, "调整被控端显示器分辨率")
            }
            ControlMessage::SetDisplayScale { .. } | ControlMessage::SetDisplayDpiScale { .. } => {
                require_full_control(entry.record.granted_mode, "调整被控端显示器缩放比例")
            }
            ControlMessage::LaunchRemoteApp { .. } => {
                require_full_control(entry.record.granted_mode, "启动被控端快速启动应用")
            }
            ControlMessage::PowerAction(_) => {
                require_full_control(entry.record.granted_mode, "执行远端电源或安全组合键动作")
            }
            ControlMessage::ClipboardUpdate(_) => {
                require_full_control(entry.record.granted_mode, "写入被控端剪贴板")
            }
            ControlMessage::RequestInputElevation => {
                require_full_control(entry.record.granted_mode, "请求启用被控端高权限系统服务")
            }
            ControlMessage::PeerCapabilitiesExt {
                feature_bits,
                hw_encode,
                capture_backend,
            } => {
                entry.peer_capabilities_ext = Some(PeerCapabilitiesExtInfo {
                    feature_bits: *feature_bits,
                    hw_encode: *hw_encode,
                    capture_backend: capture_backend.clone(),
                });
                Ok(())
            }
            ControlMessage::RemoteFilesOffered { .. } => {
                require_full_control(entry.record.granted_mode, "向被控端投递远端文件供给")
            }
            ControlMessage::MobileViewportFitRequest { .. } => {
                require_full_control(entry.record.granted_mode, "调整被控端活动窗口视口自适应")
            }
            ControlMessage::DiagProbeRequest { .. }
            | ControlMessage::DiagProbeResponse { .. }
            | ControlMessage::MobileViewportFitAck { .. }
            | ControlMessage::ListAppsCatalogV2
            | ControlMessage::AppsCatalogV2 { .. }
            | ControlMessage::WebRtcSignal { .. } => Ok(()),
            _ => Ok(()),
        }
    }

    /// 在已持有 `virtual_display_op_lock` 的前提下无 `state` 锁调用宿主机 `VirtualDisplayPort`，
    /// 完成后再短锁 `state` 同步拓扑缓存、活跃会话订阅与流协商参数。
    fn handle_virtual_display_control(
        &self,
        session_id: SessionId,
        granted_mode: AccessMode,
        message: &ControlMessage,
    ) -> Result<(), AppError> {
        match message {
            ControlMessage::CreateVirtualDisplay {
                width,
                height,
                refresh_hz,
                mode,
                persistent,
            } => {
                require_full_control(granted_mode, "挂载远端虚拟显示器")?;
                if *width == 0 || *height == 0 || *refresh_hz == 0 {
                    return Err(AppError::InvalidState(
                        "虚拟显示器宽高与刷新率均必须大于 0".to_owned(),
                    ));
                }
                let port = self.virtual_display_port.as_deref().ok_or_else(|| {
                    AppError::InvalidState("当前主机未启用虚拟显示器能力".to_owned())
                })?;
                let lifetime = match (*mode, *persistent) {
                    (VirtualDisplayMode::SuperScreenExclusive, _) => {
                        VirtualDisplayLifetime::PrivacyOverlay
                    }
                    (VirtualDisplayMode::Extend, true) => VirtualDisplayLifetime::Resident,
                    (VirtualDisplayMode::Extend, false) => VirtualDisplayLifetime::SessionEphemeral,
                };
                let spec = match *mode {
                    VirtualDisplayMode::SuperScreenExclusive => {
                        VirtualDisplaySpec::super_screen(*width, *height, *refresh_hz)
                    }
                    VirtualDisplayMode::Extend => {
                        VirtualDisplaySpec::extend(0, *width, *height, *refresh_hz)
                    }
                };
                let handle = port.create_display(spec, lifetime)?;

                let mut guard = self.state.lock().expect("host state mutex poisoned");
                if let Some(dev) = handle.device_name() {
                    let dev_owned = dev.to_owned();
                    guard
                        .pending_virtual_displays
                        .retain(|_, (existing, _)| !existing.eq_ignore_ascii_case(&dev_owned));
                    guard
                        .pending_virtual_displays
                        .insert(handle.display_id, (dev_owned, lifetime));
                }
                let host_caps = guard.config.capabilities.clone();
                let displays_snapshot = guard.config.displays.clone();
                let entry = state_entry_mut(&mut guard, session_id)?;
                entry.record.active_display_id = handle.display_id;
                let profile = entry.record.current_profile.clone();
                entry
                    .display_subscriptions
                    .subscribe_display(handle.display_id, profile)?;
                entry.record.subscribed_displays =
                    entry.display_subscriptions.subscribed_displays().clone();
                recompute_session_negotiation(
                    entry,
                    None,
                    &host_caps,
                    &displays_snapshot,
                    Some((*width, *height)),
                );
                Ok(())
            }
            ControlMessage::RemoveVirtualDisplay {
                display_id,
                device_name,
                allow_resident,
            } => {
                require_full_control(granted_mode, "卸载远端虚拟显示器")?;
                let port = self.virtual_display_port.as_deref().ok_or_else(|| {
                    AppError::InvalidState("当前主机未启用虚拟显示器能力".to_owned())
                })?;
                let target = {
                    let guard = self.state.lock().expect("host state mutex poisoned");
                    let resolved_device_name = device_name.clone().or_else(|| {
                        guard
                            .config
                            .displays
                            .iter()
                            .find(|d| d.id == *display_id && d.is_virtual)
                            .map(|d| d.name.clone())
                    });
                    VirtualDisplayTarget::by_id_and_device(*display_id, resolved_device_name)
                };
                port.remove_display(&target, *allow_resident)?;

                let mut guard = self.state.lock().expect("host state mutex poisoned");
                guard.pending_virtual_displays.retain(|&id, (dev, _)| {
                    id != *display_id
                        && target
                            .device_name
                            .as_deref()
                            .is_none_or(|name| !dev.eq_ignore_ascii_case(name))
                });
                let mut removed_ids = Vec::new();
                if let Some(dev) = target.device_name.as_deref() {
                    guard.config.displays.retain(|d| {
                        if d.is_virtual && d.name.eq_ignore_ascii_case(dev) {
                            removed_ids.push(d.id);
                            false
                        } else {
                            true
                        }
                    });
                }
                if removed_ids.is_empty() {
                    guard.config.displays.retain(|d| {
                        if d.is_virtual && d.id == *display_id {
                            removed_ids.push(d.id);
                            false
                        } else {
                            true
                        }
                    });
                }
                if guard.config.displays.is_empty() && !guard.last_physical_displays.is_empty() {
                    guard.config.displays = guard.last_physical_displays.clone();
                } else {
                    ensure_primary_display(&mut guard.config.displays);
                }
                if !removed_ids.is_empty() {
                    guard.bump_topology_generation();
                } else {
                    removed_ids.push(*display_id);
                }
                reconcile_sessions_after_removal(&mut guard, &removed_ids)?;
                Ok(())
            }
            ControlMessage::RestoreDisplays { include_resident } => {
                require_full_control(granted_mode, "还原远端显示器拓扑")?;
                let Some(port) = self.virtual_display_port.as_deref() else {
                    return Ok(());
                };
                if *include_resident {
                    port.purge_all_including_resident()?;
                } else {
                    port.reclaim_ephemeral_and_privacy()?;
                }

                let mut guard = self.state.lock().expect("host state mutex poisoned");
                guard.pending_virtual_displays.retain(|_, (_, lt)| {
                    if *lt == VirtualDisplayLifetime::External {
                        true
                    } else if *include_resident {
                        false
                    } else {
                        *lt == VirtualDisplayLifetime::Resident
                    }
                });
                let last_physical = guard.last_physical_displays.clone();
                let removed_ids = purge_virtual_displays_by_lifetime(
                    &mut guard.config.displays,
                    &last_physical,
                    *include_resident,
                );
                if !removed_ids.is_empty() {
                    guard.bump_topology_generation();
                }
                reconcile_sessions_after_removal(&mut guard, &removed_ids)?;
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

fn state_entry_mut(
    state: &mut HostInternalState,
    session_id: SessionId,
) -> Result<&mut ActiveHostSession, AppError> {
    state
        .sessions
        .get_mut(&session_id)
        .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))
}

/// 虚拟显示器被卸载或批量还原后，统一退订各桌面会话的已移除 ID 并为丢失主观察目标的会话回退在线屏幕。
fn reconcile_sessions_after_removal(
    state: &mut HostInternalState,
    removed_ids: &[u16],
) -> Result<(), AppError> {
    let host_caps = state.config.capabilities.clone();
    let displays = state.config.displays.clone();
    for entry in state.sessions.values_mut() {
        if !entry.record.is_desktop_video_session() {
            continue;
        }
        for &id in removed_ids {
            entry.display_subscriptions.unsubscribe_display(id);
        }
        let active = entry.record.active_display_id;
        let active_removed = removed_ids.contains(&active);
        let active_missing = !displays.is_empty() && !displays.iter().any(|d| d.id == active);
        if active_removed || active_missing {
            if !displays.iter().any(|d| d.id == active) {
                entry.display_subscriptions.unsubscribe_display(active);
            }
            select_fallback_display(entry, &displays)?;
            recompute_session_negotiation(entry, None, &host_caps, &displays, None);
        }
        entry.record.subscribed_displays =
            entry.display_subscriptions.subscribed_displays().clone();
    }
    Ok(())
}

/// 在原观察屏幕离线后，为会话选择在线兜底主屏（优先物理主屏，其次任一物理屏，最后首块在线屏）。
pub(super) fn select_fallback_display(
    entry: &mut ActiveHostSession,
    displays: &[DisplayDescriptor],
) -> Result<(), AppError> {
    let target = displays
        .iter()
        .find(|d| d.is_primary && !d.is_virtual)
        .or_else(|| displays.iter().find(|d| !d.is_virtual))
        .or_else(|| displays.iter().find(|d| d.is_primary))
        .or_else(|| displays.first());
    if let Some(display) = target
        && !entry
            .display_subscriptions
            .subscribed_displays()
            .contains_key(&display.id)
    {
        entry
            .display_subscriptions
            .subscribe_display(display.id, entry.record.current_profile.clone())?;
    }
    entry.record.active_display_id = target.map_or(0, |display| display.id);
    Ok(())
}

/// 统一重算并写回会话权威 `StreamNegotiation`：保证切屏/挂载虚拟屏后 `negotiated.display_id`
/// 始终与 `active_display_id` 严格一致（绝不在拓扑尚未刷新时闪回 `0`），并在软编模式下强制钳制为 H.264 8-bit。
pub(crate) fn recompute_session_negotiation(
    entry: &mut ActiveHostSession,
    previous_profile: Option<&StreamProfile>,
    host_caps: &CodecCapabilities,
    displays_snapshot: &[DisplayDescriptor],
    explicit_geometry: Option<(u32, u32)>,
) {
    let active_id = entry.record.active_display_id;
    let mut negotiated = negotiate_stream_for_display(
        &entry.record.current_profile,
        previous_profile,
        &entry.record.peer_capabilities,
        host_caps,
        displays_snapshot,
        Some(active_id),
    );
    let in_snapshot = displays_snapshot.iter().any(|d| d.id == active_id);
    if !in_snapshot {
        negotiated.display_id = active_id;
        if let Some((w, h)) = explicit_geometry {
            negotiated.width = w
                .min(entry.record.peer_capabilities.max_width)
                .min(host_caps.max_width);
            negotiated.height = h
                .min(entry.record.peer_capabilities.max_height)
                .min(host_caps.max_height);
        }
    }
    if !entry.prefer_hardware_codec {
        apply_software_codec_clamp(&mut negotiated, &entry.record.current_profile);
    }
    entry.record.negotiated = negotiated;
}

/// 强制校验当前会话具有 `FullControl` 权限，拒绝 `ViewOnly` 修改被控端任何状态。
fn require_full_control(mode: AccessMode, action: &str) -> Result<(), AppError> {
    if mode == AccessMode::ViewOnly {
        return Err(AppError::PermissionDenied(format!(
            "观看模式会话禁止{action}"
        )));
    }
    Ok(())
}
