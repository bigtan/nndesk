//! 跨平台更新载荷应用细节：Windows Inno 安装器静默/引导升级、macOS `.app` Bundle 同卷原子替换、
//! Linux `AppImage` 原地原子替换与历史便携二进制替换。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use uuid::Uuid;

#[cfg(not(windows))]
use crate::updater::install::is_dir_writable;
use crate::{error::InfraError, updater::staging::ExtractedUpdatePayload};

/// 构造目标文件或目录的同父级 `.old` 备份路径。
pub(super) fn old_backup_path(target_path: &Path) -> PathBuf {
    let mut os = target_path.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}

/// Windows 平台写出并拉起脱离 PowerShell 协调脚本，在当前进程退出后执行 Inno Setup 安装升级。
///
/// 当 `silent_install_dir` 为 `Some` 时执行每用户无感静默覆盖升级并在退出码为 0 后拉起新版；
/// 为 `None`（如便携运行态迁移至安装版）时拉起交互式安装向导。
#[cfg(windows)]
pub(super) fn spawn_windows_installer_helper(
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    silent_install_dir: Option<&Path>,
    updates_root: &Path,
) -> Result<(), InfraError> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    let apply_dir = updates_root.join("apply");
    fs::create_dir_all(&apply_dir)
        .map_err(|error| InfraError::storage_io("create_update_apply_dir", error))?;

    let pid = std::process::id();
    let script_path = apply_dir.join(format!("apply-installer-{pid}-{}.ps1", Uuid::new_v4()));
    let script = render_windows_installer_script(
        pid,
        installer_path,
        staging_dir,
        current_exe,
        silent_install_dir,
    );

    fs::write(&script_path, script.as_bytes())
        .map_err(|error| InfraError::storage_io("write_windows_installer_script", error))?;

    Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script_path)
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
        .map_err(|error| InfraError::Update {
            reason: format!("启动 Windows 安装升级协调进程失败：{error}"),
        })?;

    Ok(())
}

/// 生成 Windows Inno Setup 升级协调 PowerShell 脚本（纯函数，便于跨平台单测验证参数拼装）。
///
/// 关键约束：
/// - PowerShell 5.1 `Start-Process -ArgumentList` 按空格直拼命令行，不自动为含空格元素补引号；
/// - 同时 Windows `CommandLineToArgvW` 会把路径尾部反斜杠与紧随的 `"` 解析为转义引号，
///   因此必须先剥离非盘符根的尾部反斜杠，再用 `"/DIR=""$installDir"""` 精确包裹。
pub fn render_windows_installer_script(
    target_pid: u32,
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    silent_install_dir: Option<&Path>,
) -> String {
    let setup_exe = escape_ps(&installer_path.to_string_lossy());
    let staging = escape_ps(&staging_dir.to_string_lossy());
    let fallback_exe = escape_ps(&current_exe.to_string_lossy());

    if let Some(install_dir) = silent_install_dir {
        let normalized_dir = normalize_windows_dir_for_inno(install_dir);
        let dir_escaped = escape_ps(&normalized_dir);
        let launched_exe = escape_ps(
            &Path::new(&normalized_dir)
                .join("nnDesk.exe")
                .to_string_lossy(),
        );
        format!(
            r#"$ErrorActionPreference = 'Stop'
$targetPid = {target_pid}
$setupExe = '{setup_exe}'
$installDir = '{dir_escaped}'
$launchedExe = '{launched_exe}'
$fallbackExe = '{fallback_exe}'
$stagingDir = '{staging}'

for ($i = 0; $i -lt 150; $i++) {{
    if (-not (Get-Process -Id $targetPid -ErrorAction SilentlyContinue)) {{ break }}
    Start-Sleep -Milliseconds 200
}}

$exitCode = 1
try {{
    $proc = Start-Process -FilePath $setupExe -ArgumentList @(
        '/VERYSILENT',
        '/SUPPRESSMSGBOXES',
        '/NORESTART',
        '/SP-',
        '/CLOSEAPPLICATIONS',
        "/DIR=""$installDir"""
    ) -Wait -PassThru -WindowStyle Hidden
    if ($null -ne $proc) {{
        $exitCode = $proc.ExitCode
    }}
}} catch {{
    $exitCode = 1
}}

if ($exitCode -eq 0 -and (Test-Path -LiteralPath $launchedExe)) {{
    Start-Process -FilePath $launchedExe
}} elseif (Test-Path -LiteralPath $fallbackExe) {{
    Start-Process -FilePath $fallbackExe
}}

Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
"#
        )
    } else {
        format!(
            r#"$ErrorActionPreference = 'Stop'
$targetPid = {target_pid}
$setupExe = '{setup_exe}'
$stagingDir = '{staging}'

for ($i = 0; $i -lt 150; $i++) {{
    if (-not (Get-Process -Id $targetPid -ErrorAction SilentlyContinue)) {{ break }}
    Start-Sleep -Milliseconds 200
}}

try {{
    Start-Process -FilePath $setupExe -Wait
}} catch {{
}}

Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
"#
        )
    }
}

