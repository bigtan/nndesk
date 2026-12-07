//! 跨平台更新载荷应用细节：Windows 管理员 Inno 安装器 UAC 提权静默升级与迁移、macOS `.app` Bundle 同卷原子替换、
//! Linux `AppImage` 原地原子替换与 Unix 便携二进制替换。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use uuid::Uuid;

use crate::error::InfraError;
#[cfg(not(windows))]
use crate::updater::{install::is_dir_writable, staging::ExtractedUpdatePayload};

/// 构造目标文件或目录的同父级 `.old` 备份路径。
pub(super) fn old_backup_path(target_path: &Path) -> PathBuf {
    let mut os = target_path.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}

/// Windows 平台写出并拉起后台 PowerShell 协调脚本，在当前进程退出后直接启动带 `PrivilegesRequired=admin`
/// 的 Inno Setup 安装程序完成静默升级与迁移。
///
/// 设计约束与取舍：
/// - **严禁**对 `powershell.exe` 传入 `DETACHED_PROCESS`：Win32 `CREATE_NO_WINDOW` 与 `DETACHED_PROCESS` 互斥，
///   使用 `DETACHED_PROCESS` 会剥离控制台并阻止创建隐藏控制台，导致 Windows PowerShell 5.1 `ConsoleHost`
///   直接以退出码 `0` 静默退出、一行 `-File` 脚本也不执行；改用 `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP`
///   并配合 `Stdio::null()` 与 `-NonInteractive`，既不闪现黑框、与父进程信号组解耦，又保证脚本完整运行；
/// - 写出 `.ps1` 时前置 UTF-8 BOM（`0xEF 0xBB 0xBF`），避免中文 Windows 下 PowerShell 5.1 按 GBK 解析无 BOM
///   脚本导致含中文用户名或安装目录的路径乱码；
/// - 严禁对 `setup.exe` 传入 `-Verb RunAs`：Inno Setup 6 官方文档明确要求必须由非提权进程直接启动安装器，
///   由其非提权 bootstrapper 自动弹一次 UAC 并保留原普通用户令牌；若预先 `-Verb RunAs` 提权启动，
///   Inno `[Run]` 中的 `runasoriginaluser` 将彻底失效，导致升级重启后的 `nnDesk.exe` 落入管理员高完整性级别
///   （触发 Windows UIPI 阻断文件拖放，并在异账号 UAC 下错读管理员配置目录）；
/// - `target_install_dir` 为 `Some`（管理员安装态）时附加 `/DIR="..."` 保持原安装目录；
///   为 `None`（历史 `HKCU` 每用户迁移态）时不传 `/DIR`，由管理员安装程序默认迁入 `{autopf}\nnDesk` 并清理旧版；
/// - 安装成功后由 Inno `[Run]` 配合 `/RELAUNCH` + `runasoriginaluser` 以原普通用户令牌重启 `nnDesk.exe`；
/// - 仅在 UAC 被取消或安装器返回非零退出码时，由普通用户权限的协调脚本重启 `fallbackExe` 恢复现场。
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

