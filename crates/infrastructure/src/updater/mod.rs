//! NNDesk 应用内签名自更新基础设施模块：
//! - Ed25519 签名信封（`SignedEnvelopeV1`）严格验签，始终基于原始解码字节验签而非二次序列化 JSON；
//! - SemVer 版本比较、发布暂停态门控、官方 GitHub Release 下载源前缀校验与 SHA-256/文件大小双校验；
//! - 跨平台安装形态探测（Windows 管理员 Inno Setup / 历史每用户迁移 / macOS `.app` / Linux `AppImage` 与 `.deb`）；
//! - 隔离暂存目录流式下载、可取消、结构安全校验与原生安装升级重启调度。
//!
//! @author kongweiguang

pub mod apply;
pub mod envelope;
pub mod install;
pub mod manifest;
pub mod staging;

#[cfg(windows)]
pub use apply::platform::spawn_windows_powershell_apply_script;
pub use apply::platform::{LAST_UPDATE_ERROR_FILE_NAME, take_last_update_failure_notice};
#[cfg(windows)]
pub use apply::spawn_windows_installer_helper_for_pid;
pub use apply::{
    apply_extracted_update_and_relaunch, apply_prepared_update_and_relaunch,
    cleanup_stale_update_files, is_install_dir_writable, open_url_in_browser,
    render_windows_installer_script, unix_relaunch_wait_script,
};
pub use envelope::{
    MAX_ENVELOPE_BYTES, MAX_PAYLOAD_BYTES, SignedEnvelopeV1, VerifiedEnvelope,
    parse_and_verify_envelope, verifying_key_from_base64,
};
#[cfg(windows)]
pub use install::acquire_windows_named_mutex;
pub use install::{
    CurrentInstallKind, WINDOWS_INNO_APP_ID, WINDOWS_INNO_APP_MUTEX, WINDOWS_INNO_UNINSTALL_SUBKEY,
    WindowsAppMutexGuard, acquire_windows_installer_app_mutex, decode_windows_registry_dir,
    detect_current_install_kind, detect_linux_install_kind, detect_macos_install_kind,
    detect_windows_install_kind, is_dir_writable, is_linux_system_managed_path,
    resolve_macos_app_bundle_path,
};
pub use manifest::{
    ALLOWED_DOWNLOAD_URL_PREFIX, DEFAULT_MANIFEST_URL, MAX_ARCHIVE_BYTES,
    OFFICIAL_RELEASES_PAGE_URL, UpdateArchiveFormat, UpdateManifestV1, UpdatePlatformAsset,
    VerifiedUpdateRelease, current_platform_key, parse_and_validate_manifest,
};
pub use staging::{
    ExtractedUpdatePayload, PreparedUpdatePayload, build_updater_http_client,
    download_and_verify_archive, extract_and_validate_binaries, fetch_signed_manifest,
    prepare_update_payload,
};