/// 在 macOS 下对目标 `.app` Bundle 执行同父目录原子替换（失败自动回滚）并用 `open -n` 重启新版。
#[cfg(target_os = "macos")]
pub(super) fn apply_macos_app_bundle_and_relaunch(
    staged_bundle: &Path,
    staging_dir: &Path,
    target_bundle: &Path,
) -> Result<(), InfraError> {
    let target_meta = fs::symlink_metadata(target_bundle)
        .map_err(|error| InfraError::storage_io("stat_target_app_bundle", error))?;
    if target_meta.file_type().is_symlink() || !target_meta.is_dir() {
        return Err(InfraError::Update {
            reason: "当前 nnDesk.app 路径不是可替换的常规应用目录，请前往发布页下载 DMG 手动更新"
                .to_owned(),
        });
    }
    let parent = target_bundle.parent().ok_or_else(|| InfraError::Update {
        reason: "无法解析 nnDesk.app 所在父目录".to_owned(),
    })?;
    if !is_dir_writable(parent) {
        return Err(InfraError::Update {
            reason: "当前应用所在目录无写入权限，请先将 nnDesk.app 移至“应用程序”后再更新"
                .to_owned(),
        });
    }

    let incoming = parent.join(format!(".nnDesk.app.incoming-{}", Uuid::new_v4()));
    if let Err(err) = copy_dir_recursive_no_symlinks(staged_bundle, &incoming) {
        let _ = fs::remove_dir_all(&incoming);
        return Err(err);
    }

    let backup = old_backup_path(target_bundle);
    if let Ok(meta) = fs::symlink_metadata(&backup)
        && !meta.file_type().is_symlink()
        && meta.is_dir()
    {
        let _ = fs::remove_dir_all(&backup);
    }

    fs::rename(target_bundle, &backup)
        .map_err(|error| InfraError::storage_io("backup_current_app_bundle", error))?;
    if let Err(error) = fs::rename(&incoming, target_bundle) {
        let _ = fs::rename(&backup, target_bundle);
        let _ = fs::remove_dir_all(&incoming);
        return Err(InfraError::storage_io("replace_current_app_bundle", error));
    }

    ensure_unix_executable(&target_bundle.join("Contents/MacOS/nnDesk"));
    ensure_unix_executable(&target_bundle.join("Contents/MacOS/nndesk-host"));

    spawn_unix_relaunch_after_exit(target_bundle, true).map_err(|error| InfraError::Update {
        reason: format!("替换应用完成但重启新版失败，请手动重新打开 nnDesk：{error}"),
    })?;
    let _ = fs::remove_dir_all(staging_dir);
    Ok(())
}

