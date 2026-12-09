//! 被控端文件访问安全边界验证器（P0-6 根因治本）。
//!
//! 安全红线：
//! 1. **绝对黑名单（任何会话与白名单均不可绕过）**：拉黑 NNDesk 自身全部 `DataDirLayout` 数据/配置/密钥/日志目录
//!    （含 `vault.toml`/`vault.key`/`devices.sqlite` 所在目录、`~/.nndesk*`、`%ProgramData%\nnDesk`）以及操作系统
//!    敏感目录（Windows `C:\Windows`、`WindowsApps`、`System Volume Information`、`systemprofile`；
//!    Unix/macOS `/etc`、`/private/etc`、`/System`、`/var/db`、`/proc`、`/sys`、`/dev`）；
//! 2. **防符号链接/目录联接越界**：读与列目录直接 `fs::canonicalize`，写入时沿最近已存在祖先做
//!    `fs::canonicalize` 并逐段校验仅含 `Component::Normal`（若目标已存在则直接规范化目标本身），杜绝
//!    通过用户目录内符号链接逃逸读写 `vault` 或系统文件；
//! 3. **`SYSTEM` 服务边界收敛**：Windows `nndesk-host`（`NT AUTHORITY\SYSTEM`）强制将允许范围收敛至
//!    当前活动控制台登录用户 Profile 目录及公共目录（或剪贴板显式 `RemoteFilesOffered` 白名单），未解析到
//!    登录用户时默认拒绝一切常规访问；
//! 4. **会话信任分级**：区分 `TrustedOwner`（同账号 `TrustedPeerKey` / 无人值守自控）与 `AssistPin`
//!    （临时 6 位 PIN 协助）；关闭「允许远程协助传输文件」时仅放行剪贴板显式 Offer 的非敏感文件下载。
//!
//! @author kongweiguang

use std::{
    collections::BTreeSet,
    fs,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{
    error::InfraError,
    paths::{DEV_DATA_DIR_NAME, DataDirLayout, RELEASE_DATA_DIR_NAME},
};

/// 剪贴板显式 Offer 文件白名单上限，防止异常批次无限增长内存。
pub const MAX_OFFERED_CLIPBOARD_FILES: usize = 512;

/// 被控端文件操作类型。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileAccessOperation {
    /// 列出目录内容（`ListDir`）。
    ListDir,
    /// 读取并下载文件（`DownloadRequest`）。
    ReadDownload,
    /// 写入并上传文件（`Offer` / `Chunk`）。
    WriteUpload,
}

/// 远控会话对文件系统的信任等级。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileSessionTrust {
    /// 同账号免密自控（`TrustedPeerKey`）或无人值守密码机主。
    TrustedOwner,
    /// 临时 6 位协助 PIN 访客。
    AssistPin,
}

/// 被控端文件访问边界策略配置。
#[derive(Clone, Debug)]
pub struct HostFileAccessPolicy {
    /// 绝对禁止访问的根目录清单（规范化前/后均支持），任何会话与白名单均不可绕过。
    pub forbidden_roots: Vec<PathBuf>,
    /// 可选允许根目录白名单；`Some(roots)` 表示必须落入其中至少一个根目录（用于 `SYSTEM` 服务态收敛）。
    pub allowed_roots: Option<Vec<PathBuf>>,
    /// 当前会话信任等级。
    pub session_trust: FileSessionTrust,
    /// 是否允许临时 PIN 协助会话执行常规文件浏览与传输。
    pub allow_assist_file_transfer: bool,
}

/// 线程安全的被控端文件访问安全边界验证器（支持动态刷新剪贴板显式 Offer 文件白名单）。
#[derive(Clone, Debug)]
pub struct HostFileAccessGuard {
    forbidden_keys: Vec<String>,
    allowed_keys: Option<Vec<String>>,
    session_trust: FileSessionTrust,
    allow_assist_file_transfer: bool,
    dynamic_assist_toggle: Option<Arc<AtomicBool>>,
    offered_files: Arc<Mutex<BTreeSet<String>>>,
}

impl HostFileAccessGuard {
    /// 使用显式策略构造验证器（全平台零副作用，便于集成测试隔离验证全部边界）。
    pub fn with_policy(policy: HostFileAccessPolicy) -> Self {
        let forbidden_keys = normalize_root_list(&policy.forbidden_roots);
        let allowed_keys = policy.allowed_roots.as_deref().map(normalize_root_list);
        Self {
            forbidden_keys,
            allowed_keys,
            session_trust: policy.session_trust,
            allow_assist_file_transfer: policy.allow_assist_file_transfer,
            dynamic_assist_toggle: None,
            offered_files: Arc::new(Mutex::new(BTreeSet::new())),
        }
    }

