//! NNDesk 桌面端唯一组合根（`DesktopRuntime`）：
//! 统一装配存储、加密身份、账号云同步、Iroh 传输、mDNS 局域网发现、硬件编解码探针、
//! 被控端宿主服务、主控端单连接多屏会话管理器、文件传输追踪器、端口映射与持久化 PTY 池。
//!
//! @author kongweiguang

#[path = "runtime_lightweight.rs"]
mod lightweight;
#[path = "runtime_sessions.rs"]
mod sessions;
#[path = "runtime_types.rs"]
mod types;

pub use types::{
    WindowCommand, map_ui_assist_auth_mode, primary_local_display_spec,
    resolve_launch_auth_strategy, select_auth_method_for_challenge,
};

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use crossbeam_channel::{Receiver, Sender, unbounded};
use nndesk_application::{
    AppError, AssistAuthMode as AppAssistAuthMode, DefaultHostAuthVerifier, DeviceDirectoryService,
    FileTransferService, HostSessionConfig, HostSessionOrchestrator, InstalledAppDescriptor,
    PortForwardService, TokioTaskExecutor,
    ports::{
        audio::AudioEndpointPort,
        media::{DisplayInfo, VirtualDisplayPort},
        storage::{AppSettings, DeviceRepository, SecretVault, SettingsStore},
        system::{ClipboardPort, HostPowerControlPort, PlatformPermissionPort, WakeOnLanPort},
        terminal::PersistentTerminalPort,
        transport::{LanDiscovery, PeerTransport},
    },
};
use nndesk_domain::{Device, DeviceId, EndpointIdentity, PortMappingRule};
use nndesk_infrastructure::{
    DataDirLayout, DriverHealthReport, EncryptedSecretVault, HostServiceConfigPatch,
    LocalSealedKeyFileProvider, NNDESK_SERVICE_NAME, NodeIdentityStore, SqliteDeviceRepository,
    SystemClipboardPort, SystemVirtualDisplayPort, TomlSettingsStore, UdpWakeOnLanPort,
    UnattendedPasswordStore, create_audio_endpoint_port, create_host_power_control,
    create_permission_checker, create_persistent_terminal_port, create_sleep_inhibitor,
    encode_host_secret_b64, probe_driver_health, query_windows_service_status,
    virtual_display_state_path,
};
use nndesk_media::{
    CaptureFactory, CodecProbeReport, has_audio_capture_endpoint, has_audio_playback_endpoint,
    has_paired_virtual_mic_endpoint, probe_local_codecs,
};
use nndesk_transport::{
    EndpointConfig, IrohTransportEndpoint, LanDiscoveryConfig, MdnsLanDiscovery,
};
use nndesk_ui::{HostServiceStatusSnapshot, PeripheralDriverSnapshot};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use crate::{
    account_sync::{ACCOUNT_SESSION_VAULT_KEY, AccountSyncInit, AccountSyncManager},
    desktop_prefs::DesktopPrefsManager,
    host_service::{HostRuntimeDeps, HostRuntimeService},
    port_forward_runtime::PortForwardRuntime,
    service_host_client::{ServiceHostClient, map_ui_auth_mode_to_dto},
    shared_peer::{
        current_device_os, display_infos_to_descriptors, generate_pin_entropy,
        resolve_effective_device_name,
    },
    transfer_manager::TransferManager,
    update_manager::UpdateManager,
    viewer_session::LiveViewerSession,
};

const STARTUP_RELAY_WARMUP: Duration = Duration::from_secs(4);
pub(crate) const VIEWER_CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
const PIN_WATCHDOG_INTERVAL: Duration = Duration::from_secs(10);

/// 加密 Vault 中持久化无人值守挑战响应密钥的命名键。
pub const UNATTENDED_CHALLENGE_SECRET_VAULT_KEY: &str = "nndesk/unattended/challenge-secret/v1";
/// 系统服务委派模式下桌面端作为独立主控端使用的持久化 Ed25519 种子键名（避免与系统服务复用同一 `EndpointId`）。
pub const VIEWER_IDENTITY_SEED_VAULT_KEY: &str = "nndesk/identity/viewer-ed25519-seed/v1";