/// 按指定待退出 `target_pid` 写出带 UTF-8 BOM 的升级协调脚本并以隐藏控制台拉起 `powershell.exe`
/// （供生产与隔离回归测试复用，测试可直接驱动真实 `powershell.exe` 验证启动标志、UTF-8 BOM 与清理闭环）。
#[cfg(windows)]
pub fn spawn_windows_installer_helper_for_pid(
    target_pid: u32,
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    updates_root: &Path,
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
    let install_log_path = updates_root.join("last-install.log");
    let script = render_windows_installer_script(
        target_pid,
        installer_path,
        staging_dir,
        current_exe,
        target_install_dir,
        Some(&install_log_path),
    );

    let mut script_bytes = Vec::with_capacity(UTF8_BOM.len() + script.len());
    script_bytes.extend_from_slice(UTF8_BOM);
    script_bytes.extend_from_slice(script.as_bytes());
    fs::write(&script_path, &script_bytes)
        .map_err(|error| InfraError::storage_io("write_windows_installer_script", error))?;

    let powershell_exe = resolve_windows_powershell_exe();
    Command::new(&powershell_exe)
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

/// 优先解析 `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe` 绝对路径，
/// 避免依赖 `PATH` 或受工作目录同名文件干扰；系统路径不存在时回退至 `"powershell.exe"`。
#[cfg(windows)]
fn resolve_windows_powershell_exe() -> PathBuf {
    if let Some(system_root) = std::env::var_os("SystemRoot") {
        let candidate = PathBuf::from(system_root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("powershell.exe")
}

/// 生成 Windows 管理员 Inno Setup 升级协调 PowerShell 脚本（纯函数，便于跨平台单测验证参数拼装）。
///
/// 关键约束：
/// - 通过普通用户态 `Start-Process -FilePath $setupExe ... -Wait -PassThru` 直接启动安装器（**严禁** `-Verb RunAs`）：
///   因 `nndesk.iss` 已声明 `PrivilegesRequired=admin`，Inno 非提权 bootstrapper 会自动触发一次 UAC
///   并保留原普通用户令牌，使 `[Run]` 的 `runasoriginaluser` 生效，同时向协调脚本返回真实 `$proc.ExitCode`；
/// - 使用 `/SILENT`（而非 `/VERYSILENT`）搭配 `/SUPPRESSMSGBOXES /NORESTART /SP- /CLOSEAPPLICATIONS /RELAUNCH`：
///   全程零交互自动执行，但向用户展示原生态进度窗口（停服、覆盖文件、驱动配置可见），消除 UAC 确认后黑盒空屏等待，
///   安装完成后由 Inno `[Run]` 搭配 `runasoriginaluser` 以原普通用户权限自动重启新版 `nnDesk.exe`；
/// - 传入可选 `install_log_path` 时附加 `"/LOG=""$installLog"""`：成功（退出码 0）自动清理日志，失败或异常时保留日志供排障；
/// - PowerShell 5.1 `Start-Process -ArgumentList` 按空格直拼命令行，不自动为含空格元素补引号，
///   同时 Windows `CommandLineToArgvW` 会把路径尾部反斜杠与紧随的 `"` 解析为转义引号，
///   因此当 `target_install_dir` 为 `Some` 时必须先剥离非盘符根的尾部反斜杠，再用 `"/DIR=""$installDir"""` 精确包裹；
/// - 当 `target_install_dir` 为 `None`（历史 `HKCU` 每用户迁移态）时不传 `/DIR`，由安装程序默认迁入 `{autopf}\nnDesk`。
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

    let mut extra_vars = String::new();
    let mut arg_lines = vec![
        "        '/SILENT'".to_owned(),
        "        '/SUPPRESSMSGBOXES'".to_owned(),
        "        '/NORESTART'".to_owned(),
        "        '/SP-'".to_owned(),
        "        '/CLOSEAPPLICATIONS'".to_owned(),
        "        '/RELAUNCH'".to_owned(),
    ];

    if let Some(install_dir) = target_install_dir {
        let normalized_dir = normalize_windows_dir_for_inno(install_dir);
        let dir_escaped = escape_ps(&normalized_dir);
        extra_vars.push_str(&format!("$installDir = '{dir_escaped}'\n"));
        arg_lines.push("        \"/DIR=\"\"$installDir\"\"\"".to_owned());
    }

    let (pre_log_cleanup, catch_log_line, post_log_handling) = if let Some(log_path) =
        install_log_path
    {
        let log_escaped = escape_ps(&log_path.to_string_lossy());
        extra_vars.push_str(&format!("$installLog = '{log_escaped}'\n"));
        arg_lines.push("        \"/LOG=\"\"$installLog\"\"\"".to_owned());
        (
            "Remove-Item -LiteralPath $installLog -Force -ErrorAction SilentlyContinue\n",
            "    Set-Content -LiteralPath $installLog -Value $_.Exception.Message -Encoding UTF8 -ErrorAction SilentlyContinue\n",
            "if ($exitCode -eq 0) {\n    Remove-Item -LiteralPath $installLog -Force -ErrorAction SilentlyContinue\n} elseif (-not (Test-Path -LiteralPath $installLog)) {\n    Set-Content -LiteralPath $installLog -Value \"Installer exited with code $exitCode\" -Encoding UTF8 -ErrorAction SilentlyContinue\n}\n",
        )
    } else {
        ("", "", "")
    };
    let arg_list_body = arg_lines.join(",\n");

    format!(
        r#"$ErrorActionPreference = 'Stop'
$targetPid = {target_pid}
$setupExe = '{setup_exe}'
{extra_vars}$fallbackExe = '{fallback_exe}'
$stagingDir = '{staging}'

for ($i = 0; $i -lt 150; $i++) {{
    if (-not (Get-Process -Id $targetPid -ErrorAction SilentlyContinue)) {{ break }}
    Start-Sleep -Milliseconds 200
}}

{pre_log_cleanup}$exitCode = 1
try {{
    $proc = Start-Process -FilePath $setupExe -ArgumentList @(
{arg_list_body}
    ) -Wait -PassThru
    if ($null -ne $proc -and $null -ne $proc.ExitCode) {{
        $exitCode = $proc.ExitCode
    }}
}} catch {{
{catch_log_line}    $exitCode = 1
}}

{post_log_handling}if ($exitCode -ne 0 -and (Test-Path -LiteralPath $fallbackExe)) {{
    try {{
        Start-Process -FilePath $fallbackExe
    }} catch {{}}
}}

Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
"#
    )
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
