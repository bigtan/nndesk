//! 桌面端被控能力扩展（`PeerCapabilitiesExt`）、进程级零阻塞网络环境缓存与 `DiagProbeRequest` 微秒级回执助手。
//!
//! 设计原因与约束：
//! - **零阻塞双路径复用**：`DiagProbeRequest` 的首条 RTT 微探针与 GPUI 主线程展开「链路诊断」折叠区均需立即读取
//!   `PeerNetEnvSnapshot`；若同步扫描代理 TCP 端口或等待公网 STUN，会造成首包 RTT 虚高 50~300ms 及 UI 掉帧。
//!   因此本模块采用 `30s` TTL 进程级内存缓存：冷启动 0ms 读取操作系统网卡表（IPv6 + TUN 虚拟网卡识别），
//!   并后台单飞拉起代理端口探测与 STUN NAT 拓扑分类。
//! - **真实软硬编与采集后端上报**：由媒体管线启动结果如实填入 `hw_encode` 与 `capture_backend`（`DXGI`/`SCK`/`PipeWire`/`X11`）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, OnceLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::ports::transport::PeerTransport;
use nndesk_domain::{NatTopologyKind, PeerNetEnvSnapshot};
use nndesk_media::CaptureBackendKind;
use nndesk_protocol::{
    ControlMessage, FEAT_APPS_CATALOG_V2, FEAT_DIAG_PROBE, FEAT_MOBILE_VIEWPORT_FIT,
    FEAT_REMOTE_FILE_OFFER, FEAT_WEBRTC_SIGNAL,
};
use nndesk_transport::{
    IrohPeerTransport, build_diag_probe_response, collect_os_interface_samples,
    detect_local_network_env, inspect_interface_samples, probe_stun_topology,
};

/// 桌面内嵌被控端对外声明支持的扩展特性位全集。
pub const HOST_EXT_FEATURE_BITS: u64 = FEAT_DIAG_PROBE
    | FEAT_REMOTE_FILE_OFFER
    | FEAT_MOBILE_VIEWPORT_FIT
    | FEAT_APPS_CATALOG_V2
    | FEAT_WEBRTC_SIGNAL;

const NET_ENV_CACHE_TTL: Duration = Duration::from_secs(30);

struct CachedEnvSlot {
    snapshot: PeerNetEnvSnapshot,
    updated_at: Option<Instant>,
}

static LOCAL_NET_ENV_CACHE: OnceLock<RwLock<CachedEnvSlot>> = OnceLock::new();
static LOCAL_NET_ENV_REFRESHING: AtomicBool = AtomicBool::new(false);

fn env_cache() -> &'static RwLock<CachedEnvSlot> {
    LOCAL_NET_ENV_CACHE.get_or_init(|| {
        let samples = collect_os_interface_samples();
        let fast = inspect_interface_samples(&samples);
        RwLock::new(CachedEnvSlot {
            snapshot: PeerNetEnvSnapshot {
                nat_kind: NatTopologyKind::Unknown,
                has_global_ipv6: fast.has_global_ipv6,
                tun_interface: fast.tun_interface,
                proxy_detected: false,
                hw_encode: false,
                capture_backend: String::new(),
                missing_permissions: Vec::new(),
            },
            updated_at: None,
        })
    })
}

/// 将 `nndesk-media` 的屏幕采集后端枚举映射为面向协议与诊断面板的精简短标签。
pub const fn capture_backend_short_label(kind: CaptureBackendKind) -> &'static str {
    match kind {
        CaptureBackendKind::DxgiDesktopDuplication => "DXGI",
        CaptureBackendKind::MacScreenCaptureKit => "SCK",
        CaptureBackendKind::LinuxWaylandPipeWire => "PipeWire",
        CaptureBackendKind::LinuxX11Shm => "X11",
        CaptureBackendKind::Stub => "Stub",
    }
}

/// 返回当前宿主操作系统默认采用的屏幕采集后端短标签（显存零拷贝或自定义采集工厂路径使用）。
pub fn default_platform_capture_backend_label() -> &'static str {
    #[cfg(windows)]
    {
        "DXGI"
    }
    #[cfg(target_os = "macos")]
    {
        "SCK"
    }
    #[cfg(target_os = "linux")]
    {
        match nndesk_media::capture::linux_session::detect_current_linux_display_backend() {
            Ok(nndesk_media::capture::linux_session::LinuxDisplayBackend::Wayland) => "PipeWire",
            _ => "X11",
        }
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        "Stub"
    }
}