/// 在 Linux 下将新版 `AppImage` 同目录原子替换到 `$APPIMAGE`（失败自动回滚）并重新拉起。
#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn apply_linux_appimage_and_relaunch(
    staged_appimage: &Path,
    staging_dir: &Path,
    target_appimage: &Path,
) -> Result<(), InfraError> {
    use std::os::unix::fs::PermissionsExt;

    let target_meta = fs::symlink_metadata(target_appimage)
        .map_err(|error| InfraError::storage_io("stat_target_appimage", error))?;
    if target_meta.file_type().is_symlink() || !target_meta.is_file() {
        return Err(InfraError::Update {
            reason: "当前 AppImage 路径不是可替换的常规文件，请前往发布页手动更新".to_owned(),
        });
    }
    let parent = target_appimage.parent().ok_or_else(|| InfraError::Update {
        reason: "无法解析 AppImage 所在父目录".to_owned(),
    })?;
    if !is_dir_writable(parent) {
        return Err(InfraError::Update {
            reason: "当前 AppImage 所在目录无写入权限，请前往发布页手动更新".to_owned(),
        });
    }

    let incoming = parent.join(format!(".nndesk-appimage-incoming-{}", Uuid::new_v4()));
    fs::copy(staged_appimage, &incoming)
        .map_err(|error| InfraError::storage_io("copy_staged_appimage", error))?;
    fs::set_permissions(&incoming, fs::Permissions::from_mode(0o755))
        .map_err(|error| InfraError::storage_io("chmod_incoming_appimage", error))?;

    let backup = old_backup_path(target_appimage);
    if let Ok(meta) = fs::symlink_metadata(&backup)
        && !meta.file_type().is_symlink()
        && meta.is_file()
    {
        let _ = fs::remove_file(&backup);
    }

    fs::rename(target_appimage, &backup)
        .map_err(|error| InfraError::storage_io("backup_current_appimage", error))?;
    if let Err(error) = fs::rename(&incoming, target_appimage) {
        let _ = fs::rename(&backup, target_appimage);
        let _ = fs::remove_file(&incoming);
        return Err(InfraError::storage_io("replace_current_appimage", error));
    }

    spawn_unix_relaunch_after_exit(target_appimage, false).map_err(|error| InfraError::Update {
        reason: format!("替换 AppImage 完成但重启新版失败，请手动重新打开 nnDesk：{error}"),
    })?;
    let _ = fs::remove_dir_all(staging_dir);
    Ok(())
}

/// 递归复制普通目录树（拒绝符号链接并保留文件可执行权限），用于 macOS 同卷准备 `.app` 副本。
#[cfg(target_os = "macos")]
pub(super) fn copy_dir_recursive_no_symlinks(src: &Path, dst: &Path) -> Result<(), InfraError> {
    fs::create_dir_all(dst)
        .map_err(|error| InfraError::storage_io("create_incoming_bundle_dir", error))?;
    for entry in
        fs::read_dir(src).map_err(|error| InfraError::storage_io("read_staged_bundle", error))?
    {
        let entry = entry.map_err(|error| InfraError::storage_io("iter_staged_bundle", error))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&from)
            .map_err(|error| InfraError::storage_io("stat_staged_bundle_entry", error))?;
        if meta.file_type().is_symlink() {
            return Err(InfraError::Update {
                reason: format!("应用包包含不允许的符号链接：{}", from.display()),
            });
        }
        if meta.is_dir() {
            copy_dir_recursive_no_symlinks(&from, &to)?;
        } else if meta.is_file() {
            fs::copy(&from, &to)
                .map_err(|error| InfraError::storage_io("copy_staged_bundle_file", error))?;
            let _ = fs::set_permissions(&to, meta.permissions());
        }
    }
    Ok(())
}

