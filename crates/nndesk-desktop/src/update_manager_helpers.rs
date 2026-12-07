//! 应用内签名自更新信任根校验、下载取消世代令牌与远端签名清单拉取辅助模块（`update_manager` 子模块）。
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use nndesk_application::{UpdatePhase, UpdateStatusSnapshot};
use nndesk_infrastructure::updater::{
    ALLOWED_DOWNLOAD_URL_PREFIX, CurrentInstallKind, DEFAULT_MANIFEST_URL, VerifiedUpdateRelease,
    build_updater_http_client, fetch_signed_manifest, verifying_key_from_base64,
};
use tokio_util::sync::CancellationToken;

pub(super) const MISSING_KEY_UNAVAILABLE_REASON: &str =
    "当前开发构建未注入更新签名公钥，请前往 GitHub Releases 获取正式版本";
pub(super) const UNSUPPORTED_PLATFORM_REASON: &str =
    "当前操作系统或处理器架构不在应用内更新支持矩阵内，请前往 GitHub Releases 手动下载";

/// 单次下载任务的取消令牌与电平触发取消信号，同时兼作活跃下载世代标识以防旧任务退出覆盖新任务状态。
///
/// 设计原因：使用 `tokio_util::sync::CancellationToken` 而非 `Notify::notify_waiters()`，
/// 确保 `trigger()` 即使先于 `select!` 发生也永久保持电平触发，彻底消除丢唤醒挂死窗口。
pub struct DownloadCancelHandle {
    pub(super) flag: Arc<AtomicBool>,
    token: CancellationToken,
}

impl DownloadCancelHandle {
    /// 构造新的下载取消令牌。
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            flag: Arc::new(AtomicBool::new(false)),
            token: CancellationToken::new(),
        })
    }

    /// 触发取消标记与电平取消令牌，立即中断正在挂起或即将进入等待的网络下载任务。
    pub fn trigger(&self) {
        self.flag.store(true, Ordering::Release);
        self.token.cancel();
    }

    /// 等待取消令牌触发；若此前已调用过 `trigger()`，立即就绪绝不丢唤醒。
    pub async fn cancelled(&self) {
        self.token.cancelled().await;
    }

    /// 查询当前令牌是否已置位取消。
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire) || self.token.is_cancelled()
    }
}

/// 经过初始化校验的签名更新信任根与平台目标标识。
#[derive(Clone, Debug)]
pub(super) struct UpdateTrustConfig {
    pub(super) public_key_base64: String,
    pub(super) platform_key: &'static str,
}

/// 解析初始信任配置并结合运行态安装形态生成初始 `UpdateStatusSnapshot`。
///
/// 缺失公钥、公钥无效或非支持平台进入不可用态；Linux `.deb` 或只读挂载卷进入“允许检查、需手动升级”态。
pub(super) fn build_initial_state(
    current_version: &str,
    raw_public_key: Option<&str>,
    platform_key: Option<&'static str>,
    install_kind: &CurrentInstallKind,
) -> (UpdateStatusSnapshot, Option<UpdateTrustConfig>) {
    let Some(trimmed_key) = raw_public_key.map(str::trim).filter(|val| !val.is_empty()) else {
        return (
            UpdateStatusSnapshot::unavailable(current_version, MISSING_KEY_UNAVAILABLE_REASON),
            None,
        );
    };

    if let Err(err) = verifying_key_from_base64(trimmed_key) {
        return (
            UpdateStatusSnapshot::unavailable(
                current_version,
                format!("更新签名公钥配置无效（{err}），请前往 GitHub Releases 获取正式版本"),
            ),
            None,
        );
    }

    let Some(platform_key) = platform_key else {
        return (
            UpdateStatusSnapshot::unavailable(current_version, UNSUPPORTED_PLATFORM_REASON),
            None,
        );
    };

    let snapshot = match install_kind.manual_update_reason() {
        Some(reason) => UpdateStatusSnapshot::configured_manual_only(current_version, reason),
        None => UpdateStatusSnapshot::configured_idle(current_version),
    };

    (
        snapshot,
        Some(UpdateTrustConfig {
            public_key_base64: trimmed_key.to_owned(),
            platform_key,
        }),
    )
}

/// 将已验签候选版本转换为 UI 展示所需的 `UpdatePhase::Available` 状态。
pub(super) fn phase_available(release: &VerifiedUpdateRelease) -> UpdatePhase {
    UpdatePhase::Available {
        version: release.version.clone(),
        release_tag: release.release_tag.clone(),
        notes: release.notes.clone(),
        published_at: release.published_at.clone(),
        size_bytes: release.size_bytes,
    }
}

/// 从官方更新源拉取签名清单、执行 Ed25519 严格验签并完成 SemVer 与平台产物策略校验。
pub(super) async fn fetch_latest_release(
    trust: &UpdateTrustConfig,
    current_version: &str,
) -> Result<Option<VerifiedUpdateRelease>, String> {
    let verifying_key =
        verifying_key_from_base64(&trust.public_key_base64).map_err(|err| err.to_string())?;
    let client = build_updater_http_client(false).map_err(|err| err.to_string())?;
    fetch_signed_manifest(
        &client,
        DEFAULT_MANIFEST_URL,
        &verifying_key,
        current_version,
        trust.platform_key,
        ALLOWED_DOWNLOAD_URL_PREFIX,
    )
    .await
    .map_err(|err| err.to_string())
}