    /// 按当前宿主机真实运行环境构造默认安全边界验证器：
    /// - 自动收集当前 `config_root`、全部已知 NNDesk 数据目录及操作系统敏感目录入黑名单；
    /// - 当 `is_system_service == true` 时，自动采集当前活动控制台登录用户 Profile（与 `Public` 目录）作为唯一允许根集合。
    pub fn for_current_host(
        config_root: &Path,
        is_system_service: bool,
        session_trust: FileSessionTrust,
        allow_assist_file_transfer: bool,
    ) -> Self {
        let forbidden_roots = collect_default_forbidden_roots(config_root);
        let allowed_roots = if is_system_service {
            Some(collect_system_service_allowed_roots())
        } else {
            None
        };
        Self::with_policy(HostFileAccessPolicy {
            forbidden_roots,
            allowed_roots,
            session_trust,
            allow_assist_file_transfer,
        })
    }

    /// 登记本轮被控端用户剪贴板复制后通过 `RemoteFilesOffered` 显式授权下载的文件路径集合。
    ///
    /// 约束：自动规范化并剔除落入绝对黑名单或不存在的路径，返回实际获准进入白名单的规范路径列表。
    pub fn replace_clipboard_offered_files(&self, paths: &[PathBuf]) -> Vec<PathBuf> {
        let mut accepted_paths = Vec::new();
        let mut accepted_keys = BTreeSet::new();
        for raw in paths.iter().take(MAX_OFFERED_CLIPBOARD_FILES) {
            if validate_raw_path_syntax(raw).is_err() {
                continue;
            }
            let Ok(canonical) = fs::canonicalize(raw) else {
                continue;
            };
            let key = canonical_compare_key(&canonical);
            if self.is_forbidden_key(&key) {
                continue;
            }
            if accepted_keys.insert(key) {
                accepted_paths.push(canonical);
            }
        }
        if let Ok(mut guard) = self.offered_files.lock() {
            *guard = accepted_keys;
        }
        accepted_paths
    }

    /// 清空剪贴板显式 Offer 文件白名单（当剪贴板被新文本/图片覆盖或会话断开时调用）。
    pub fn clear_clipboard_offered_files(&self) {
        if let Ok(mut guard) = self.offered_files.lock() {
            guard.clear();
        }
    }

    /// 判断给定路径规范化后是否命中剪贴板显式 Offer 白名单。
    pub fn is_offered_clipboard_file(&self, path: &Path) -> bool {
        let Ok(canonical) = fs::canonicalize(path) else {
            return false;
        };
        let key = canonical_compare_key(&canonical);
        !self.is_forbidden_key(&key)
            && self
                .offered_files
                .lock()
                .ok()
                .is_some_and(|set| set.contains(&key))
    }

    /// 绑定运行期动态可变的协助文件传输开关（被控端在设置中切换后对活跃 `AssistPin` 会话立即生效）。
    pub fn with_dynamic_assist_toggle(mut self, toggle: Arc<AtomicBool>) -> Self {
        self.dynamic_assist_toggle = Some(toggle);
        self
    }

    /// 查询当前临时协助会话是否允许常规文件传输。
    fn is_assist_transfer_allowed(&self) -> bool {
        self.dynamic_assist_toggle
            .as_ref()
            .map(|flag| flag.load(Ordering::Acquire))
            .unwrap_or(self.allow_assist_file_transfer)
    }