/// Windows 平台写出并拉起独立 PowerShell 便携二进制替换脚本（兼容历史便携包升级）。
#[cfg(windows)]
pub(super) fn spawn_windows_portable_apply_helper(
    payload: &ExtractedUpdatePayload,
    current_exe: &Path,
    updates_root: &Path,
) -> Result<(), InfraError> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    let apply_dir = updates_root.join("apply");
    fs::create_dir_all(&apply_dir)
        .map_err(|error| InfraError::storage_io("create_update_apply_dir", error))?;

    let pid = std::process::id();
    let script_path = apply_dir.join(format!("apply-{pid}-{}.ps1", Uuid::new_v4()));
    let target_exe = escape_ps(&current_exe.to_string_lossy());
    let staged_exe = escape_ps(&payload.desktop_binary.to_string_lossy());
    let staging_dir = escape_ps(&payload.staging_dir.to_string_lossy());
    let target_host = current_exe
        .parent()
        .map(|p| escape_ps(&p.join("nndesk-host.exe").to_string_lossy()))
        .unwrap_or_default();
    let staged_host = payload
        .host_binary
        .as_ref()
        .map(|p| escape_ps(&p.to_string_lossy()))
        .unwrap_or_default();

    let script = format!(
        r#"$ErrorActionPreference = 'Stop'
$targetPid = {pid}
$targetExe = '{target_exe}'
$stagedExe = '{staged_exe}'
$targetHost = '{target_host}'
$stagedHost = '{staged_host}'
$stagingDir = '{staging_dir}'
$backupExe = "$targetExe.old"

for ($i = 0; $i -lt 150; $i++) {{
    if (-not (Get-Process -Id $targetPid -ErrorAction SilentlyContinue)) {{ break }}
    Start-Sleep -Milliseconds 200
}}

if (Test-Path -LiteralPath $backupExe) {{
    Remove-Item -LiteralPath $backupExe -Force -ErrorAction SilentlyContinue
}}

$movedOld = $false
for ($attempt = 0; $attempt -lt 25; $attempt++) {{
    try {{
        Move-Item -LiteralPath $targetExe -Destination $backupExe -Force
        $movedOld = $true
        break
    }} catch {{
        Start-Sleep -Milliseconds 200
    }}
}}
if (-not $movedOld) {{
    exit 1
}}

try {{
    Move-Item -LiteralPath $stagedExe -Destination $targetExe -Force
}} catch {{
    if (Test-Path -LiteralPath $backupExe) {{
        Move-Item -LiteralPath $backupExe -Destination $targetExe -Force -ErrorAction SilentlyContinue
    }}
    exit 1
}}

if (-not [string]::IsNullOrWhiteSpace($stagedHost) -and (Test-Path -LiteralPath $stagedHost)) {{
    try {{
        $backupHost = "$targetHost.old"
        if (Test-Path -LiteralPath $backupHost) {{
            Remove-Item -LiteralPath $backupHost -Force -ErrorAction SilentlyContinue
        }}
        if (Test-Path -LiteralPath $targetHost) {{
            Move-Item -LiteralPath $targetHost -Destination $backupHost -Force
        }}
        Move-Item -LiteralPath $stagedHost -Destination $targetHost -Force
    }} catch {{
        # 若无头系统服务正在占用 nndesk-host.exe，保留现有服务程序，不影响主客户端升级重启。
    }}
}}

Start-Process -FilePath $targetExe
Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
"#
    );

    fs::write(&script_path, script.as_bytes())
        .map_err(|error| InfraError::storage_io("write_windows_update_script", error))?;

    Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script_path)
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
        .map_err(|error| InfraError::Update {
            reason: format!("启动 Windows 更新替换进程失败：{error}"),
        })?;

    Ok(())
}

