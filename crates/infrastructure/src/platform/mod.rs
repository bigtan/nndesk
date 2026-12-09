//! 操作系统与局域网外围适配模块：跨平台持久剪贴板（含 >4MiB 大图压缩/分块与文件列表）、Wake-on-LAN、
//! IddCx 多槽位虚拟显示器与超级屏、分辨率/DPI 记忆联动、防窥保护幕、虚拟麦克风崩溃安全默认端点路由与持久化 PTY 池。
//! 非桌面目标（如 Android / iOS）或未启用 `desktop` 特性时仅暴露纯网络 `wol` 与诚实 `UnsupportedHostPlatformAdapter`。
//!
//! @author kongweiguang

use std::{path::Path, sync::Arc};

#[cfg(feature = "desktop")]
use nndesk_application::ports::terminal::PersistentTerminalPort;
use nndesk_application::ports::{
    audio::AudioEndpointPort,
    system::{AutoStartPort, HostPowerControlPort, PlatformPermissionPort, SleepInhibitPort},
};

#[cfg(feature = "desktop")]
pub mod clipboard;
#[cfg(feature = "desktop")]
pub mod clipboard_codec;
#[cfg(feature = "desktop")]
pub mod clipboard_files;
#[cfg(feature = "desktop")]
pub mod clipboard_privacy;
#[cfg(feature = "desktop")]
pub mod clipboard_suppressor;
#[cfg(feature = "desktop")]
pub mod clipboard_worker;
#[cfg(feature = "desktop")]
pub mod linux_power;
#[cfg(feature = "desktop")]
pub mod linux_service;
#[cfg(feature = "desktop")]
pub mod mac_file_promise_drop;
#[cfg(feature = "desktop")]
pub mod mac_power;
#[cfg(feature = "desktop")]
pub mod mac_service;
#[cfg(feature = "desktop")]
pub mod mac_window_fit;
#[cfg(feature = "desktop")]
pub mod pty_buffer;
#[cfg(feature = "desktop")]
pub(crate) mod pty_reader;
#[cfg(feature = "desktop")]
pub mod pty_session;
pub mod unsupported;
#[cfg(feature = "desktop")]
pub mod viewport_ledger;
#[cfg(feature = "desktop")]
pub mod virtual_display;
#[cfg(feature = "desktop")]
pub(crate) mod virtual_display_ccd;
#[cfg(feature = "desktop")]
pub(crate) mod virtual_display_manager;
#[cfg(feature = "desktop")]
pub(crate) mod virtual_display_state;
#[cfg(feature = "desktop")]
pub(crate) mod virtual_display_topology;
#[cfg(feature = "desktop")]
pub(crate) mod virtual_display_win;
#[cfg(feature = "desktop")]
pub mod virtual_file_source;
#[cfg(feature = "desktop")]
pub mod win_apps;
#[cfg(feature = "desktop")]
pub mod win_audio_endpoint;
#[cfg(feature = "desktop")]
pub(crate) mod win_audio_state;
#[cfg(feature = "desktop")]
pub(crate) mod win_autostart_sleep;
#[cfg(feature = "desktop")]
pub(crate) mod win_display_ccd_dpi;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_display_ccd_scale;
#[cfg(feature = "desktop")]
pub mod win_display_dpi_state;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_display_dxgi_enum;
#[cfg(feature = "desktop")]
pub mod win_display_mode;
#[cfg(feature = "desktop")]
pub mod win_dpi_awareness;
#[cfg(feature = "desktop")]
pub use win_dpi_awareness::enable_per_monitor_dpi_awareness;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_driver_pnp;
#[cfg(feature = "desktop")]
pub mod win_driver_setup;
#[cfg(feature = "desktop")]
pub mod win_drop_target;
#[cfg(feature = "desktop")]
pub mod win_host_ipc;
#[cfg(feature = "desktop")]
pub mod win_idd_driver;
#[cfg(feature = "desktop")]
pub(crate) mod win_idd_ioctl;
#[cfg(feature = "desktop")]
pub mod win_idd_mtt;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_policy_config_com;
#[cfg(feature = "desktop")]
pub mod win_power;
#[cfg(feature = "desktop")]
pub(crate) mod win_power_backend;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_power_win32;
#[cfg(feature = "desktop")]
pub mod win_privacy_curtain;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_privacy_curtain_gui;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_privacy_curtain_wnd;
#[cfg(feature = "desktop")]
pub mod win_service;
#[cfg(feature = "desktop")]
pub mod win_session;
#[cfg(feature = "desktop")]
pub mod win_virtual_file_drop;
#[cfg(feature = "desktop")]
pub mod win_window_fit;
pub mod wol;