    /// 校验并授权一次文件浏览、下载或上传操作；通过后返回规范化的绝对路径，拒绝则返回明确权限错误。
    ///
    /// 安全顺序约束：
    /// 1. 在触碰任何文件系统调用（`fs::canonicalize` / `symlink_metadata`）之前，先执行纯语法层拦截
    ///    （拒绝 `..`、NUL、Windows UNC/DeviceNS/非磁盘 Verbatim、驱动器相对路径及 NTFS ADS），
    ///    并对非下载或无剪贴板白名单的未授权 `AssistPin` 会话提前拒绝，彻底杜绝 Windows SMB/NTLM 外泄；
    /// 2. 再解析规范路径并按「绝对黑名单 → 剪贴板显式 Offer 白名单 → 协助文件开关 → SYSTEM 活动用户根目录」校验。
    pub fn authorize(
        &self,
        raw_path: &Path,
        operation: FileAccessOperation,
    ) -> Result<PathBuf, InfraError> {
        if raw_path.as_os_str().is_empty() {
            return Err(InfraError::invalid_input("path", "文件路径不能为空"));
        }
        validate_raw_path_syntax(raw_path)?;

        // 0. 未开启文件传输权限的临时协助会话：对 ListDir/WriteUpload 或无剪贴板 Offer 时的 ReadDownload
        //    在触碰文件系统前直接拒绝，杜绝无权对端探测本机路径存在性或触发系统 I/O。
        if self.session_trust == FileSessionTrust::AssistPin && !self.is_assist_transfer_allowed() {
            let may_match_offer = operation == FileAccessOperation::ReadDownload
                && self
                    .offered_files
                    .lock()
                    .ok()
                    .is_some_and(|set| !set.is_empty());
            if !may_match_offer {
                return Err(InfraError::PermissionDenied {
                    action: "file_access",
                    reason: "当前临时协助会话未开启文件传输权限，仅允许下载剪贴板显式分享的文件"
                        .to_owned(),
                });
            }
        }

        let canonical = resolve_canonical_target(raw_path, operation)?;
        let key = canonical_compare_key(&canonical);

        // 1. 绝对黑名单：严禁读取或篡改 NNDesk 自身凭据/密钥目录及操作系统敏感目录。
        if self.is_forbidden_key(&key) {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "目标路径位于 NNDesk 配置密钥区或系统敏感目录，已禁止访问".to_owned(),
            });
        }

        // 2. 剪贴板显式 Offer 白名单（仅限下载，且绝不绕过上方绝对黑名单）。
        if operation == FileAccessOperation::ReadDownload
            && self
                .offered_files
                .lock()
                .ok()
                .is_some_and(|set| set.contains(&key))
        {
            return Ok(canonical);
        }

        // 3. 临时 PIN 协助会话文件传输开关门禁（支持运行期热切换动态生效）。
        if self.session_trust == FileSessionTrust::AssistPin && !self.is_assist_transfer_allowed() {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "当前临时协助会话未开启文件传输权限，仅允许下载剪贴板显式分享的文件"
                    .to_owned(),
            });
        }

        // 4. Windows `SYSTEM` 服务边界收敛：必须位于当前活动控制台登录用户允许根目录内。
        if let Some(allowed) = &self.allowed_keys
            && !allowed.iter().any(|root| is_key_within_root(&key, root))
        {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "系统服务态仅允许访问当前活动控制台用户目录或剪贴板显式分享的文件"
                    .to_owned(),
            });
        }

        Ok(canonical)
    }

    /// 判断规范化路径键是否命中黑名单或 Windows `systemprofile`。
    fn is_forbidden_key(&self, key: &str) -> bool {
        if key.contains("/systemprofile/") || key.ends_with("/systemprofile") {
            return true;
        }
        self.forbidden_keys
            .iter()
            .any(|root| is_key_within_root(key, root))
    }
}

/// 跨平台组件级路径包含判定（消除 `C:\Windows` 误拦 `C:\WindowsBackup` 等前缀误伤，兼容 `\\?\` 前缀与 `/` `\`）。
pub fn is_path_within_root(candidate: &Path, root: &Path) -> bool {
    let cand_key = canonical_compare_key(candidate);
    let root_key = canonical_compare_key(root);
    is_key_within_root(&cand_key, &root_key)
}

/// 收集默认绝对黑名单根目录：当前 `config_root`、NNDesk 已知配置根目录及平台系统敏感目录。
pub fn collect_default_forbidden_roots(config_root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![config_root.to_path_buf()];
    if let Ok(default_layout) = DataDirLayout::resolve_default() {
        roots.push(default_layout.root().to_path_buf());
    }
    if let Ok(svc_layout) = DataDirLayout::resolve_windows_service_default() {
        roots.push(svc_layout.root().to_path_buf());
    }
    if let Some(home) = dirs::home_dir() {
        roots.push(home.join(RELEASE_DATA_DIR_NAME));
        roots.push(home.join(DEV_DATA_DIR_NAME));
    }
    if let Some(appdata) = dirs::config_dir() {
        roots.push(appdata.join("nnDesk"));
    }
    if let Some(local_data) = dirs::data_local_dir() {
        roots.push(local_data.join("nnDesk"));
    }
    #[cfg(windows)]
    {
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let sys_drive = std::env::var_os("SystemDrive")
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "C:".to_owned());
        roots.push(sys_root);
        roots.push(PathBuf::from(format!(
            r"{sys_drive}\System Volume Information"
        )));
        roots.push(PathBuf::from(format!(r"{sys_drive}\Recovery")));
        roots.push(PathBuf::from(format!(
            r"{sys_drive}\Program Files\WindowsApps"
        )));
        if let Some(prog_data) = std::env::var_os("ProgramData") {
            roots.push(PathBuf::from(prog_data).join("nnDesk"));
        }
    }
    #[cfg(not(windows))]
    {
        for sensitive in [
            "/etc",
            "/private/etc",
            "/System",
            "/var/db",
            "/proc",
            "/sys",
            "/dev",
            "/boot",
        ] {
            roots.push(PathBuf::from(sensitive));
        }
    }
    roots
}