/// 构造被控端握手完成后或软硬编热切后向主控端发送的权威 `ControlMessage::PeerCapabilitiesExt`。
pub fn build_host_peer_capabilities_ext(hw_encode: bool, capture_backend: &str) -> ControlMessage {
    ControlMessage::PeerCapabilitiesExt {
        feature_bits: HOST_EXT_FEATURE_BITS,
        hw_encode,
        capture_backend: capture_backend.to_owned(),
    }
}

/// 0ms 读取本机网络环境缓存快照；若缓存尚未完成完整探测或已超过 30 秒 TTL，则在提供的 Tokio 运行时上后台单飞刷新。
pub fn read_local_net_env_fast(runtime: Option<&tokio::runtime::Handle>) -> PeerNetEnvSnapshot {
    let (snap, stale) = {
        let guard = env_cache().read().unwrap_or_else(|p| p.into_inner());
        let is_stale = guard
            .updated_at
            .is_none_or(|ts| ts.elapsed() >= NET_ENV_CACHE_TTL);
        (guard.snapshot.clone(), is_stale)
    };
    if stale {
        if let Some(handle) = runtime {
            warm_local_net_env_async(handle);
        } else if let Ok(current) = tokio::runtime::Handle::try_current() {
            warm_local_net_env_async(&current);
        }
    }
    snap
}

/// 在后台异步单飞刷新进程级本机网络环境缓存（代理端口探测 + 双 STUN NAT 拓扑判定）。
pub fn warm_local_net_env_async(runtime: &tokio::runtime::Handle) {
    if LOCAL_NET_ENV_REFRESHING.swap(true, Ordering::AcqRel) {
        return;
    }
    runtime.spawn(async move {
        let _ = refresh_local_net_env_full().await;
        LOCAL_NET_ENV_REFRESHING.store(false, Ordering::Release);
    });
}

/// 执行一次完整的本机网络环境探测（网卡 IPv6/TUN + 本地代理端口 + 公网 STUN 拓扑）并更新进程级缓存。
pub async fn refresh_local_net_env_full() -> PeerNetEnvSnapshot {
    let local_fut = tokio::task::spawn_blocking(detect_local_network_env);
    let stun_fut = probe_stun_topology();
    let (local_res, stun) = tokio::join!(local_fut, stun_fut);
    let local = local_res.unwrap_or_else(|_| {
        let samples = collect_os_interface_samples();
        inspect_interface_samples(&samples)
    });
    let fresh = PeerNetEnvSnapshot {
        nat_kind: stun.topology.into_domain(),
        has_global_ipv6: local.has_global_ipv6,
        tun_interface: local.tun_interface,
        proxy_detected: local.proxy_detected,
        hw_encode: false,
        capture_backend: String::new(),
        missing_permissions: Vec::new(),
    };
    {
        let mut guard = env_cache().write().unwrap_or_else(|p| p.into_inner());
        guard.snapshot = fresh.clone();
        guard.updated_at = Some(Instant::now());
    }
    fresh
}

/// 被控端收到 `ControlMessage::DiagProbeRequest` 时以零阻塞方式填充 `host_env` 并立即回发 `DiagProbeResponse`。
pub fn reply_diag_probe_request(
    peer: &Arc<IrohPeerTransport>,
    probe_id: u64,
    client_send_us: u64,
    echo_bytes: u32,
    hw_encode: bool,
    capture_backend: &str,
    missing_permissions: Vec<String>,
) {
    let mut host_env = read_local_net_env_fast(None);
    host_env.hw_encode = hw_encode;
    host_env.capture_backend = capture_backend.to_owned();
    host_env.missing_permissions = missing_permissions;
    let resp = build_diag_probe_response(probe_id, client_send_us, echo_bytes, host_env);
    if !peer.try_enqueue_control(resp.clone()) {
        let peer_async = Arc::clone(peer);
        tokio::spawn(async move {
            let _ = peer_async.send_control(&resp).await;
        });
    }
}

/// 从被控端系统剪贴板增量提取可供主控端按需拉取的普通文件列表（上限 64 个，忽略目录与隐私豁免项）。
pub fn collect_offered_clipboard_files(
    clipboard: &nndesk_infrastructure::SystemClipboardPort,
) -> Option<Vec<nndesk_protocol::OfferedRemoteFile>> {
    let paths = clipboard.poll_changed_files().ok().flatten()?;
    let mut offered = Vec::new();
    for path in paths.into_iter().take(64) {
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::trim)
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        offered.push(nndesk_protocol::OfferedRemoteFile {
            file_name: name.to_owned(),
            remote_path: path.to_string_lossy().into_owned(),
            size_bytes: meta.len(),
        });
    }
    (!offered.is_empty()).then_some(offered)
}