#[cfg(feature = "desktop")]
pub use clipboard::{
    ArboardClipboardBackend, CLIPBOARD_FINGERPRINT_HISTORY_TTL,
    CLIPBOARD_FINGERPRINT_POOL_CAPACITY, CLIPBOARD_LOOP_SUPPRESSION_WINDOW,
    CLIPBOARD_LOOP_SUPPRESSION_WINDOW_MS, CLIPBOARD_PERCEPTUAL_MATCH_WINDOW,
    CLIPBOARD_PRIVACY_MARKER_FORMATS, ClipboardBackend, ClipboardChunkAssembler,
    ClipboardFingerprintSet, ClipboardImageChunk, ClipboardLoopSuppressor, ClipboardReadDecision,
    DEFAULT_CLIPBOARD_IMAGE_CHUNK_BYTES, MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES,
    MAX_CLIPBOARD_PAYLOAD_BYTES, MemoryClipboardBackend, PERCEPTUAL_CHANNEL_MASK,
    PERCEPTUAL_HASH_SIDE, PRE_PASTE_SYNC_BUDGET, PersistentClipboardWorkerBackend,
    SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES, SingleThreadClipboardDriver, SystemClipboardPort,
    canonical_clipboard_digest, canonical_file_list_digest, clipboard_changed_since,
    clipboard_fingerprints, contains_privacy_marker, decode_file_uri_list, decode_png_to_rgba,
    encode_file_uri_list, encode_rgba_to_png, encode_rgba_to_png_fitting_budget,
    is_privacy_marker_format, normalize_clipboard_line_endings, normalize_clipboard_payload,
    perceptual_image_hash, read_system_clipboard_files, split_clipboard_image_chunks,
    system_clipboard_change_sequence, system_clipboard_has_any_format,
    system_clipboard_privacy_marked, write_system_clipboard_files,
};
#[cfg(feature = "desktop")]
pub use linux_power::{
    DualLayerInhibitStatus, LinuxPowerControl, LinuxSleepInhibitBackend, LinuxSleepInhibitor,
    SessionInhibitProvider, linux_host_capabilities, parse_pactl_muted_output,
    parse_wpctl_muted_output, sanitize_linux_inhibit_reason,
};
#[cfg(feature = "desktop")]
pub use linux_service::{
    LINUX_AUTOSTART_DESKTOP_FILENAME, LINUX_SYSTEMD_IMPORT_ENV_COMMAND,
    LINUX_SYSTEMD_UNIT_FILENAME, LinuxAutoStart, LinuxDisplayEnvDiagnostic,
    LinuxDisplayEnvSnapshot, LinuxDisplaySessionKind, LinuxPermissionChecker,
    LinuxPermissionProbeSnapshot, diagnose_linux_systemd_user_env, escape_desktop_exec_arg,
    escape_systemd_exec_arg, evaluate_linux_permissions, render_systemd_user_unit,
    render_xdg_autostart_desktop, systemd_user_unit_path, xdg_autostart_desktop_path,
};
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub use mac_file_promise_drop::is_ns_file_promise_provider_available;
#[cfg(feature = "desktop")]
pub use mac_file_promise_drop::{
    MacFilePromiseSession, MacFilePromiseSpec, PromisedFileWriteReport,
    build_mac_file_promise_specs, infer_macos_uti, write_promised_file,
    write_promised_file_to_path, write_promised_file_with_cancel,
};
#[cfg(feature = "desktop")]
pub use mac_power::{
    MAC_ASSERTION_TYPE_DISPLAY_SLEEP, MAC_ASSERTION_TYPE_SYSTEM_SLEEP, MacPowerControl,
    MacSleepInhibitor, list_mac_installed_apps_v2, mac_host_capabilities,
    sanitize_mac_assertion_reason,
};
#[cfg(feature = "desktop")]
pub use mac_service::{
    MAC_LAUNCH_AGENT_FILENAME, MAC_LAUNCH_AGENT_LABEL, MAC_SETTINGS_ACCESSIBILITY_URL,
    MAC_SETTINGS_AUDIO_CAPTURE_URL, MAC_SETTINGS_AUDIO_URL, MAC_SETTINGS_PRIVACY_ROOT_URL,
    MAC_SETTINGS_SCREEN_CAPTURE_URL, MacAutoStart, MacPermissionChecker, TccPromptState,
    TccPromptTracker, escape_plist_xml, launch_agent_plist_path, mac_permission_settings_url,
    render_launch_agent_plist,
};
#[cfg(feature = "desktop")]
pub use mac_window_fit::{
    MAC_AX_MESSAGING_TIMEOUT_SECS, MacWindowFitBackend, decode_mac_window_id, encode_mac_window_id,
};
#[cfg(feature = "desktop")]
pub use pty_buffer::{
    ConhostFilterOutcome, ConhostHandshakeFilter, PTY_REATTACH_REDRAW_DELAY,
    PTY_REPLAY_RING_CAPACITY_BYTES, PtyReplayRingBuffer, ResolvedShellSpec, Utf8ChunkAccumulator,
    decorate_shell_program, resolve_shell_spec,
};
#[cfg(feature = "desktop")]
pub use pty_session::{PersistentPtyManager, PtyTeardownObserver, PtyTeardownPhase};
pub use unsupported::UnsupportedHostPlatformAdapter;
#[cfg(feature = "desktop")]
pub use viewport_ledger::{
    DEFAULT_DISCONNECT_GRACE_MS, DEFAULT_HANDOFF_TTL_MS, DisconnectOutcome, FitOutcome, FitRequest,
    HandoffMark, HostViewportFitController, IMMEDIATE_RESTORE_GRACE_MS, LEDGER_SCHEMA_VERSION,
    LedgerConfig, LedgerFile, LedgerOwner, MACOS_DRIFT_THRESHOLD, MAX_DISCONNECT_GRACE_MS,
    OwnerKind, PlacedWindowRecord, RecoveryReport, RestoreOutcome, RestoreReport,
    SWITCH_RESTORE_DEBOUNCE_MS, StartOutcome, UnsupportedWindowFitBackend,
    VIEWPORT_LEDGER_FILENAME, VIEWPORT_POLL_INTERVAL, ViewportLedger, WINDOWS_DRIFT_THRESHOLD,
    WindowFitBackend, WindowRect, WindowState, ZOOM_STEP_MAX, ZOOM_STEP_MIN,
    compute_mobile_target_rect, create_window_fit_backend, exceeds_drift,
    recover_host_display_and_viewport_on_startup, recover_viewport_ledger_on_startup,
    resolve_shared_viewport_ledger_path, resolve_shared_viewport_ledger_path_with_inputs,
    viewport_ledger_path,
};
#[cfg(feature = "desktop")]
pub use virtual_display::{
    DisplayAdapterInfo, DisplayModeCandidate, DisplayTopologyEntry, DisplayTopologySnapshot,
    OnlineIddInterfaces, OsProbeOnlyDisplayBackend, SystemVirtualDisplayPort, TopologyRestoreOp,
    TopologyRestorePlan, VIRTUAL_DISPLAY_STATE_FILENAME, VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION,
    VirtualDisplayDriverBackend, VirtualDisplayDriverKind, VirtualDisplayProbeReport,
    WindowsDisplayBackend, classify_virtual_driver, compute_primary_switch_shifts,
    device_name_from_token, evaluate_virtual_display_capability, format_disp_change_error,
    is_device_currently_attached, is_virtual_topology_entry, pick_plugged_virtual_adapter,
    plan_primary_detach_promotion, plan_topology_restore, probe_from_adapters,
    probe_online_idd_interfaces, rank_usable_virtual_adapters,
    rank_usable_virtual_adapters_with_preference, select_best_display_mode,
    should_try_preattached_preferred_first, slot_from_token, virtual_display_state_path,
};
#[cfg(feature = "desktop")]
pub use virtual_file_source::{
    DEFAULT_VIRTUAL_FILE_CHUNK_BYTES, MAX_VIRTUAL_FILE_NAME_UTF16_UNITS,
    SequentialVirtualFileStream, VirtualFileChunkSource, VirtualFileDescriptor, VirtualFileError,
    VirtualSeekOrigin, VirtualStreamState, sanitize_virtual_file_name,
    validate_virtual_file_descriptors,
};
#[cfg(feature = "desktop")]
pub use win_apps::{
    AppCatalogEntryV2Info, AppScanDirInputs, MAX_DISCOVERED_APPS, WinProcessInfo,
    WinRunningSnapshot, WinWindowInfo, build_windows_v2_entries, collect_windows_running_snapshot,
    decide_app_scan_dirs, decide_user_local_appdata, discover_apps_from_dirs, infer_app_icon_key,
    infer_windows_english_name, is_real_user_profile_sid, is_system_profile_path,
    launch_windows_remote_app, list_installed_apps_v2, list_windows_installed_apps,
    list_windows_installed_apps_v2, match_windows_running_app, normalize_win_path,
    resolve_app_scan_dirs, validate_launch_path,
};
#[cfg(feature = "desktop")]
pub use win_audio_endpoint::{
    AUDIO_ENDPOINT_STATE_FILENAME, AUDIO_ENDPOINT_STATE_SCHEMA_VERSION, AudioEndpointBackend,
    CaptureEndpointInfo, DefaultCaptureSnapshot, PairedVirtualMicRoute,
    PersistedAudioEndpointState, VirtualAudioFamily, VirtualMicRouteGuard,
    WindowsAudioEndpointManager, WindowsPolicyConfigBackend, audio_endpoint_state_path,
    classify_virtual_audio_family, classify_virtual_microphone_rank,
    deduplicate_audio_device_briefs, enumerate_paired_virtual_mic_devices,
    enumerate_paired_virtual_mics, has_paired_virtual_mic_endpoint,
    is_virtual_render_endpoint_name, probe_paired_virtual_mic, recover_audio_endpoint_on_startup,
    resolve_paired_virtual_mic_devices, select_best_virtual_microphone,
};
#[cfg(feature = "desktop")]
pub use win_display_mode::{
    COMMON_WINDOWS_DPI_SCALES, DISPLAY_DPI_MEMORY_FILENAME, DisplayRestoreTracker,
    PHYSICAL_DPI_STATE_FILENAME, PHYSICAL_DPI_STATE_SCHEMA_VERSION,
    PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE, PersistedPhysicalDpiEntry, PersistedPhysicalDpiState,
    PhysicalDpiRecoveryStore, PhysicalDpiRestoreReport, ResolutionDpiMemory,
    WINDOWS_DPI_SCALE_TABLE, ccd_relative_to_dpi_percent, compute_relative_dpi_scale,
    display_dpi_memory_path, filter_and_sort_display_modes, get_windows_display_scale,
    list_windows_display_modes, physical_display_dpi_state_path, recommended_dpi_for_resolution,
    recover_physical_display_dpi_on_startup, requires_virtual_display_fallback,
    resolve_default_physical_dpi_state_path, restore_windows_display_settings,
    select_closest_physical_mode, set_windows_display_mode, set_windows_display_scale,
};
#[cfg(feature = "desktop")]
pub use win_driver_setup::{
    BUILTIN_USERS_SID, BUNDLED_VDD_RELATIVE_DIR, DetectedVirtualDisplayDriver,
    DriverHealthProbeInputs, DriverHealthReport, DriverSetupAction, HOST_INSTALL_SERVICE_ARG,
    HOST_SETUP_STEAM_AUDIO_ARG, HOST_SETUP_VDD_ARG, HOST_UNINSTALL_SERVICE_ARG,
    MANAGED_VDD_MARKER_SCHEMA_VERSION, MTT_VDD_CONFIG_DIR, MTT_VDD_DEFAULT_HARDWARE_ID,
    MTT_VDD_OFFICIAL_URL, ManagedVddMarker, NNDESK_MANAGED_VDD_MARKER_FILENAME,
    VB_CABLE_OFFICIAL_URL, VirtualAudioDriverHealth, VirtualDisplayDriverHealth,
    find_bundled_vdd_dir, find_bundled_vdd_dir_near, find_inf_files_in_dir,
    find_oem_inf_in_pnputil_enum, find_steam_audio_driver_infs, find_steam_audio_driver_infs_in,
    find_steam_audio_driver_infs_in_roots, is_valid_inf_filename, is_valid_oem_inf_name,
    launch_elevated_host_driver_setup, parse_inf_catalog_filename, parse_inf_root_hardware_id,
    parse_published_oem_inf, probe_driver_health, resolve_host_exe_path_from,
    setup_bundled_vdd_driver, setup_steam_virtual_audio, summarize_driver_health,
    uninstall_managed_vdd_driver,
};
#[cfg(feature = "desktop")]
pub use win_drop_target::{
    normalized_drop_to_screen_point, resolve_drop_target_dir_at_point,
    resolve_system_default_drop_dir,
};
#[cfg(feature = "desktop")]
pub use win_host_ipc::{
    HOST_CONTROL_PIPE_NAME, HOST_CONTROL_PIPE_SDDL, HostAssistAuthModeDto,
    HostIncomingControllerDto, HostServiceAdoptPayload, HostServiceConfigPatch, HostServiceRequest,
    HostServiceResponse, HostServiceSnapshot, MAX_HOST_CONTROL_IPC_FRAME_BYTES,
    decode_host_ipc_frame, decode_host_secret_b64, encode_host_ipc_frame, encode_host_secret_b64,
    endpoint_id_from_ed25519_seed, read_host_ipc_frame, send_host_control_request,
    write_host_ipc_frame,
};
#[cfg(all(feature = "desktop", windows))]
pub use win_host_ipc::{
    create_host_control_pipe_server, verify_host_control_pipe_client,
    verify_host_control_pipe_server,
};
#[cfg(feature = "desktop")]
pub use win_idd_driver::{
    AMYUNI_IOCTL_PLUG, AMYUNI_USBMMIDD_GUID_U128, IddDriverController, IddDriverProtocol,
    IddDriverTransport, MAX_EXTENDED_VIRTUAL_DISPLAYS, MAX_TOTAL_ACTIVE_DISPLAYS,
    PARSEC_KEEPALIVE_INTERVAL, PARSEC_VDD_ADAPTER_GUID_U128, PARSEC_VDD_IOCTL_ADD,
    PARSEC_VDD_IOCTL_REMOVE, PARSEC_VDD_IOCTL_UPDATE, PARSEC_VDD_IOCTL_VERSION, PluggedIddSlot,
    SUDO_VDA_INTERFACE_GUID_U128, VirtualDisplayDiagKind, VirtualDisplayDiagnostic,
    VirtualDisplayMountMode, WindowsIddDriverTransport, encode_amyuni_plug_packet,
    encode_parsec_remove_buffer, validate_virtual_slot_quota,
};
#[cfg(feature = "desktop")]
pub use win_idd_mtt::{
    HardwareEncodeGpuBinding, MTT_VDD_DEFAULT_XML_PATH, MTT_VDD_PIPE_PATH, MttVddOpError,
    build_mtt_pipe_commands, probe_primary_hardware_encode_gpu, render_mtt_vdd_settings_xml,
    select_preferred_encode_gpu, send_mtt_pipe_commands, write_mtt_vdd_settings_xml,
};
#[cfg(feature = "desktop")]
pub use win_power::{
    InputLockGuard, SessionSystemControlGuard, SystemControlAdapter, SystemControlBackend,
    WINDOWS_AUTOSTART_VALUE_NAME, WINDOWS_RUN_SUBKEY, WindowsAutoStart, WindowsPermissionChecker,
    WindowsSleepInhibitor, WindowsSystemControlBackend, build_windows_autostart_command,
    evaluate_windows_permissions, windows_host_capabilities,
};
#[cfg(feature = "desktop")]
pub use win_privacy_curtain::{
    EmergencyPrivacyExitCallback, LLKHF_INJECTED_FLAG, PRIVACY_CURTAIN_NOTICE_TEXT,
    PRIVACY_EMERGENCY_EXIT_HINT_TEXT, PhysicalEmergencyHotkeyTracker, VK_CONTROL_CODE,
    VK_LCONTROL_CODE, VK_LMENU_CODE, VK_MENU_CODE, VK_P_CODE, VK_RCONTROL_CODE, VK_RMENU_CODE,
    current_windows_privacy_mode, register_privacy_emergency_exit_callback,
    set_windows_privacy_mode, shutdown_windows_privacy_curtain,
};
#[cfg(feature = "desktop")]
pub use win_service::{
    HostServiceRuntimeState, NNDESK_SERVICE_DISPLAY_NAME, NNDESK_SERVICE_NAME,
    ServiceDispatchHooks, WindowsServiceConfig, ensure_service_data_dir_acl,
    install_or_update_windows_service, install_windows_service, query_windows_service_status,
    run_windows_service_dispatcher, uninstall_windows_service, validate_service_name,
};
#[cfg(feature = "desktop")]
pub use win_session::{
    ActiveConsoleUserDirs, DesktopKind, ManagedWorkerProcess, SessionSnapshot,
    SessionSupervisorBackend, SpawnedWorkerHandle, WINDOWS_DEFAULT_DESKTOP,
    WINDOWS_WINLOGON_DESKTOP, WindowsSessionSupervisorBackend, active_console_session_id,
    build_worker_command_line, detect_input_desktop, is_session_locked,
    query_host_session_snapshot, quote_windows_command_arg, resolve_active_console_user_known_dirs,
    should_use_system_token_for_desktop, spawn_worker_in_session,
    sync_current_thread_to_active_input_desktop,
};
#[cfg(feature = "desktop")]
pub use win_virtual_file_drop::{
    DragOutCompleteCallback, VirtualFileClipboardSession, VirtualFileDragHandle,
    VirtualFileDragOutcome, begin_virtual_file_drag_out, current_os_thread_id,
    encode_file_descriptor_utf16, map_virtual_file_error_to_hresult_code,
    place_virtual_files_on_clipboard, spawn_virtual_file_drag_out,
    spawn_virtual_file_drag_with_runner, unix_secs_to_win32_filetime,
};
#[cfg(all(feature = "desktop", windows))]
pub use win_virtual_file_drop::{create_virtual_file_data_object, create_virtual_file_stream};
#[cfg(feature = "desktop")]
pub use win_window_fit::{WindowsWindowFitBackend, rect_from_ltrb, validate_hwnd_id};
pub use wol::{MAGIC_PACKET_LEN, UdpWakeOnLanPort, build_magic_packet};

