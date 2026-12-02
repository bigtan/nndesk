//! GPUI 原生窗口编排层：负责主控制台无框窗口（980×640）、独立远程桌面会话窗口、
//! 16ms 视频帧槽驱动、500ms 遥测同步与显式隔离验收模式（`NNDESK_ACCEPTANCE_MODE`）。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use gpui_kit::{
    App, AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowOptions,
    component::TitleBar, px, size,
};
use nndesk_application::{
    DefaultHostAuthVerifier, FileTransferService, HostSessionConfig, HostSessionOrchestrator,
    ShutdownDeadline, ports::storage::ThemePreference,
};
use nndesk_domain::{AccessMode, AccessPolicy, Device, DeviceOs, EndpointIdentity, StreamProfile};
use nndesk_infrastructure::CONFIG_ROOT_ENV_VAR;
use nndesk_media::{CaptureFactory, FrameBufferPool};
use nndesk_transport::{
    EndpointConfig, IrohTransportEndpoint, TransportEndpoint, build_share_ticket,
};
use nndesk_ui::{MainConsoleView, RemoteSessionView, SessionLaunchRequest, application_title};
use tracing::{info, warn};

use crate::{
    acceptance_capturer::AcceptanceDesktopCapturer,
    host_service::{HostRuntimeDeps, HostRuntimeService},
    runtime::{DesktopRuntime, WindowCommand},
    session_bridge::DesktopSessionBridge,
    shared_peer::{current_device_os, display_infos_to_descriptors, generate_pin_entropy},
    viewer_session::LiveViewerSession,
};

const CONSOLE_WIDTH: f32 = 980.0;
const CONSOLE_HEIGHT: f32 = 640.0;
const CONSOLE_MIN_WIDTH: f32 = 780.0;
const CONSOLE_MIN_HEIGHT: f32 = 520.0;
const SESSION_WIDTH: f32 = 1280.0;
const SESSION_HEIGHT: f32 = 760.0;
const SESSION_MIN_WIDTH: f32 = 800.0;
const SESSION_MIN_HEIGHT: f32 = 500.0;

/// 显式隔离验收环境变量名（仅当同时设置 `NNDESK_CONFIG_ROOT` 时生效，绝不侵入正常启动）。
const ACCEPTANCE_MODE_ENV_VAR: &str = "NNDESK_ACCEPTANCE_MODE";

/// 仅用于 `NNDESK_ACCEPTANCE_MODE=session-loopback` 隔离验收的独立本机被控对端句柄（避开 Iroh 禁止自连限制）。
struct AcceptanceLoopbackHost {
    endpoint: Arc<IrohTransportEndpoint>,
    service: Arc<HostRuntimeService>,
    share_ticket: String,
    pin: String,
}