/// 未打开远程桌面窗口时按设备缓存的免视频轻量 Plane 0+3 连接句柄。
pub(crate) struct CachedFileTransport {
    pub(crate) generation: u64,
    pub(crate) device_id: DeviceId,
    pub(crate) transport: Arc<dyn PeerTransport>,
    pub(crate) cancel: CancellationToken,
    pub(crate) installed_apps_cache: Arc<Mutex<Vec<InstalledAppDescriptor>>>,
    pub(crate) installed_apps_waiters:
        Arc<Mutex<Vec<tokio::sync::oneshot::Sender<Vec<InstalledAppDescriptor>>>>>,
}

/// 桌面端唯一组合根：持有全部六层真实适配实例、共享执行器与活跃主控会话注册表。
pub struct DesktopRuntime {
    pub layout: DataDirLayout,
    pub runtime_handle: tokio::runtime::Handle,
    pub executor: Arc<TokioTaskExecutor>,
    pub codec_report: CodecProbeReport,
    pub displays: Vec<DisplayInfo>,
    pub device_repo: Arc<SqliteDeviceRepository>,
    pub settings_store: Arc<TomlSettingsStore>,
    pub vault: Arc<EncryptedSecretVault>,
    pub identity_store: NodeIdentityStore,
    pub password_store: UnattendedPasswordStore,
    pub prefs: Arc<DesktopPrefsManager>,
    pub permission_checker: Arc<dyn PlatformPermissionPort>,
    pub power_control: Arc<dyn HostPowerControlPort>,
    pub clipboard: Arc<SystemClipboardPort>,
    pub wol: Arc<UdpWakeOnLanPort>,
    pub virtual_display: Arc<SystemVirtualDisplayPort>,
    pub audio_endpoint: Arc<dyn AudioEndpointPort>,
    pub terminal_port: Arc<dyn PersistentTerminalPort>,
    pub endpoint: Arc<IrohTransportEndpoint>,
    pub lan_discovery: Option<Arc<MdnsLanDiscovery>>,
    pub directory: Arc<DeviceDirectoryService>,
    pub file_transfer: Arc<FileTransferService>,
    pub transfer_manager: Arc<TransferManager>,
    pub port_forward: Arc<PortForwardService>,
    pub port_forward_runtime: Arc<PortForwardRuntime>,
    pub host_orchestrator: Arc<HostSessionOrchestrator>,
    pub host_service: Arc<HostRuntimeService>,
    pub service_host: Option<Arc<ServiceHostClient>>,
    pub account_sync: Arc<AccountSyncManager>,
    pub update_manager: Arc<UpdateManager>,
    allow_file_transfer: Arc<AtomicBool>,
    pub(crate) current_pin: Arc<Mutex<String>>,
    pub(crate) pin_watchdog_cancel: CancellationToken,
    pub(super) cached_settings: Arc<Mutex<AppSettings>>,
    pub(crate) cached_driver_report: Mutex<Option<DriverHealthReport>>,
    pub(crate) cached_peripheral_drivers: Mutex<PeripheralDriverSnapshot>,
    pub(crate) cached_host_service_status: Mutex<HostServiceStatusSnapshot>,
    pub(crate) host_service_status_refreshed_at: Mutex<Instant>,
    pub(crate) cached_devices: RwLock<Vec<Device>>,
    pub(crate) devices_refreshed_at: Mutex<Instant>,
    pub(crate) port_forward_owners: Mutex<HashMap<Uuid, DeviceId>>,
    pub(crate) active_terminal_devices: Mutex<HashSet<DeviceId>>,
    pub(crate) active_transfer_devices: Mutex<HashSet<DeviceId>>,
    pub(crate) viewer_sessions: Mutex<Vec<Arc<LiveViewerSession>>>,
    pub(crate) file_transports: Mutex<HashMap<EndpointIdentity, CachedFileTransport>>,
    pub(crate) file_transport_generation: AtomicU64,
    pub(crate) window_cmd_tx: Sender<WindowCommand>,
    pub(super) window_cmd_rx: Mutex<Option<Receiver<WindowCommand>>>,
}