/// 按当前目标操作系统与特性门控构造统一的宿主机电源与安全控制端口适配器；非桌面环境返回 `UnsupportedHostPlatformAdapter`。
pub fn create_host_power_control() -> Arc<dyn HostPowerControlPort> {
    #[cfg(all(feature = "desktop", windows))]
    {
        Arc::new(SystemControlAdapter::system())
    }
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    {
        Arc::new(MacPowerControl::new())
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    {
        Arc::new(LinuxPowerControl::new())
    }
    #[cfg(not(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    )))]
    {
        Arc::new(UnsupportedHostPlatformAdapter::new())
    }
}

/// 按当前目标操作系统与特性门控构造统一的开机自启配置端口适配器；非桌面环境返回 `UnsupportedHostPlatformAdapter`。
pub fn create_auto_start() -> Arc<dyn AutoStartPort> {
    #[cfg(all(feature = "desktop", windows))]
    {
        Arc::new(WindowsAutoStart::new())
    }
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    {
        Arc::new(MacAutoStart::new())
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    {
        Arc::new(LinuxAutoStart::new())
    }
    #[cfg(not(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    )))]
    {
        Arc::new(UnsupportedHostPlatformAdapter::new())
    }
}

/// 按当前目标操作系统与特性门控构造统一的防休眠/防息屏抑制端口适配器；非桌面环境返回 `UnsupportedHostPlatformAdapter`。
pub fn create_sleep_inhibitor() -> Arc<dyn SleepInhibitPort> {
    #[cfg(all(feature = "desktop", windows))]
    {
        Arc::new(WindowsSleepInhibitor::new())
    }
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    {
        Arc::new(MacSleepInhibitor::new())
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    {
        Arc::new(LinuxSleepInhibitor::new())
    }
    #[cfg(not(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    )))]
    {
        Arc::new(UnsupportedHostPlatformAdapter::new())
    }
}

/// 按当前目标操作系统与特性门控构造统一的平台系统权限探针端口适配器；非桌面环境返回 `UnsupportedHostPlatformAdapter`。
pub fn create_permission_checker() -> Arc<dyn PlatformPermissionPort> {
    #[cfg(all(feature = "desktop", windows))]
    {
        Arc::new(WindowsPermissionChecker::new())
    }
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    {
        Arc::new(MacPermissionChecker::new())
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    {
        Arc::new(LinuxPermissionChecker::new())
    }
    #[cfg(not(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    )))]
    {
        Arc::new(UnsupportedHostPlatformAdapter::new())
    }
}

/// 构造绑定 `audio_endpoint_state.json` 崩溃安全持久化的桌面系统音频端点路由适配器；非桌面目标返回 `UnsupportedHostPlatformAdapter`。
pub fn create_audio_endpoint_port(config_root: &Path) -> Arc<dyn AudioEndpointPort> {
    #[cfg(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    ))]
    {
        Arc::new(WindowsAudioEndpointManager::new(audio_endpoint_state_path(
            config_root,
        )))
    }
    #[cfg(not(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    )))]
    {
        let _ = config_root;
        Arc::new(UnsupportedHostPlatformAdapter::new())
    }
}

/// 构造基于 `portable-pty` 的命名持久化终端会话池适配器（上限 5 个会话，仅 `desktop` 特性启用）。
#[cfg(feature = "desktop")]
pub fn create_persistent_terminal_port() -> Arc<dyn PersistentTerminalPort> {
    Arc::new(PersistentPtyManager::new())
}