impl AcceptanceLoopbackHost {
    /// 拉起独立回环被控端供验收模式真实建链与推流，并在窗口退出后有界回收。
    fn start(desktop_runtime: &DesktopRuntime) -> Option<Self> {
        let rt = desktop_runtime.runtime_handle.clone();
        let codec_caps = desktop_runtime.codec_report.host_capabilities();
        let displays = desktop_runtime.displays.clone();
        let download_dir = desktop_runtime.layout.root().join("acceptance-downloads");
        rt.block_on(rt.spawn(async move {
            // 优先探测真实 DXGI 桌面采集；若当前处于非交互自动化验收桌面（0x80070005），自动切换为
            // 1280×720 拟真桌面动态帧源，仍 100% 走真实硬件编码 → 双 Iroh QUIC → 硬解渲染闭环。
            let dxgi_probe_err = tokio::task::spawn_blocking(|| {
                let pool = FrameBufferPool::new(1, 16 * 1024 * 1024);
                CaptureFactory::create(Some(0), pool)
                    .err()
                    .map(|err| err.to_string())
            })
            .await
            .ok()
            .flatten();
            let use_synthetic_fallback = dxgi_probe_err.is_some();
            if let Some(err) = &dxgi_probe_err {
                warn!(
                    "验收回环模式 DXGI 桌面采集受限，切换至 1280×720 拟真桌面动态帧源（仍全链路走真实硬件编解码与 Iroh）：{err}"
                );
            }
            let effective_displays = if use_synthetic_fallback {
                vec![AcceptanceDesktopCapturer::display_info(1280, 720)]
            } else {
                displays
            };

            let endpoint = Arc::new(
                IrohTransportEndpoint::bind(EndpointConfig::loopback())
                    .await
                    .ok()?,
            );
            let peer_addr = endpoint.local_peer_address().ok()?;
            let host_config = HostSessionConfig {
                host_name: "nndesk-loopback-host".to_owned(),
                host_os: current_device_os(),
                capabilities: codec_caps,
                displays: display_infos_to_descriptors(&effective_displays),
                default_profile: StreamProfile::balanced(),
            };
            let orchestrator = Arc::new(
                HostSessionOrchestrator::new(
                    AccessPolicy::default(),
                    host_config,
                    Arc::new(DefaultHostAuthVerifier),
                    None,
                )
                .ok()?,
            );
            let pin = orchestrator
                .rotate_temporary_pin(generate_pin_entropy().ok()?, Utc::now(), 1800, false)
                .ok()?
                .code()
                .to_owned();
            let mut deps = HostRuntimeDeps::production(
                Arc::clone(&endpoint),
                orchestrator,
                Arc::new(FileTransferService::new()),
                None,
                effective_displays,
                download_dir,
            );
            if use_synthetic_fallback {
                deps.prefer_vram_zero_copy = false;
                deps.enable_audio_capture = false;
                deps.capturer_builder =
                    Arc::new(|_, _| Ok(Box::new(AcceptanceDesktopCapturer::new(1280, 720))));
            }
            let service = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);
            let share_ticket = build_share_ticket(
                peer_addr,
                Some("nndesk-loopback-host".to_owned()),
                Some(current_device_os()),
            )
            .ok()?;
            Some(Self {
                endpoint,
                service,
                share_ticket,
                pin,
            })
        }))
        .ok()
        .flatten()
    }

    /// 验收窗口退出后有界关闭临时回环被控端，防止遗留后台线程或端口。
    fn shutdown(self, runtime: &tokio::runtime::Handle) {
        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(3));
        let _ = runtime.block_on(runtime.spawn(async move {
            let _ = self.service.shutdown(deadline).await;
            let _ = self.endpoint.shutdown(deadline.as_instant()).await;
        }));
    }
}