impl DesktopRuntime {
    /// 启动完整桌面组合根：加载身份、设置、音频端点崩溃自愈、虚拟屏自愈、编解码探针、Iroh、mDNS 与被控服务。
    pub async fn start(
        runtime_handle: tokio::runtime::Handle,
        layout: DataDirLayout,
        loopback_only: bool,
    ) -> Result<Arc<Self>, AppError> {
        let executor = Arc::new(TokioTaskExecutor::new(runtime_handle.clone()));
        let device_repo = Arc::new(SqliteDeviceRepository::open(layout.devices_db_path())?);
        let settings_store = Arc::new(TomlSettingsStore::from_layout(&layout));
        let mut settings = settings_store.load().await?;
        let effective_name = resolve_effective_device_name(&settings.device_name);
        if settings.revision > 0 && settings.device_name != effective_name {
            let expected_rev = settings.revision;
            settings.device_name = effective_name.clone();
            if let Ok(saved) = settings_store
                .save_if_revision_matches(&settings, expected_rev)
                .await
            {
                settings = saved;
            }
        } else {
            settings.device_name = effective_name;
        }
        let vault = if loopback_only {
            let local_provider = Arc::new(LocalSealedKeyFileProvider::new(
                layout.local_vault_key_path(),
            ));
            Arc::new(EncryptedSecretVault::new(
                layout.vault_path(),
                local_provider,
            ))
        } else {
            Arc::new(EncryptedSecretVault::with_keyring_and_fallback(&layout))
        };
        let vault_port: Arc<dyn SecretVault> = vault.clone();
        let identity_store = NodeIdentityStore::new(Arc::clone(&vault_port));
        let password_store = UnattendedPasswordStore::new(Arc::clone(&vault_port));
        let host_seed = identity_store.load_or_create_seed().await?;
        let prefs = Arc::new(DesktopPrefsManager::load_with_isolation(
            layout.root(),
            loopback_only,
        ));
        let ui_prefs = prefs.ui_preferences();
        let (window_cmd_tx, window_cmd_rx) = unbounded();
        let isolated_env = loopback_only
            || std::env::var_os(nndesk_infrastructure::CONFIG_ROOT_ENV_VAR)
                .is_some_and(|v| !v.is_empty());

        let saved_unattended_secret = vault
            .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
            .await
            .ok()
            .flatten()
            .map(zeroize::Zeroizing::new)
            .filter(|secret| !secret.is_empty());
        let saved_account_session_json = vault
            .load_secret(ACCOUNT_SESSION_VAULT_KEY)
            .await
            .ok()
            .flatten()
            .and_then(|raw| String::from_utf8(raw).ok())
            .filter(|s| !s.trim().is_empty());

        // Windows 生产环境若后台系统服务处于 Running / StartPending，则进入“服务委派模式”：
        // 1. 先有界连接控制面命名管道并平滑移交 `host_seed` 与全套配置给服务（老设备 ID 零变化）；
        // 2. 桌面端改用独立持久化 `viewer_seed` 绑定 P2P 端点，仅作主控端，彻底杜绝与系统服务双监听脑裂。
        let service_host: Option<Arc<ServiceHostClient>> = if cfg!(windows) && !isolated_env {
            let service_active = query_windows_service_status(NNDESK_SERVICE_NAME)
                .map(|state| state.is_active_or_starting())
                .unwrap_or(false);
            if service_active {
                let initial_patch = HostServiceConfigPatch {
                    device_name: Some(settings.device_name.clone()),
                    relay_policy: Some(settings.relay_policy.clone()),
                    access_policy: Some(settings.access_policy.clone()),
                    enable_lan_discovery: Some(settings.enable_lan_discovery),
                    assist_auth_mode: Some(map_ui_auth_mode_to_dto(ui_prefs.assist_auth_mode)),
                    allow_file_transfer: Some(ui_prefs.allow_assist_file_transfer),
                    allow_same_account: Some(ui_prefs.allow_same_account_control),
                    unattended_secret_b64: Some(
                        saved_unattended_secret
                            .as_ref()
                            .map(|sec| encode_host_secret_b64(sec.as_slice())),
                    ),
                    account_session_json: Some(saved_account_session_json.clone()),
                    preferred_virtual_display: Some(
                        ui_prefs.preferred_virtual_display_driver.clone(),
                    ),
                    preferred_virtual_audio: Some(ui_prefs.preferred_virtual_audio_driver.clone()),
                };
                Some(
                    ServiceHostClient::connect_and_adopt(
                        runtime_handle.clone(),
                        *host_seed,
                        settings.device_name.clone(),
                        initial_patch,
                        window_cmd_tx.clone(),
                    )
                    .await,
                )
            } else {
                None
            }
        } else {
            None
        };
        let endpoint_seed = if service_host.is_some() {
            load_or_create_viewer_seed(&vault).await?
        } else {
            host_seed
        };

        let permission_checker = create_permission_checker();
        let power_control = create_host_power_control();
        let clipboard = Arc::new(SystemClipboardPort::system());
        let wol = Arc::new(UdpWakeOnLanPort::new());
        let virtual_display = Arc::new(SystemVirtualDisplayPort::with_state_file(
            virtual_display_state_path(layout.root()),
        ));
        virtual_display.set_preferred_driver(ui_prefs.preferred_virtual_display_driver.clone());
        if let Err(err) = virtual_display.restore_all() {
            warn!("启动自检还原历史虚拟显示器状态失败：{err}");
        }
        let audio_endpoint = create_audio_endpoint_port(layout.root());
        if !loopback_only && let Err(err) = audio_endpoint.recover_stale_endpoint_on_startup() {
            warn!("启动自检还原历史默认麦克风端点失败：{err}");
        }
        let terminal_port = create_persistent_terminal_port();

        let (codec_report, displays, use_acceptance_capturer) = tokio::task::spawn_blocking(|| {
            let report = probe_local_codecs();
            let raw_displays = CaptureFactory::enumerate_displays().unwrap_or_default();
            let (displays, fallback) = Self::probe_acceptance_host_capture_fallback(raw_displays);
            (report, displays, fallback)
        })
        .await
        .map_err(|err| AppError::Internal(format!("后台探测本机媒体能力失败：{err}")))?;
        let display_descriptors = display_infos_to_descriptors(&displays);
        info!(
            hw_encoder = codec_report.has_hardware_encoder(),
            hw_decoder = codec_report.has_hardware_decoder(),
            displays = displays.len(),
            "本机编解码器与显示器能力探测完成"
        );

        let mut ep_config = if loopback_only {
            EndpointConfig::loopback().with_secret_key(*endpoint_seed)
        } else {
            EndpointConfig::default()
                .with_secret_key(*endpoint_seed)
                .with_relay_policy(settings.relay_policy.clone())
                .with_mdns(false)
                .with_online_timeout(STARTUP_RELAY_WARMUP)
        };
        // 委派模式下桌面端仅作为纯主控端，从 QUIC ALPN 层直接关闭入站监听，杜绝任何外部误连桌面节点。
        if service_host.is_some() {
            ep_config.accept_incoming = false;
        }
        let endpoint = Arc::new(IrohTransportEndpoint::bind(ep_config).await?);

        let lan_discovery = if !loopback_only {
            match MdnsLanDiscovery::attach_to_transport(&endpoint, LanDiscoveryConfig::default())
                .await
            {
                Ok(mdns) => {
                    // 委派模式下由系统服务对外 mDNS 广播真实被控节点，桌面端仅做被动局域网发现，不广播纯主控身份。
                    if settings.enable_lan_discovery && service_host.is_none() {
                        let _ = mdns
                            .start_advertising(&settings.device_name, current_device_os())
                            .await;
                    }
                    Some(mdns)
                }
                Err(err) => {
                    warn!("局域网 mDNS 发现初始化失败，已降级继续运行：{err}");
                    None
                }
            }
        } else {
            None
        };

        let lan_port: Option<Arc<dyn LanDiscovery>> = lan_discovery
            .as_ref()
            .map(|mdns| Arc::clone(mdns) as Arc<dyn LanDiscovery>);
        let repo_port: Arc<dyn DeviceRepository> = device_repo.clone();
        let wol_port: Option<Arc<dyn WakeOnLanPort>> = Some(wol.clone());
        let directory = Arc::new(DeviceDirectoryService::new(repo_port, lan_port, wol_port));
        let raw_initial_devices = directory.list_merged_devices().await.unwrap_or_default();

        let file_transfer = Arc::new(FileTransferService::new());
        let transfer_manager = TransferManager::new(Arc::clone(&file_transfer));
        {
            let tx_transfer = window_cmd_tx.clone();
            let last_notified = Mutex::new(Instant::now() - Duration::from_millis(200));
            transfer_manager.set_on_progress_change(Arc::new(move || {
                let mut guard = last_notified.lock().unwrap_or_else(|p| p.into_inner());
                if guard.elapsed() >= Duration::from_millis(80) {
                    *guard = Instant::now();
                    let _ = tx_transfer.send(WindowCommand::RefreshTransferSnapshots);
                }
            }));
        }

        let port_forward = Arc::new(PortForwardService::new());
        let mut pf_owners = HashMap::new();
        for persisted in prefs.persisted_port_forward_rules() {
            if let Some(dev_id) = persisted.device_id {
                pf_owners.insert(persisted.rule.id, dev_id);
            }
            let restored = PortMappingRule {
                enabled: false,
                ..persisted.rule
            };
            if let Err(err) = port_forward.upsert_rule(restored) {
                warn!("恢复持久化端口映射规则失败，已跳过：{err}");
            }
        }
        let port_forward_runtime = Arc::new(PortForwardRuntime::new());

        let host_config = HostSessionConfig {
            host_name: settings.device_name.clone(),
            host_os: current_device_os(),
            capabilities: codec_report.host_capabilities(),
            displays: display_descriptors,
            default_profile: settings.default_profile.clone(),
        };
        let vdisp_port: Arc<dyn VirtualDisplayPort> = virtual_display.clone();
        let host_orchestrator = Arc::new(HostSessionOrchestrator::new(
            settings.access_policy.clone(),
            host_config,
            Arc::new(DefaultHostAuthVerifier),
            Some(vdisp_port),
        )?);
        // 冷启动仅探测一次外设驱动健康状态，并复用同一份报告同时构建 UI 快照与宿主能力矩阵，
        // 消除重复探测与 `PermissionRestricted` 场景下的冷启动/刷新能力位漂移。
        let init_pref_display = ui_prefs.preferred_virtual_display_driver.clone();
        let init_pref_audio = ui_prefs.preferred_virtual_audio_driver.clone();
        let (
            initial_peripheral_drivers,
            initial_driver_report,
            media_mic_ok,
            playback_ok,
            capture_ok,
        ) = tokio::task::spawn_blocking(move || {
            let report = probe_driver_health();
            let snapshot = crate::ui_bridge::map_driver_health_to_snapshot_with_prefs(
                &report,
                init_pref_display.as_deref(),
                init_pref_audio.as_deref(),
            );
            (
                snapshot,
                Some(report),
                has_paired_virtual_mic_endpoint(),
                has_audio_playback_endpoint(),
                has_audio_capture_endpoint(),
            )
        })
        .await
        .unwrap_or_else(|_| {
            (
                PeripheralDriverSnapshot::default(),
                None,
                false,
                false,
                false,
            )
        });

        let mut platform_caps = power_control.capabilities();
        if let Some(ref report) = initial_driver_report {
            crate::ui_bridge::sync_host_capabilities_from_driver_report(
                &mut platform_caps,
                report,
                media_mic_ok,
                playback_ok,
                capture_ok,
            );
        } else {
            platform_caps.supports_system_audio = capture_ok;
            platform_caps.supports_mic_passthrough = media_mic_ok;
            platform_caps.supports_voice_intercom = playback_ok;
        }
        platform_caps.supports_clipboard = true;
        platform_caps.supports_remote_terminal = true;
        if platform_caps.missing_permissions.is_empty() {
            platform_caps.missing_permissions =
                permission_checker.check_permissions().missing_permissions;
        }
        host_orchestrator.set_platform_capabilities(platform_caps);

        let mut has_unattended_secret = false;
        if let Some(secret) = saved_unattended_secret {
            host_orchestrator.set_unattended_secret(Some(secret.to_vec()));
            has_unattended_secret = true;
        }
        let effective_auth_mode = if prefs.has_explicit_ui_preferences() {
            map_ui_assist_auth_mode(ui_prefs.assist_auth_mode)
        } else if settings.access_policy.allow_unattended && has_unattended_secret {
            AppAssistAuthMode::Both
        } else {
            AppAssistAuthMode::TempPinOnly
        };
        host_orchestrator.set_assist_auth_mode(effective_auth_mode);
        let initial_pin = host_orchestrator
            .rotate_temporary_pin_with_policy(generate_pin_entropy()?, Utc::now())?;

        let allow_file_transfer = Arc::new(AtomicBool::new(ui_prefs.allow_assist_file_transfer));
        let clip_port: Option<Arc<dyn ClipboardPort>> = Some(clipboard.clone());
        let mut host_deps = HostRuntimeDeps::production(
            Arc::clone(&endpoint),
            Arc::clone(&host_orchestrator),
            Arc::clone(&file_transfer),
            clip_port,
            displays.clone(),
            prefs.resolve_download_dir(),
        );
        host_deps.system_control = Arc::clone(&power_control);
        host_deps.audio_endpoint = (!loopback_only).then(|| Arc::clone(&audio_endpoint));
        host_deps.terminal_port = Some(Arc::clone(&terminal_port));
        host_deps.sleep_inhibitor = (!loopback_only).then(create_sleep_inhibitor);
        let prefs_for_dir = Arc::clone(&prefs);
        host_deps.download_dir_resolver = Arc::new(move || prefs_for_dir.resolve_download_dir());
        host_deps.allow_file_transfer = Arc::clone(&allow_file_transfer);
        host_deps.apply_acceptance_capturer_fallback(use_acceptance_capturer);
        let tx_host_state = window_cmd_tx.clone();
        host_deps.on_sessions_changed = Some(Arc::new(move || {
            let _ = tx_host_state.send(WindowCommand::SyncIncomingHostState);
        }));
        let host_service = if service_host.is_some() {
            HostRuntimeService::start_inactive(host_deps)
        } else {
            let svc = HostRuntimeService::start(&runtime_handle, host_deps);
            svc.set_preferred_virtual_mic(ui_prefs.preferred_virtual_audio_driver.clone());
            svc
        };
        if !isolated_env && service_host.is_none() {
            let fallback_displays = displays.clone();
            host_service.set_drop_target_resolver(Arc::new(
                move |display_id, x_norm, y_norm, fallback_dir| {
                    let live_displays = CaptureFactory::enumerate_displays()
                        .ok()
                        .filter(|list| !list.is_empty())
                        .unwrap_or_else(|| fallback_displays.clone());
                    if let Some((screen_x, screen_y)) =
                        nndesk_infrastructure::normalized_drop_to_screen_point(
                            &live_displays,
                            display_id,
                            x_norm,
                            y_norm,
                        )
                    {
                        nndesk_infrastructure::resolve_drop_target_dir_at_point(
                            screen_x,
                            screen_y,
                            fallback_dir,
                        )
                    } else {
                        nndesk_infrastructure::resolve_system_default_drop_dir(fallback_dir)
                    }
                },
            ));
        }

        let cached_settings = Arc::new(Mutex::new(settings.clone()));
        let account_sync = AccountSyncManager::new(AccountSyncInit {
            runtime_handle: runtime_handle.clone(),
            vault: Arc::clone(&vault),
            device_repo: Arc::clone(&device_repo),
            settings_store: Arc::clone(&settings_store),
            cached_settings: Arc::clone(&cached_settings),
            endpoint: Arc::clone(&endpoint),
            host_orchestrator: Arc::clone(&host_orchestrator),
            initial_policy: settings.access_policy.clone(),
            allow_same_account: ui_prefs.allow_same_account_control,
            device_name: settings.device_name.clone(),
            service_host: service_host.clone(),
        })
        .map_err(AppError::Internal)?;

        if service_host.is_none() {
            let sync_for_hook = Arc::clone(&account_sync);
            host_service.set_pre_handshake_hook(Arc::new(move |peer_ep| {
                let sync = Arc::clone(&sync_for_hook);
                Box::pin(async move {
                    sync.refresh_trust_for_incoming_peer(&peer_ep).await;
                })
            }));
        }

        let sync_restore = Arc::clone(&account_sync);
        runtime_handle.spawn(async move {
            sync_restore.restore_saved_session().await;
        });

        let current_pin = Arc::new(Mutex::new(initial_pin.code().to_owned()));
        let pin_watchdog_cancel = CancellationToken::new();
        if service_host.is_none() {
            let pin_orch = Arc::clone(&host_orchestrator);
            let pin_cache = Arc::clone(&current_pin);
            let cancel = pin_watchdog_cancel.clone();
            runtime_handle.spawn(async move {
                let mut interval = tokio::time::interval(PIN_WATCHDOG_INTERVAL);
                interval.tick().await;
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = interval.tick() => {
                            if let Ok(entropy) = generate_pin_entropy()
                                && let Ok(pin) = pin_orch.ensure_fresh_temporary_pin(entropy, Utc::now())
                            {
                                *pin_cache.lock().unwrap_or_else(|p| p.into_inner()) =
                                    pin.code().to_owned();
                            }
                        }
                    }
                }
            });
        }

        let update_manager = UpdateManager::new(
            layout.root().join("updates"),
            runtime_handle.clone(),
            window_cmd_tx.clone(),
        );
        update_manager.run_startup_maintenance(!loopback_only);

        let initial_host_service_status = if isolated_env {
            HostServiceStatusSnapshot::default()
        } else {
            crate::ui_bridge::probe_host_service_snapshot(service_host.is_some())
        };

        let rt = Arc::new(Self {
            layout,
            runtime_handle,
            executor,
            codec_report,
            displays,
            device_repo,
            settings_store,
            vault,
            identity_store,
            password_store,
            prefs,
            permission_checker,
            power_control,
            clipboard,
            wol,
            virtual_display,
            audio_endpoint,
            terminal_port,
            endpoint,
            lan_discovery,
            directory,
            file_transfer,
            transfer_manager,
            port_forward,
            port_forward_runtime,
            host_orchestrator,
            host_service,
            service_host,
            account_sync,
            update_manager,
            allow_file_transfer,
            current_pin,
            pin_watchdog_cancel,
            cached_settings,
            cached_driver_report: Mutex::new(initial_driver_report),
            cached_peripheral_drivers: Mutex::new(initial_peripheral_drivers),
            cached_host_service_status: Mutex::new(initial_host_service_status),
            host_service_status_refreshed_at: Mutex::new(Instant::now()),
            cached_devices: RwLock::new(Vec::new()),
            devices_refreshed_at: Mutex::new(Instant::now()),
            port_forward_owners: Mutex::new(pf_owners),
            active_terminal_devices: Mutex::new(HashSet::new()),
            active_transfer_devices: Mutex::new(HashSet::new()),
            viewer_sessions: Mutex::new(Vec::new()),
            file_transports: Mutex::new(HashMap::new()),
            file_transport_generation: AtomicU64::new(1),
            window_cmd_tx,
            window_cmd_rx: Mutex::new(Some(window_cmd_rx)),
        });
        rt.set_cached_devices(raw_initial_devices);
        Ok(rt)
    }
}

/// 加载或创建桌面端在系统服务委派模式下专用的 32 字节纯主控 Ed25519 种子（独立于被控端 `host_seed`）。
async fn load_or_create_viewer_seed(
    vault: &EncryptedSecretVault,
) -> Result<zeroize::Zeroizing<[u8; 32]>, AppError> {
    if let Ok(Some(raw)) = vault.load_secret(VIEWER_IDENTITY_SEED_VAULT_KEY).await
        && let Ok(existing) = <[u8; 32]>::try_from(raw.as_slice())
    {
        return Ok(zeroize::Zeroizing::new(existing));
    }
    let mut seed = zeroize::Zeroizing::new([0u8; 32]);
    getrandom::fill(seed.as_mut_slice())
        .map_err(|err| AppError::Internal(format!("生成桌面主控端随机身份种子失败：{err}")))?;
    vault
        .store_secret(VIEWER_IDENTITY_SEED_VAULT_KEY, seed.as_slice())
        .await?;
    Ok(seed)
}
