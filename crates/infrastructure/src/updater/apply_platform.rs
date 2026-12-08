//! 跨平台更新载荷应用细节：Windows 管理员 Inno 安装器 UAC 提权升级与原用户令牌重启、macOS `.app` Bundle 同卷原子替换、
//! Linux `AppImage` 原地原子替换与 Unix 便携二进制替换。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use uuid::Uuid;

#[cfg(not(windows))]
use crate::updater::{install::is_dir_writable, staging::ExtractedUpdatePayload};
use crate::{error::InfraError, updater::install::WINDOWS_INNO_UNINSTALL_SUBKEY};

/// Windows 升级协调脚本在 UAC 取消或安装器异常退出时写出的单次失败提示文件名。
pub const LAST_UPDATE_ERROR_FILE_NAME: &str = "last-update-error.txt";

/// 读取并一次性消费（删除）上一次自更新留下的失败提示文本（如 UAC 被取消或安装器非零退出码）。
///
/// 设计原因、约束与取舍：跳过符号链接与 >64 KiB 异常文件，剥离 PowerShell 5.1 UTF-8 BOM（`\u{FEFF}`），读取一次后删除防重复提示。
pub fn take_last_update_failure_notice(updates_root: &Path) -> Option<String> {
    let notice_path = updates_root.join(LAST_UPDATE_ERROR_FILE_NAME);
    let meta = fs::symlink_metadata(&notice_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    if meta.len() > 64 * 1024 {
        let _ = fs::remove_file(&notice_path);
        return None;
    }
    let raw = fs::read_to_string(&notice_path).ok();
    let _ = fs::remove_file(&notice_path);
    let cleaned = raw.as_deref()?.trim_start_matches('\u{feff}').trim();
    (!cleaned.is_empty()).then(|| cleaned.to_owned())
}

/// 构造目标文件或目录的同父级 `.old` 备份路径。
pub(super) fn old_backup_path(target_path: &Path) -> PathBuf {
    let mut os = target_path.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}

/// Windows 平台写出并拉起后台非提权 PowerShell 协调脚本，待当前进程退出后通过 `-Verb RunAs` 提权执行 Inno 安装程序，
/// 并在升级完成后由协调脚本自身以原普通用户令牌重启新版 `nnDesk.exe`。
///
/// 设计原因、约束与取舍：
/// - 根治 Windows 11 `DetectorsAdminProtection` 下无 `-Verb RunAs` 时 Inno 引导器不弹 UAC、被 `/SUPPRESSMSGBOXES` 3ms 静默中止的缺陷；
/// - 协调脚本天然持有原普通用户（Medium IL）令牌，直接重启客户端即可保持文件拖放与 `%USERPROFILE%` 一致，无需依赖 `/RELAUNCH`。
#[cfg(windows)]
pub(super) fn spawn_windows_installer_helper(
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    updates_root: &Path,
) -> Result<(), InfraError> {
    spawn_windows_installer_helper_for_pid(
        std::process::id(),
        installer_path,
        staging_dir,
        current_exe,
        target_install_dir,
        updates_root,
    )
    .map(|_| ())
}

/// 按指定待退出 `target_pid` 生成升级协调脚本并以隐藏控制台拉起 `powershell.exe`。
#[cfg(windows)]
pub fn spawn_windows_installer_helper_for_pid(
    target_pid: u32,
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    updates_root: &Path,
) -> Result<std::process::Child, InfraError> {
    let install_log_path = updates_root.join("last-install.log");
    let script = render_windows_installer_script(
        target_pid,
        installer_path,
        staging_dir,
        current_exe,
        target_install_dir,
        Some(&install_log_path),
    );
    spawn_windows_powershell_apply_script(updates_root, target_pid, &script)
}

/// 在 `updates_root/apply/` 下写出带 UTF-8 BOM 的 `.ps1` 脚本并以 `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP`
/// 启动隐藏 `powershell.exe`（禁用互斥的 `DETACHED_PROCESS` 以防 PowerShell 5.1 `ConsoleHost` 空转退出）。
#[cfg(windows)]
pub fn spawn_windows_powershell_apply_script(
    updates_root: &Path,
    target_pid: u32,
    script: &str,
) -> Result<std::process::Child, InfraError> {
    use std::{os::windows::process::CommandExt, process::Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

    let apply_dir = updates_root.join("apply");
    fs::create_dir_all(&apply_dir)
        .map_err(|error| InfraError::storage_io("create_update_apply_dir", error))?;
    let script_path = apply_dir.join(format!(
        "apply-installer-{target_pid}-{}.ps1",
        Uuid::new_v4()
    ));

    let mut script_bytes = Vec::with_capacity(UTF8_BOM.len() + script.len());
    script_bytes.extend_from_slice(UTF8_BOM);
    script_bytes.extend_from_slice(script.as_bytes());
    fs::write(&script_path, &script_bytes)
        .map_err(|error| InfraError::storage_io("write_windows_installer_script", error))?;

    Command::new(resolve_windows_powershell_exe())
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map_err(|error| InfraError::Update {
            reason: format!("启动 Windows 安装升级协调进程失败：{error}"),
        })
}

/// 优先解析 `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe` 绝对路径，避免受工作目录同名文件干扰。
#[cfg(windows)]
fn resolve_windows_powershell_exe() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"))
}

/// 生成 Windows 管理员 Inno Setup 提权升级协调 PowerShell 脚本（纯函数，便于跨平台单测校验参数与状态流转）。
///
/// 设计原因、约束与取舍：
/// - 使用 `Start-Process -FilePath $setupExe -Verb RunAs ... -Wait -PassThru` 并移除 `/RELAUNCH`，直接由 `appinfo` 唤起真实 UAC；
/// - `$exitCode -eq 0` 时由本非提权脚本按优先级（`$installDir\nnDesk.exe` → `HKLM` 卸载项 `InstallLocation`
///   → `$env:ProgramFiles\nnDesk\nnDesk.exe` → `$fallbackExe`）定位并以普通用户令牌重启客户端；
/// - UAC 被取消（Win32 `1223`）或 `$exitCode -ne 0` 时在 `$installLog` 同目录写入 `last-update-error.txt` 并拉起 `$fallbackExe`。
pub fn render_windows_installer_script(
    target_pid: u32,
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    install_log_path: Option<&Path>,
) -> String {
    let setup_exe = escape_ps(&installer_path.to_string_lossy());
    let staging = escape_ps(&staging_dir.to_string_lossy());
    let fallback_exe = escape_ps(&current_exe.to_string_lossy());
    let uninstall_reg_key = escape_ps(&format!(r"HKLM:\{WINDOWS_INNO_UNINSTALL_SUBKEY}"));

    let mut arg_lines = vec![
        "        '/SILENT'",
        "        '/SUPPRESSMSGBOXES'",
        "        '/NORESTART'",
        "        '/SP-'",
        "        '/CLOSEAPPLICATIONS'",
    ];
    let install_dir_escaped = if let Some(install_dir) = target_install_dir {
        arg_lines.push("        \"/DIR=\"\"$installDir\"\"\"");
        escape_ps(&normalize_windows_dir_for_inno(install_dir))
    } else {
        String::new()
    };

    let mut extra_vars = String::new();
    let (pre_log_cleanup, post_success_cleanup, post_failure_logging) = if let Some(log_path) =
        install_log_path
    {
        let log_escaped = escape_ps(&log_path.to_string_lossy());
        let err_file = log_path
            .parent()
            .unwrap_or(Path::new("."))
            .join(LAST_UPDATE_ERROR_FILE_NAME);
        let err_escaped = escape_ps(&err_file.to_string_lossy());
        extra_vars.push_str(&format!(
            "$installLog = '{log_escaped}'\n$updateErrorFile = '{err_escaped}'\n"
        ));
        arg_lines.push("        \"/LOG=\"\"$installLog\"\"\"");
        (
            "Remove-Item -LiteralPath $installLog, $updateErrorFile -Force -ErrorAction SilentlyContinue\n",
            "    Remove-Item -LiteralPath $installLog, $updateErrorFile -Force -ErrorAction SilentlyContinue\n",
            "    if (-not (Test-Path -LiteralPath $installLog)) { Set-Content -LiteralPath $installLog -Value \"Installer exited with code $exitCode ($failureReason)\" -Encoding UTF8 -ErrorAction SilentlyContinue }\n    Set-Content -LiteralPath $updateErrorFile -Value $failureReason -Encoding UTF8 -ErrorAction SilentlyContinue\n",
        )
    } else {
        ("", "", "")
    };
    let arg_list_body = arg_lines.join(",\n");

    format!(
        r#"$ErrorActionPreference = 'Stop'
$targetPid = {target_pid}
$setupExe = '{setup_exe}'
$installDir = '{install_dir_escaped}'
{extra_vars}$fallbackExe = '{fallback_exe}'
$stagingDir = '{staging}'
$uninstallRegPath = '{uninstall_reg_key}'
for ($i = 0; $i -lt 150; $i++) {{
    if (-not (Get-Process -Id $targetPid -ErrorAction SilentlyContinue)) {{ break }}
    Start-Sleep -Milliseconds 200
}}
{pre_log_cleanup}$exitCode = 1
$failureReason = ''
try {{
    $proc = Start-Process -FilePath $setupExe -Verb RunAs -ArgumentList @(
{arg_list_body}
    ) -Wait -PassThru
    if ($null -ne $proc -and $null -ne $proc.ExitCode) {{ $exitCode = $proc.ExitCode }}
}} catch {{
    $win32Ex = $_.Exception -as [System.ComponentModel.Win32Exception]
    if ($null -eq $win32Ex -and $null -ne $_.Exception.InnerException) {{ $win32Ex = $_.Exception.InnerException -as [System.ComponentModel.Win32Exception] }}
    if ($null -ne $win32Ex -and $win32Ex.NativeErrorCode -eq 1223) {{
        $exitCode = 1223
        $failureReason = '用户取消了 UAC 管理员提权确认（退出码 1223）'
    }} else {{
        $exitCode = if ($null -ne $win32Ex -and $win32Ex.NativeErrorCode -ne 0) {{ $win32Ex.NativeErrorCode }} else {{ 1 }}
        $failureReason = "启动升级安装程序失败（退出码 $exitCode）：$($_.Exception.Message)"
    }}
}}
if ($exitCode -eq 0) {{
{post_success_cleanup}    $candidates = @()
    if ($installDir -ne '') {{ $candidates += (Join-Path $installDir 'nnDesk.exe') }}
    try {{
        $regItem = Get-ItemProperty -LiteralPath $uninstallRegPath -Name 'InstallLocation' -ErrorAction SilentlyContinue
        if ($null -ne $regItem -and -not [string]::IsNullOrWhiteSpace($regItem.InstallLocation)) {{
            $candidates += (Join-Path ($regItem.InstallLocation.Trim().Trim('"')) 'nnDesk.exe')
        }}
    }} catch {{}}
    if (-not [string]::IsNullOrWhiteSpace($env:ProgramFiles)) {{ $candidates += (Join-Path $env:ProgramFiles 'nnDesk\nnDesk.exe') }}
    $candidates += $fallbackExe
    foreach ($relaunchExe in $candidates) {{
        if (-not [string]::IsNullOrWhiteSpace($relaunchExe) -and (Test-Path -LiteralPath $relaunchExe -PathType Leaf)) {{
            try {{ Start-Process -FilePath $relaunchExe }} catch {{}}
            break
        }}
    }}
}} else {{
    if ([string]::IsNullOrWhiteSpace($failureReason)) {{ $failureReason = "升级安装程序未完成（退出码 $exitCode）" }}
{post_failure_logging}    if (Test-Path -LiteralPath $fallbackExe -PathType Leaf) {{ try {{ Start-Process -FilePath $fallbackExe }} catch {{}} }}
}}
Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
"#
    )
}

/// 校验目标父目录可写并返回父目录切片，供 Unix 原地替换统一复用。
#[cfg(not(windows))]
fn require_writable_parent<'a>(
    target: &'a Path,
    missing_parent_msg: &'static str,
    readonly_msg: &'static str,
) -> Result<&'a Path, InfraError> {
    let parent = target.parent().ok_or_else(|| InfraError::Update {
        reason: missing_parent_msg.to_owned(),
    })?;
    if !is_dir_writable(parent) {
        return Err(InfraError::Update {
            reason: readonly_msg.to_owned(),
        });
    }
    Ok(parent)
}

