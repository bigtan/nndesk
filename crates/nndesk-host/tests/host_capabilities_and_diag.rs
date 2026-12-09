//! 无头被控端（`nndesk-host`）扩展能力声明、采集后端标签与零阻塞网络环境快照回归测试。
//!
//! @author kongweiguang

use nndesk_host::host_net_diag::{
    HOST_EXT_FEATURE_BITS, build_host_peer_capabilities_ext,
    default_platform_capture_backend_label, read_local_net_env_fast,
};
use nndesk_protocol::{
    FEAT_APPS_CATALOG_V2, FEAT_DIAG_PROBE, FEAT_MOBILE_VIEWPORT_FIT, FEAT_REMOTE_FILE_OFFER,
    FEAT_WEBRTC_SIGNAL, PeerCapabilitiesExtInfo,
};

#[test]
fn headless_host_capabilities_ext_and_fast_net_env_are_consistent() {
    let backend = default_platform_capture_backend_label();
    assert!(!backend.is_empty());

    let hw_msg = build_host_peer_capabilities_ext(true, backend);
    let hw_info = PeerCapabilitiesExtInfo::from_message(&hw_msg).expect("PeerCapabilitiesExt");
    assert_eq!(hw_info.feature_bits, HOST_EXT_FEATURE_BITS);
    assert!(hw_info.hw_encode);
    assert_eq!(hw_info.capture_backend, backend);
    for bit in [
        FEAT_DIAG_PROBE,
        FEAT_REMOTE_FILE_OFFER,
        FEAT_MOBILE_VIEWPORT_FIT,
        FEAT_APPS_CATALOG_V2,
        FEAT_WEBRTC_SIGNAL,
    ] {
        assert!(hw_info.supports(bit));
    }

    let sw_msg = build_host_peer_capabilities_ext(false, backend);
    let sw_info = PeerCapabilitiesExtInfo::from_message(&sw_msg).expect("PeerCapabilitiesExt");
    assert!(!sw_info.hw_encode);

    let env = read_local_net_env_fast();
    assert!(env.missing_permissions.is_empty());
}