/// 收集 Windows `SYSTEM` 服务态下当前活动控制台登录用户的允许根目录集合。
/// 无活跃控制台登录用户时不盲目开放 `PUBLIC` 公共目录，收敛至空集合（由调用方按需叠加显式下载目录）。
#[cfg(any(feature = "desktop", windows))]
fn collect_system_service_allowed_roots() -> Vec<PathBuf> {
    let mut allowed = Vec::new();
    #[cfg(feature = "desktop")]
    let has_active_console_user = if let Some(user_dirs) =
        crate::platform::win_session::resolve_active_console_user_known_dirs()
    {
        if let Some(profile) = user_dirs.profile {
            allowed.push(profile);
            true
        } else {
            let mut found = false;
            if let Some(desktop) = user_dirs.desktop {
                allowed.push(desktop);
                found = true;
            }
            if let Some(downloads) = user_dirs.downloads {
                allowed.push(downloads);
                found = true;
            }
            found
        }
    } else {
        false
    };
    #[cfg(not(feature = "desktop"))]
    let has_active_console_user = false;
    #[cfg(windows)]
    if has_active_console_user
        && let Some(public_dir) = std::env::var_os("PUBLIC").map(PathBuf::from)
    {
        allowed.push(public_dir);
    }
    #[cfg(not(windows))]
    let _ = has_active_console_user;
    allowed
}

/// 非桌面且非 Windows 目标（如 Android/iOS 库裁剪构建）无 Windows `SYSTEM` 服务上下文，返回空允许集合。
#[cfg(not(any(feature = "desktop", windows)))]
fn collect_system_service_allowed_roots() -> Vec<PathBuf> {
    Vec::new()
}

/// 纯语法层前置路径校验：在触碰任何磁盘或网络解析前拦截 `..`、NUL、Windows UNC/DeviceNS/非磁盘 Verbatim、
/// 驱动器相对路径（如 `C:foo`）与 NTFS 备用数据流（ADS `:`），从源头阻断 SMB/NTLM 凭据外泄与黑名单绕过。
fn validate_raw_path_syntax(path: &Path) -> Result<(), InfraError> {
    let raw = path.to_string_lossy();
    if raw.contains('\0') {
        return Err(InfraError::PermissionDenied {
            action: "file_access",
            reason: "路径包含非法空字节，已拒绝访问".to_owned(),
        });
    }
    if path
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
    {
        return Err(InfraError::PermissionDenied {
            action: "file_access",
            reason: "路径包含上级目录穿越片段（..），已拒绝访问".to_owned(),
        });
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        let mut comps = path.components();
        if let Some(Component::Prefix(prefix)) = comps.next() {
            match prefix.kind() {
                Prefix::Disk(_) | Prefix::VerbatimDisk(_) => {
                    if !matches!(comps.next(), Some(Component::RootDir)) {
                        return Err(InfraError::PermissionDenied {
                            action: "file_access",
                            reason: "禁止使用无根目录的驱动器相对路径".to_owned(),
                        });
                    }
                }
                Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _) => {
                    return Err(InfraError::PermissionDenied {
                        action: "file_access",
                        reason: "禁止访问 UNC 网络共享路径（防止 SMB/NTLM 凭据外泄）".to_owned(),
                    });
                }
                Prefix::DeviceNS(_) | Prefix::Verbatim(_) => {
                    return Err(InfraError::PermissionDenied {
                        action: "file_access",
                        reason: "禁止访问 Windows 设备命名空间或非磁盘 Verbatim 路径".to_owned(),
                    });
                }
            }
        } else if raw.starts_with(r"\\") || raw.starts_with("//") {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "禁止访问 UNC 网络共享或设备命名空间路径".to_owned(),
            });
        }
        for comp in path.components() {
            if let Component::Normal(seg) = comp
                && seg.to_string_lossy().contains(':')
            {
                return Err(InfraError::PermissionDenied {
                    action: "file_access",
                    reason: "禁止访问包含 NTFS 备用数据流（:）的路径".to_owned(),
                });
            }
        }
    }
    Ok(())
}