/// 启动原生 GPUI 事件循环，打开主控制台窗口并持续响应独立远程桌面会话窗口打开指令。
pub fn run_native_windows(desktop_runtime: Arc<DesktopRuntime>) {
    let acceptance_mode = resolve_isolated_acceptance_mode();
    if let Some(mode) = acceptance_mode.as_deref() {
        prepare_acceptance_fixture(&desktop_runtime, mode);
    }
    let loopback_host = if acceptance_mode.as_deref() == Some("session-loopback") {
        AcceptanceLoopbackHost::start(&desktop_runtime)
    } else {
        None
    };
    let loopback_launch = loopback_host
        .as_ref()
        .map(|h| (h.share_ticket.clone(), h.pin.clone()));
    let runtime_for_cleanup = desktop_runtime.runtime_handle.clone();

    let application = gpui_kit::application().with_assets(gpui_kit::assets::AllAssets);
    application.run(move |cx| {
        gpui_kit::init(cx);
        let bridge = desktop_runtime.ui_bridge();
        let window_options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(CONSOLE_WIDTH), px(CONSOLE_HEIGHT)),
                cx,
            ))),
            window_min_size: Some(size(px(CONSOLE_MIN_WIDTH), px(CONSOLE_MIN_HEIGHT))),
            titlebar: Some(TitlebarOptions {
                title: Some(application_title().into()),
                ..TitleBar::title_bar_options()
            }),
            ..TitleBar::window_options()
        };

        let console_entity = match gpui_kit::open_window(window_options, cx, |window, cx| {
            let entity = cx.new(|cx| MainConsoleView::new(bridge, window, cx));
            // 定期静默刷新设备簿、mDNS 与传输状态（严格无抖动，不插入临时占位）。
            let weak_console = entity.downgrade();
            cx.spawn(async move |app| {
                loop {
                    app.background_executor()
                        .timer(Duration::from_millis(1200))
                        .await;
                    let alive = weak_console
                        .update(app, |view, cx| view.refresh_snapshots(cx))
                        .is_ok();
                    if !alive {
                        break;
                    }
                }
            })
            .detach();
            entity
        }) {
            Ok(handle) => handle,
            Err(err) => {
                warn!("打开 NNDesk 主控制台窗口失败：{err}");
                cx.quit();
                return;
            }
        };
        let _ = console_entity;

        // 轮询后台组合根发出的窗口命令（例如用户点击“进入桌面 →”后拉起独立远程会话原生窗口）。
        if let Some(cmd_rx) = desktop_runtime.take_window_command_receiver() {
            let rt_for_windows = Arc::clone(&desktop_runtime);
            cx.spawn(async move |app| {
                loop {
                    app.background_executor()
                        .timer(Duration::from_millis(30))
                        .await;
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            WindowCommand::OpenSessionWindow { session } => {
                                let rt = Arc::clone(&rt_for_windows);
                                app.update(|cx| open_remote_session_window(rt, session, cx));
                            }
                        }
                    }
                }
            })
            .detach();
        }

        // 若处于显式隔离的 `session-loopback` 验收模式，首帧后向独立回环对端发起一次真实远程桌面会话窗。
        if let Some((share_ticket, pin)) = loopback_launch {
            let rt_for_loopback = Arc::clone(&desktop_runtime);
            let req = SessionLaunchRequest {
                device_id: None,
                target_input: share_ticket,
                credential: Some(pin),
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                preferred_display_id: Some(0),
            };
            if let Err(err) = rt_for_loopback.launch_viewer_session(req) {
                warn!("验收回环会话自动启动失败：{err}");
            }
        }
    });

    if let Some(host) = loopback_host {
        host.shutdown(&runtime_for_cleanup);
    }
}

/// 为指定 `LiveViewerSession` 打开独立原生远程桌面会话窗口，并挂载 16ms 视频帧泵与 500ms 快照同步。
fn open_remote_session_window(
    desktop_runtime: Arc<DesktopRuntime>,
    session: Arc<LiveViewerSession>,
    cx: &mut App,
) {
    let initial_snapshot = session.snapshot();
    let title = format!("{} · NNDesk 远程桌面", session.device_name);
    let bridge = DesktopSessionBridge::new(Arc::clone(&session));
    let device_name = session.device_name.clone();

    let window_options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(SESSION_WIDTH), px(SESSION_HEIGHT)),
            cx,
        ))),
        window_min_size: Some(size(px(SESSION_MIN_WIDTH), px(SESSION_MIN_HEIGHT))),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            ..TitleBar::title_bar_options()
        }),
        ..TitleBar::window_options()
    };

    let rt_for_pump = Arc::clone(&desktop_runtime);
    let session_for_err = Arc::clone(&session);
    if let Err(err) = gpui_kit::open_window(window_options, cx, |window, cx| {
        let entity =
            cx.new(|cx| RemoteSessionView::new(device_name, initial_snapshot, bridge, window, cx));

        let weak_view = entity.downgrade();
        let session_for_pump = Arc::clone(&session);
        cx.spawn(async move |app| {
            let mut tick_count: u64 = 0;
            loop {
                app.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                tick_count = tick_count.saturating_add(1);
                let latest_frame = session_for_pump.take_latest_decoded_frame();
                let should_sync_snapshot = tick_count.is_multiple_of(15);
                if latest_frame.is_none() && !should_sync_snapshot {
                    continue;
                }
                let next_snapshot = should_sync_snapshot.then(|| session_for_pump.snapshot());
                let uac_warning = session_for_pump.uac_warning();
                let alive = weak_view
                    .update(app, |view, cx| {
                        if let Some(frame) = latest_frame {
                            view.push_decoded_frame(&frame, cx);
                        }
                        if let Some(snap) = next_snapshot {
                            view.apply_snapshot(snap, cx);
                            view.set_uac_secure_desktop_warning(uac_warning, cx);
                        }
                    })
                    .is_ok();
                if !alive {
                    // 窗口已关闭，立即从组合根摘除并有界断开，绝不遗留僵尸引用、解码线程或 QUIC 流。
                    let session_cleanup = Arc::clone(&session_for_pump);
                    let rt_cleanup = Arc::clone(&rt_for_pump);
                    rt_cleanup.remove_viewer_session(session_cleanup.session_id());
                    let rt_handle = session_cleanup.runtime.clone();
                    rt_handle.spawn(async move {
                        let _ = session_cleanup
                            .disconnect_and_stop(
                                "session window closed",
                                nndesk_application::ShutdownDeadline::from_timeout(
                                    Duration::from_secs(3),
                                ),
                            )
                            .await;
                        rt_cleanup.remove_viewer_session(session_cleanup.session_id());
                    });
                    break;
                }
            }
        })
        .detach();

        entity
    }) {
        warn!("打开独立远程桌面会话窗口失败：{err}");
        desktop_runtime.remove_viewer_session(session_for_err.session_id());
        let rt_handle = session_for_err.runtime.clone();
        rt_handle.spawn(async move {
            let _ = session_for_err
                .disconnect_and_stop(
                    "session window open failed",
                    nndesk_application::ShutdownDeadline::from_timeout(Duration::from_secs(3)),
                )
                .await;
        });
    }
}