/// Unix 便携二进制原地原子替换并拉起新版进程（兼容历史便携压缩包）。
#[cfg(not(windows))]
pub(super) fn apply_unix_portable_in_place_and_relaunch(
    payload: &ExtractedUpdatePayload,
    current_exe: &Path,
) -> Result<(), InfraError> {
    use std::os::unix::fs::PermissionsExt;

    let parent = current_exe.parent().ok_or_else(|| InfraError::Update {
        reason: "无法解析当前程序父目录".to_owned(),
    })?;
    if !is_dir_writable(parent) {
        return Err(InfraError::Update {
            reason: "当前程序安装目录无写入权限，请前往发布页手动替换".to_owned(),
        });
    }

    fs::set_permissions(&payload.desktop_binary, fs::Permissions::from_mode(0o755))
        .map_err(|error| InfraError::storage_io("chmod_staged_desktop", error))?;
    if let Some(host_src) = &payload.host_binary {
        let _ = fs::set_permissions(host_src, fs::Permissions::from_mode(0o755));
    }

    let backup = old_backup_path(current_exe);
    if backup.exists() {
        let _ = fs::remove_file(&backup);
    }

    let incoming = parent.join(format!(".nndesk-incoming-{}", Uuid::new_v4()));
    fs::copy(&payload.desktop_binary, &incoming)
        .map_err(|error| InfraError::storage_io("copy_staged_desktop", error))?;
    fs::set_permissions(&incoming, fs::Permissions::from_mode(0o755))
        .map_err(|error| InfraError::storage_io("chmod_incoming_desktop", error))?;

    fs::rename(current_exe, &backup)
        .map_err(|error| InfraError::storage_io("backup_current_desktop", error))?;
    if let Err(error) = fs::rename(&incoming, current_exe) {
        let _ = fs::rename(&backup, current_exe);
        let _ = fs::remove_file(&incoming);
        return Err(InfraError::storage_io("replace_current_desktop", error));
    }

    if let Some(host_src) = &payload.host_binary {
        let host_dst = parent.join("nndesk-host");
        let host_tmp = parent.join(format!(".nndesk-host-incoming-{}", Uuid::new_v4()));
        if fs::copy(host_src, &host_tmp).is_ok()
            && fs::set_permissions(&host_tmp, fs::Permissions::from_mode(0o755)).is_ok()
        {
            let host_backup = old_backup_path(&host_dst);
            let _ = fs::remove_file(&host_backup);
            if host_dst.exists() {
                let _ = fs::rename(&host_dst, &host_backup);
            }
            if fs::rename(&host_tmp, &host_dst).is_err() {
                let _ = fs::rename(&host_backup, &host_dst);
                let _ = fs::remove_file(&host_tmp);
            }
        }
    }

    spawn_unix_relaunch_after_exit(current_exe, false).map_err(|error| InfraError::Update {
        reason: format!("替换完成但重启新版失败，请手动重新打开 nnDesk：{error}"),
    })?;
    let _ = fs::remove_dir_all(&payload.staging_dir);
    Ok(())
}

/// 返回 Unix 脱离重启脚本（使用 `$1` PID 与 `$2` 目标路径位置参数，严禁字符串拼接以杜绝注入）。
///
/// 设计原因：等待当前旧实例彻底退出并释放 SQLite、Iroh 端口与系统托盘后再拉起新版，
/// 消除新旧实例并发抢占资源竞态。
pub fn unix_relaunch_wait_script(open_macos_bundle: bool) -> &'static str {
    if open_macos_bundle {
        "i=0; while kill -0 \"$1\" 2>/dev/null && [ \"$i\" -lt 150 ]; do sleep 0.1; i=$((i+1)); done; exec open -n \"$2\""
    } else {
        "i=0; while kill -0 \"$1\" 2>/dev/null && [ \"$i\" -lt 150 ]; do sleep 0.1; i=$((i+1)); done; exec \"$2\""
    }
}

/// 通过 `/bin/sh -c` 启动脱离等待子进程：待当前进程退出后再拉起新版，并清理旧 AppImage 挂载环境变量。
#[cfg(not(windows))]
fn spawn_unix_relaunch_after_exit(
    target_path: &Path,
    open_macos_bundle: bool,
) -> std::io::Result<()> {
    let pid = std::process::id().to_string();
    Command::new("/bin/sh")
        .arg("-c")
        .arg(unix_relaunch_wait_script(open_macos_bundle))
        .arg("nndesk-relaunch")
        .arg(pid)
        .arg(target_path)
        .env_remove("APPDIR")
        .env_remove("APPIMAGE")
        .env_remove("ARGV0")
        .env_remove("OWD")
        .spawn()?;
    Ok(())
}

/// 确保 Unix 目标常规可执行文件具备 `0755` 权限（文件不存在时静默跳过）。
#[cfg(target_os = "macos")]
fn ensure_unix_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.file_type().is_symlink()
        && meta.is_file()
    {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
    }
}

/// 规范化 Windows 目录供 Inno `/DIR="..."` 使用：去除尾部多余 `\`，避免与闭合引号组成 `\"` 转义。
fn normalize_windows_dir_for_inno(dir: &Path) -> String {
    let raw = dir.to_string_lossy();
    let trimmed = raw.trim_end_matches(['\\', '/']);
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!("{trimmed}\\")
    } else if trimmed.is_empty() {
        raw.into_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 对 PowerShell 单引号字面量中的单引号进行双写转义。
fn escape_ps(raw: &str) -> String {
    raw.replace('\'', "''")
}