/// 在同父目录拷贝生成 `0755` 临时可执行文件，供 Linux `AppImage` 与 Unix 便携二进制原子替换复用。
#[cfg(not(windows))]
fn stage_executable_copy(src: &Path, parent: &Path, prefix: &str) -> Result<PathBuf, InfraError> {
    use std::os::unix::fs::PermissionsExt;
    let incoming = parent.join(format!("{prefix}{}", Uuid::new_v4()));
    fs::copy(src, &incoming).map_err(|err| InfraError::storage_io("copy_staged_binary", err))?;
    fs::set_permissions(&incoming, fs::Permissions::from_mode(0o755))
        .map_err(|err| InfraError::storage_io("chmod_incoming_binary", err))?;
    Ok(incoming)
}

/// 将已准备好的同卷临时目标以 `.old` 备份方式原子替换为 `target_path`，替换失败时自动恢复备份。
#[cfg(not(windows))]
fn swap_target_with_old_backup(
    incoming_path: &Path,
    target_path: &Path,
    op: &'static str,
) -> Result<(), InfraError> {
    let backup = old_backup_path(target_path);
    if let Ok(meta) = fs::symlink_metadata(&backup)
        && !meta.file_type().is_symlink()
    {
        let _ = if meta.is_dir() {
            fs::remove_dir_all(&backup)
        } else {
            fs::remove_file(&backup)
        };
    }
    fs::rename(target_path, &backup).map_err(|error| InfraError::storage_io(op, error))?;
    if let Err(error) = fs::rename(incoming_path, target_path) {
        let _ = fs::rename(&backup, target_path);
        let _ = if incoming_path.is_dir() {
            fs::remove_dir_all(incoming_path)
        } else {
            fs::remove_file(incoming_path)
        };
        return Err(InfraError::storage_io(op, error));
    }
    Ok(())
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
    let parent = require_writable_parent(
        target_bundle,
        "无法解析 nnDesk.app 所在父目录",
        "当前应用所在目录无写入权限，请先将 nnDesk.app 移至“应用程序”后再更新",
    )?;
    let incoming = parent.join(format!(".nnDesk.app.incoming-{}", Uuid::new_v4()));
    if let Err(err) = copy_dir_recursive_no_symlinks(staged_bundle, &incoming) {
        let _ = fs::remove_dir_all(&incoming);
        return Err(err);
    }
    swap_target_with_old_backup(&incoming, target_bundle, "replace_current_app_bundle")?;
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
    let target_meta = fs::symlink_metadata(target_appimage)
        .map_err(|error| InfraError::storage_io("stat_target_appimage", error))?;
    if target_meta.file_type().is_symlink() || !target_meta.is_file() {
        return Err(InfraError::Update {
            reason: "当前 AppImage 路径不是可替换的常规文件，请前往发布页手动更新".to_owned(),
        });
    }
    let parent = require_writable_parent(
        target_appimage,
        "无法解析 AppImage 所在父目录",
        "当前 AppImage 所在目录无写入权限，请前往发布页手动更新",
    )?;
    let incoming = stage_executable_copy(staged_appimage, parent, ".nndesk-appimage-incoming-")?;
    swap_target_with_old_backup(&incoming, target_appimage, "replace_current_appimage")?;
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
        fs::read_dir(src).map_err(|err| InfraError::storage_io("read_staged_bundle", err))?
    {
        let entry = entry.map_err(|error| InfraError::storage_io("iter_staged_bundle", error))?;
        let (from, to) = (entry.path(), dst.join(entry.file_name()));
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

/// Unix 便携二进制原地原子替换并拉起新版进程（兼容历史便携压缩包）。
#[cfg(not(windows))]
pub(super) fn apply_unix_portable_in_place_and_relaunch(
    payload: &ExtractedUpdatePayload,
    current_exe: &Path,
) -> Result<(), InfraError> {
    let parent = require_writable_parent(
        current_exe,
        "无法解析当前程序父目录",
        "当前程序安装目录无写入权限，请前往发布页手动替换",
    )?;
    let incoming = stage_executable_copy(&payload.desktop_binary, parent, ".nndesk-incoming-")?;
    swap_target_with_old_backup(&incoming, current_exe, "replace_current_desktop")?;

    if let Some(host_src) = &payload.host_binary
        && let Ok(host_tmp) = stage_executable_copy(host_src, parent, ".nndesk-host-incoming-")
    {
        let host_dst = parent.join("nndesk-host");
        if host_dst.exists() {
            let _ = swap_target_with_old_backup(&host_tmp, &host_dst, "replace_current_host");
        } else if fs::rename(&host_tmp, &host_dst).is_err() {
            let _ = fs::remove_file(&host_tmp);
        }
    }

    spawn_unix_relaunch_after_exit(current_exe, false).map_err(|error| InfraError::Update {
        reason: format!("替换完成但重启新版失败，请手动重新打开 nnDesk：{error}"),
    })?;
    let _ = fs::remove_dir_all(&payload.staging_dir);
    Ok(())
}

/// 返回 Unix 脱离重启脚本（使用 `$1` PID 与 `$2` 目标路径位置参数，严禁字符串拼接以杜绝注入）。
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