/// 解析目标路径的真实规范路径：
/// - 读与列目录要求目标存在并直接 `fs::canonicalize`（自动解析全部符号链接/联接点）；
/// - 写入时若目标已存在直接 `fs::canonicalize`（拦截覆盖符号链接指向敏感目录），否则向上定位最近已存在
///   祖先目录做 `fs::canonicalize` 并仅拼接普通文件名尾段。
fn resolve_canonical_target(
    raw_path: &Path,
    operation: FileAccessOperation,
) -> Result<PathBuf, InfraError> {
    match operation {
        FileAccessOperation::ListDir | FileAccessOperation::ReadDownload => {
            fs::canonicalize(raw_path).map_err(|err| InfraError::PermissionDenied {
                action: "file_access",
                reason: format!("无法解析目标路径（不存在或无访问权限）：{err}"),
            })
        }
        FileAccessOperation::WriteUpload => {
            if raw_path.symlink_metadata().is_ok() {
                return fs::canonicalize(raw_path).map_err(|err| InfraError::PermissionDenied {
                    action: "file_access",
                    reason: format!("无法解析既有写入目标（可能为悬空符号链接）：{err}"),
                });
            }
            let mut tail = Vec::new();
            let mut cursor = raw_path;
            while !cursor.exists() {
                let name = cursor
                    .file_name()
                    .ok_or_else(|| InfraError::PermissionDenied {
                        action: "file_access",
                        reason: "写入目标缺少有效的已存在父目录".to_owned(),
                    })?;
                tail.push(name.to_os_string());
                cursor = cursor
                    .parent()
                    .ok_or_else(|| InfraError::PermissionDenied {
                        action: "file_access",
                        reason: "写入目标路径无有效祖先目录".to_owned(),
                    })?;
            }
            let mut resolved =
                fs::canonicalize(cursor).map_err(|err| InfraError::PermissionDenied {
                    action: "file_access",
                    reason: format!("无法规范化写入父目录：{err}"),
                })?;
            for segment in tail.into_iter().rev() {
                resolved.push(segment);
            }
            Ok(resolved)
        }
    }
}

/// 将根目录清单统一规范化（存在则 `canonicalize`，不存在也保留文本规范键以便预先拉黑尚未创建的目录）。
fn normalize_root_list(roots: &[PathBuf]) -> Vec<String> {
    let mut keys = Vec::new();
    for root in roots {
        if root.as_os_str().is_empty() {
            continue;
        }
        let raw_key = canonical_compare_key(root);
        if !raw_key.is_empty() && !keys.contains(&raw_key) {
            keys.push(raw_key);
        }
        if let Ok(canon) = fs::canonicalize(root) {
            let canon_key = canonical_compare_key(&canon);
            if !canon_key.is_empty() && !keys.contains(&canon_key) {
                keys.push(canon_key);
            }
        }
    }
    keys
}

/// 将路径转为跨平台一致的比较键：剥离 Windows `\\?\` 扩展前缀、统一正斜杠、去除尾斜杠，
/// 并在默认大小写不敏感平台（Windows 与 macOS APFS）统一转小写，防大写变体绕过黑名单。
fn canonical_compare_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = raw
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!("//{rest}"))
        .or_else(|| raw.strip_prefix(r"\\?\").map(str::to_owned))
        .unwrap_or_else(|| raw.into_owned());
    let unified = stripped.replace('\\', "/");
    let trimmed = if unified.len() > 1 {
        unified.trim_end_matches('/').to_owned()
    } else {
        unified
    };
    #[cfg(any(windows, target_os = "macos"))]
    {
        trimmed.to_ascii_lowercase()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        trimmed
    }
}

/// 按路径段边界判断 `candidate_key` 是否等于或位于 `root_key` 之下。
fn is_key_within_root(candidate_key: &str, root_key: &str) -> bool {
    if root_key.is_empty() {
        return false;
    }
    if candidate_key == root_key {
        return true;
    }
    if root_key == "/" {
        return candidate_key.starts_with('/');
    }
    candidate_key
        .strip_prefix(root_key)
        .is_some_and(|rest| rest.starts_with('/'))
}
