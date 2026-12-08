//! Windows 11 自更新 UAC 提权协调闭环、原普通用户令牌 4 级重启优先级与失败留痕外置回归测试。
//!
//! @author kongweiguang

use std::{fs, path::Path};

use nndesk_infrastructure::{
    take_last_update_failure_notice,
    updater::{
        LAST_UPDATE_ERROR_FILE_NAME, WINDOWS_INNO_UNINSTALL_SUBKEY, render_windows_installer_script,
    },
};

/// 验证生成的 Windows 提权安装脚本使用 `ProcessStartInfo(Verb='runas')`、UTF-8 Base64 路径解码、4 级重启优先级与 1223 捕获。
#[test]
fn windows_installer_script_enforces_runas_uac_without_relaunch_and_ordered_candidates() {
    let script = render_windows_installer_script(
        9527,
        Path::new(r"C:\Users\demo\.nndesk\updates\staging\0.2.0\setup.exe"),
        Path::new(r"C:\Users\demo\.nndesk\updates\staging\0.2.0"),
        Path::new(r"C:\Users\demo\AppData\Local\Programs\nnDesk\nnDesk.exe"),
        Some(Path::new(r"C:\Program Files\nnDesk\")),
        Some(Path::new(r"C:\Users\demo\.nndesk\updates\last-install.log")),
    );

    // 1) 必须通过 ProcessStartInfo(UseShellExecute=true, Verb='runas') 唤起真实 UAC 并保留 Win32Exception 链，且彻底移除 '/RELAUNCH'。
    assert!(script.contains("$psi.UseShellExecute = $true"));
    assert!(script.contains("$psi.Verb = 'runas'"));
    assert!(script.contains("[System.Diagnostics.Process]::Start($psi)"));
    assert!(script.contains("$proc.WaitForExit()"));
    assert!(!script.contains("'/RELAUNCH'"));
    assert!(script.contains("'/SILENT'"));
    assert!(script.contains("'/SUPPRESSMSGBOXES'"));
    assert!(script.contains("'/NORESTART'"));
    assert!(script.contains("'/SP-'"));
    assert!(script.contains("'/CLOSEAPPLICATIONS'"));

    // 2) 严格校验 4 级定位顺序：$installDir -> HKLM Uninstall InstallLocation -> $env:ProgramFiles -> $fallbackExe，且携带工作目录。
    assert!(script.contains("Decode-Utf8Base64"));
    let idx_install_dir = script
        .find("Join-Path $installDir 'nnDesk.exe'")
        .expect("priority 1: $installDir\\nnDesk.exe");
    let idx_hklm_reg = script
        .find("Get-ItemProperty -LiteralPath $uninstallRegPath -Name 'InstallLocation'")
        .expect("priority 2: HKLM InstallLocation");
    let idx_program_files = script
        .find(r"Join-Path $env:ProgramFiles 'nnDesk\nnDesk.exe'")
        .expect("priority 3: $env:ProgramFiles\\nnDesk\\nnDesk.exe");
    let idx_fallback = script
        .find("$candidates += $fallbackExe")
        .expect("priority 4: $fallbackExe");
    assert!(idx_install_dir < idx_hklm_reg);
    assert!(idx_hklm_reg < idx_program_files);
    assert!(idx_program_files < idx_fallback);
    assert!(script.contains("-WorkingDirectory $workDir"));
    assert!(script.contains("-WorkingDirectory $fallbackDir"));

    // 3) 必须沿完整 InnerException 链捕获 UAC 取消（1223）并用 try/finally 保证暂存目录与脚本自身清理。
    assert!(script.contains("while ($null -ne $curEx)"));
    assert!(script.contains("1223"));
    assert!(script.contains("} finally {"));
    assert!(!WINDOWS_INNO_UNINSTALL_SUBKEY.is_empty());
    assert!(!LAST_UPDATE_ERROR_FILE_NAME.is_empty());
}

/// 验证 `take_last_update_failure_notice` 正确剥离 UTF-8 BOM、一次性消费删除并拒绝超大异常文件。
#[test]
fn take_last_update_failure_notice_strips_utf8_bom_and_consumes_once() {
    let temp = tempfile::tempdir().expect("tempdir");
    let updates_root = temp.path().join("updates");
    fs::create_dir_all(&updates_root).unwrap();

    // 无错误标记文件时返回 None。
    assert_eq!(take_last_update_failure_notice(&updates_root), None);

    // 模拟 Windows PowerShell 5.1 `Set-Content -Encoding UTF8` 写入带 UTF-8 BOM 的文本。
    let err_path = updates_root.join(LAST_UPDATE_ERROR_FILE_NAME);
    let mut bom_content = vec![0xEF, 0xBB, 0xBF];
    bom_content.extend_from_slice("  用户取消了 UAC 管理员提权确认（退出码 1223）\r\n".as_bytes());
    fs::write(&err_path, bom_content).unwrap();

    let first = take_last_update_failure_notice(&updates_root);
    assert_eq!(
        first.as_deref(),
        Some("用户取消了 UAC 管理员提权确认（退出码 1223）")
    );
    assert!(
        !err_path.exists(),
        "读取一次后必须立即删除 last-update-error.txt"
    );
    assert_eq!(take_last_update_failure_notice(&updates_root), None);

    // 仅含 BOM 和空白的空标记文件也应被清理并返回 None。
    fs::write(&err_path, "\u{feff}   \r\n").unwrap();
    assert_eq!(take_last_update_failure_notice(&updates_root), None);
    assert!(!err_path.exists());

    // 超过 64 KiB 的异常损坏文件必须安全丢弃并删除，防止重复读取大文件。
    fs::write(&err_path, vec![b'x'; 70 * 1024]).unwrap();
    assert_eq!(take_last_update_failure_notice(&updates_root), None);
    assert!(!err_path.exists());
}

/// 返回一个已退出的短生命周期 Windows 子进程 PID，供协调脚本立即越过等待旧进程循环。
#[cfg(windows)]
fn exited_windows_pid() -> u32 {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = std::process::Command::new("cmd.exe")
        .args(["/C", "exit", "0"])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .expect("spawn short-lived cmd");
    let pid = child.id();
    let _ = child.wait();
    pid
}

/// 为生产协调脚本前置隔离桩：拦截 `-Verb RunAs` 避免 CI 弹出真实系统 UAC 模态框、支持模拟用户拒绝 UAC（1223）、
/// 隔离注册表 `HKLM` 查询与 `$env:ProgramFiles`，并记录非提权普通用户重启调用。
#[cfg(windows)]
fn build_isolated_ps_harness(
    production_script: &str,
    simulate_uac_cancel: bool,
    mock_reg_install_location: Option<&str>,
    mock_program_files: &Path,
    runas_record: &Path,
    user_launch_record: &Path,
) -> String {
    let cancel_flag = if simulate_uac_cancel { "1" } else { "0" };
    let reg_val = mock_reg_install_location.unwrap_or("").replace('\'', "''");
    let has_reg = if mock_reg_install_location.is_some() {
        "1"
    } else {
        "0"
    };
    let pf_escaped = mock_program_files.to_string_lossy().replace('\'', "''");
    let runas_escaped = runas_record.to_string_lossy().replace('\'', "''");
    let launch_escaped = user_launch_record.to_string_lossy().replace('\'', "''");

    format!(
        r#"$env:ProgramFiles = '{pf_escaped}'
function Get-ItemProperty {{
    param([string]$LiteralPath, [string]$Name, $ErrorAction)
    if ('{has_reg}' -eq '1') {{
        return [pscustomobject]@{{ InstallLocation = '{reg_val}' }}
    }}
    return $null
}}
function Invoke-NnDeskElevatedSetup {{
    param([string]$FilePath, [string]$Arguments)
    Set-Content -LiteralPath '{runas_escaped}' -Value "RunAs|$FilePath" -Encoding UTF8
    if ('{cancel_flag}' -eq '1') {{
        # 忠实模拟真实 PS 5.1 `[System.Diagnostics.Process]::Start($psi)` 抛出的 MethodInvocationException -> Win32Exception(1223) 异常链。
        $inner = New-Object System.ComponentModel.Win32Exception(1223, 'The operation was canceled by the user')
        throw (New-Object System.Management.Automation.MethodInvocationException('Exception calling "Start" with "1" argument(s)', $inner))
    }}
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $FilePath
    $psi.Arguments = $Arguments
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $p = [System.Diagnostics.Process]::Start($psi)
    $p.WaitForExit()
    $code = $p.ExitCode
    $p.Dispose()
    return $code
}}
function Start-Process {{
    param([string]$FilePath, [string]$Verb, [string]$WorkingDirectory, [string[]]$ArgumentList, [switch]$Wait, [switch]$PassThru)
    Set-Content -LiteralPath '{launch_escaped}' -Value "$Verb|$FilePath" -Encoding UTF8
}}
{production_script}"#
    )
}

/// 验证真机 PowerShell 5.1 中 4 级重启优先级均以普通用户令牌命中且清理历史失败标记。
#[cfg(windows)]
#[test]
fn windows_powershell_relaunch_honors_all_four_priority_levels_as_medium_user() {
    use nndesk_infrastructure::updater::spawn_windows_powershell_apply_script;

    let temp = tempfile::tempdir().expect("tempdir");
    let pid = exited_windows_pid();

    // 准备 4 个层级的目录与可执行文件占位符。
    let p1_dir = temp.path().join("p1_install_dir");
    let p2_dir = temp.path().join("p2_hklm_reg_dir");
    let p3_pf_root = temp.path().join("p3_program_files");
    let p3_dir = p3_pf_root.join("nnDesk");
    let p4_dir = temp.path().join("p4_legacy_fallback");
    for dir in [&p1_dir, &p2_dir, &p3_dir, &p4_dir] {
        fs::create_dir_all(dir).unwrap();
    }

    let p1_exe = p1_dir.join("nnDesk.exe");
    let p2_exe = p2_dir.join("nnDesk.exe");
    let p3_exe = p3_dir.join("nnDesk.exe");
    let p4_exe = p4_dir.join("nnDesk.exe");
    for exe in [&p1_exe, &p2_exe, &p3_exe, &p4_exe] {
        fs::write(exe, b"MZ").unwrap();
    }

    // 依次测试第 1、2、3、4 级命中：每次移除前序优先级文件/目录，验证精确落入下一优先级且无 RunAs 动词。
    for (case_idx, target_dir, reg_dir, expected_exe) in [
        (
            1,
            Some(p1_dir.as_path()),
            Some(format!("\"{}\\\"", p2_dir.display())),
            &p1_exe,
        ),
        (
            2,
            None,
            Some(format!("\"{}\\\"", p2_dir.display())),
            &p2_exe,
        ),
        (3, None, None, &p3_exe),
        (4, None, None, &p4_exe),
    ] {
        if case_idx == 4 {
            fs::remove_file(&p3_exe).unwrap();
        }
        let updates_root = temp.path().join(format!("updates-{case_idx}"));
        let staging_dir = updates_root.join("staging");
        fs::create_dir_all(&staging_dir).unwrap();
        let fake_setup = staging_dir.join("ok-setup.cmd");
        fs::write(&fake_setup, "@echo off\r\nexit /b 0\r\n").unwrap();
        let install_log = updates_root.join("last-install.log");
        // 预置陈旧错误文件，验证升级成功后也会一并清理。
        fs::write(updates_root.join(LAST_UPDATE_ERROR_FILE_NAME), "old error").unwrap();

        let runas_rec = temp.path().join(format!("runas-{case_idx}.txt"));
        let launch_rec = temp.path().join(format!("launch-{case_idx}.txt"));
        let prod_script = render_windows_installer_script(
            pid,
            &fake_setup,
            &staging_dir,
            &p4_exe,
            target_dir,
            Some(&install_log),
        );
        let harness = build_isolated_ps_harness(
            &prod_script,
            false,
            reg_dir.as_deref(),
            &p3_pf_root,
            &runas_rec,
            &launch_rec,
        );

        let mut child = spawn_windows_powershell_apply_script(&updates_root, pid, &harness)
            .expect("spawn powershell");
        assert!(child.wait().expect("wait ps").success());

        let runas_line = fs::read_to_string(&runas_rec).expect("runas recorded");
        assert!(
            runas_line
                .trim_start_matches('\u{feff}')
                .starts_with("RunAs|"),
            "case {case_idx}: installer must run with -Verb RunAs"
        );
        let launched_line = fs::read_to_string(&launch_rec).expect("relaunch recorded");
        assert_eq!(
            launched_line.trim_start_matches('\u{feff}').trim(),
            format!("|{}", expected_exe.display()),
            "case {case_idx}: relaunch must have empty Verb (normal user) and hit priority {case_idx}"
        );
        assert_eq!(
            take_last_update_failure_notice(&updates_root),
            None,
            "case {case_idx}: successful upgrade must clean stale last-update-error.txt"
        );
    }
}

/// 验证 UAC 取消（1223）与安装器非零中止均写出一次性失败回显并恢复旧版客户端。
#[cfg(windows)]
#[test]
fn windows_powershell_records_failure_notice_and_relaunches_fallback_on_uac_cancel_or_abort() {
    use nndesk_infrastructure::updater::spawn_windows_powershell_apply_script;

    let temp = tempfile::tempdir().expect("tempdir");
    let pid = exited_windows_pid();
    let mock_pf = temp.path().join("empty_pf");
    fs::create_dir_all(&mock_pf).unwrap();
    let fallback_exe = temp.path().join("old-nnDesk.exe");
    fs::write(&fallback_exe, b"MZ-old").unwrap();

    // 场景 A：用户在 UAC 弹窗点击“否”（抛出 Win32Exception 1223）。
    {
        let updates_root = temp.path().join("updates-uac-cancel");
        let staging_dir = updates_root.join("staging");
        fs::create_dir_all(&staging_dir).unwrap();
        let fake_setup = staging_dir.join("never-runs.cmd");
        fs::write(&fake_setup, "@echo off\r\nexit /b 0\r\n").unwrap();
        let install_log = updates_root.join("last-install.log");

        let runas_rec = temp.path().join("runas-cancel.txt");
        let launch_rec = temp.path().join("launch-cancel.txt");
        let prod_script = render_windows_installer_script(
            pid,
            &fake_setup,
            &staging_dir,
            &fallback_exe,
            None,
            Some(&install_log),
        );
        let harness =
            build_isolated_ps_harness(&prod_script, true, None, &mock_pf, &runas_rec, &launch_rec);

        let mut child = spawn_windows_powershell_apply_script(&updates_root, pid, &harness)
            .expect("spawn powershell");
        assert!(child.wait().expect("wait ps").success());

        let launched = fs::read_to_string(&launch_rec).expect("fallback launched");
        assert_eq!(
            launched.trim_start_matches('\u{feff}').trim(),
            format!("|{}", fallback_exe.display()),
            "UAC 取消后必须以普通用户态恢复拉起 fallbackExe"
        );
        let notice =
            take_last_update_failure_notice(&updates_root).expect("UAC 取消必须写出错误提示");
        assert!(
            notice.contains("UAC") && notice.contains("1223"),
            "notice={notice}"
        );
        assert_eq!(take_last_update_failure_notice(&updates_root), None);
        assert!(!staging_dir.exists());
    }

    // 场景 B：安装器已写出半截 last-install.log 后以非零退出码（2）中止。
    {
        let updates_root = temp.path().join("updates-inno-abort");
        let staging_dir = updates_root.join("staging");
        fs::create_dir_all(&staging_dir).unwrap();
        let install_log = updates_root.join("last-install.log");
        let fake_setup = staging_dir.join("abort-setup.cmd");
        fs::write(
            &fake_setup,
            format!(
                "@echo off\r\necho EAbort > \"{}\"\r\nexit /b 2\r\n",
                install_log.display()
            ),
        )
        .unwrap();

        let runas_rec = temp.path().join("runas-abort.txt");
        let launch_rec = temp.path().join("launch-abort.txt");
        let prod_script = render_windows_installer_script(
            pid,
            &fake_setup,
            &staging_dir,
            &fallback_exe,
            None,
            Some(&install_log),
        );
        let harness =
            build_isolated_ps_harness(&prod_script, false, None, &mock_pf, &runas_rec, &launch_rec);

        let mut child = spawn_windows_powershell_apply_script(&updates_root, pid, &harness)
            .expect("spawn powershell");
        assert!(child.wait().expect("wait ps").success());

        let launched = fs::read_to_string(&launch_rec).expect("fallback launched");
        assert_eq!(
            launched.trim_start_matches('\u{feff}').trim(),
            format!("|{}", fallback_exe.display())
        );
        // Inno 产出的原始日志必须被保留不被覆盖，且同目录写出 last-update-error.txt。
        let kept_log = fs::read_to_string(&install_log).expect("inno log preserved");
        assert!(kept_log.contains("EAbort"));
        let notice =
            take_last_update_failure_notice(&updates_root).expect("非零退出码必须写出错误提示");
        assert!(notice.contains('2'), "notice={notice}");
        assert_eq!(take_last_update_failure_notice(&updates_root), None);
    }
}

/// 验证含 Unicode 智能弯引号（`‘`/`’`）、ASCII 单引号、`$`、空格与中文的路径在真实 PS 5.1 中零解析错误并完整执行，
/// 同时验证 `Process::Start` 真实异常链可直接提取 `Win32Exception` 而不被 PS 5.1 吞掉。
#[cfg(windows)]
#[test]
fn windows_powershell_handles_smart_quotes_special_chars_and_real_win32_exception_chain() {
    use nndesk_infrastructure::updater::spawn_windows_powershell_apply_script;

    let temp = tempfile::tempdir().expect("tempdir");
    let pid = exited_windows_pid();
    let tricky_root = temp.path().join("O’Brien ‘测试’ $1 (nnDesk)'s");
    let updates_root = tricky_root.join("updates");
    let staging_dir = updates_root.join("staging");
    let install_dir = tricky_root.join("Program Files").join("nnDesk");
    fs::create_dir_all(&staging_dir).unwrap();
    fs::create_dir_all(&install_dir).unwrap();

    let installed_exe = install_dir.join("nnDesk.exe");
    fs::write(&installed_exe, b"MZ-new").unwrap();
    let fake_setup = staging_dir.join("ok-setup.cmd");
    fs::write(&fake_setup, "@echo off\r\nexit /b 0\r\n").unwrap();
    let install_log = updates_root.join("last-install.log");

    let runas_rec = temp.path().join("tricky-runas.txt");
    let launch_rec = temp.path().join("tricky-launch.txt");
    let mock_pf = temp.path().join("tricky-pf");
    fs::create_dir_all(&mock_pf).unwrap();

    let prod_script = render_windows_installer_script(
        pid,
        &fake_setup,
        &staging_dir,
        &installed_exe,
        Some(&install_dir),
        Some(&install_log),
    );
    let harness =
        build_isolated_ps_harness(&prod_script, false, None, &mock_pf, &runas_rec, &launch_rec);
    let mut child = spawn_windows_powershell_apply_script(&updates_root, pid, &harness)
        .expect("spawn powershell");
    assert!(
        child.wait().expect("wait ps").success(),
        "含智能弯引号/单引号/$ 的路径在真实 PS 5.1 中必须成功执行无解析崩溃"
    );
    let launched = fs::read_to_string(&launch_rec).expect("launch recorded");
    assert_eq!(
        launched.trim_start_matches('\u{feff}').trim(),
        format!("|{}", installed_exe.display())
    );

    // 真实调用生产脚本内置 `Invoke-NnDeskElevatedSetup` 指向不存在的可执行文件，验证真实 PS 5.1
    // `[System.Diagnostics.Process]::Start($psi)` 保留 `Win32Exception(ERROR_FILE_NOT_FOUND = 2)` 而非退化为 1。
    let err_updates = temp.path().join("real-win32ex-updates");
    let err_staging = err_updates.join("staging");
    fs::create_dir_all(&err_staging).unwrap();
    let missing_setup = err_staging.join("definitely-missing-nndesk-setup.exe");
    let err_log = err_updates.join("last-install.log");
    let real_script = render_windows_installer_script(
        pid,
        &missing_setup,
        &err_staging,
        &installed_exe,
        None,
        Some(&err_log),
    );
    let launch_rec2 = temp.path().join("real-win32ex-launch.txt");
    let launch_rec2_esc = launch_rec2.to_string_lossy().replace('\'', "''");
    let only_stub_relaunch = format!(
        "function Start-Process {{ param([string]$FilePath, [string]$Verb, [string]$WorkingDirectory) Set-Content -LiteralPath '{launch_rec2_esc}' -Value \"$Verb|$FilePath\" -Encoding UTF8 }}\n{real_script}"
    );
    let mut child2 = spawn_windows_powershell_apply_script(&err_updates, pid, &only_stub_relaunch)
        .expect("spawn powershell for real win32ex");
    assert!(child2.wait().expect("wait ps 2").success());
    let notice = take_last_update_failure_notice(&err_updates)
        .expect("真实 Process::Start 失败必须写出 last-update-error.txt");
    assert!(
        notice.contains("退出码 2"),
        "真实 PS 5.1 必须沿 InnerException 链提取到 Win32Exception NativeErrorCode=2，实际：{notice}"
    );
}