/// 仅当 `NNDESK_CONFIG_ROOT` 显式隔离数据目录时才允许读取 `NNDESK_ACCEPTANCE_MODE`，避免污染正式用户环境。
fn resolve_isolated_acceptance_mode() -> Option<String> {
    let isolated_root = std::env::var_os(CONFIG_ROOT_ENV_VAR)
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    if !isolated_root {
        return None;
    }
    std::env::var(ACCEPTANCE_MODE_ENV_VAR)
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

/// 在显式隔离验收目录下预置浅/深主题偏好与示例设备条目，供 `ui-auditor` 真实窗口视觉对照原型。
fn prepare_acceptance_fixture(desktop_runtime: &Arc<DesktopRuntime>, mode: &str) {
    let target_theme = match mode {
        "console-light" => Some(ThemePreference::Light),
        "console-dark" => Some(ThemePreference::Dark),
        _ => None,
    };
    if let Some(theme) = target_theme {
        let current = desktop_runtime.ui_bridge().settings();
        let mut updated = current.clone();
        updated.theme = theme;
        let _ = desktop_runtime
            .ui_bridge()
            .save_settings(updated, current.revision);
    }

    // 若隔离设备簿为空，注入本机在线演示设备条目以便主控制台直接呈现完整设备详情与 5 格动作条。
    if desktop_runtime.ui_bridge().devices().is_empty() {
        let now = Utc::now();
        let local_ep = desktop_runtime.endpoint.local_endpoint_id();
        if let Ok(mut local_dev) = Device::new("bwy-bjb", local_ep, DeviceOs::Windows, now) {
            local_dev.favorite = true;
            local_dev.mark_online(vec!["127.0.0.1:0".to_owned()], now);
            let _ = desktop_runtime.runtime_handle.block_on(
                nndesk_application::ports::storage::DeviceRepository::save_device(
                    &*desktop_runtime.device_repo,
                    &local_dev,
                ),
            );
        }
        if let Ok(offline_ep) = EndpointIdentity::parse("nndesk_demo_offline_mac_0123456789abcdef")
            && let Ok(offline_dev) = Device::new("studio-mac", offline_ep, DeviceOs::MacOs, now)
        {
            let _ = desktop_runtime.runtime_handle.block_on(
                nndesk_application::ports::storage::DeviceRepository::save_device(
                    &*desktop_runtime.device_repo,
                    &offline_dev,
                ),
            );
        }
    }
    info!(acceptance_mode = mode, "隔离验收模式数据预置完成");
}
