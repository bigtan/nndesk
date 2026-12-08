# @author kongweiguang

<#
.SYNOPSIS
    NNDesk Windows 管理员安装程序冒烟测试（静默安装 -> HKLM 校验 -> 覆盖重装 -> 干净卸载）。
.DESCRIPTION
    验证系统级管理员安装器（PrivilegesRequired=admin）在含空格目录下的静默安装、HKLM 卸载注册表写入、
    可执行版本输出、静默覆盖重装与干净卸载闭环。默认传入 /SKIPDRIVERSETUP 避免冒烟过程污染宿主机 PnP 驱动库，
    需要连带实测驱动安装时可显式传入 -RunDriverSetup。
#>

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Installer,
    [Parameter(Mandatory = $true)]
    [string]$ExpectedVersion,
    [switch]$RunDriverSetup,
    [switch]$RunHostServiceSetup
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# 校验当前 PowerShell 进程是否具备 Windows 管理员权限（静默执行 PrivilegesRequired=admin 安装器所必需）。
function Test-IsAdministrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

# 在隐藏窗口下同步执行子进程并校验退出码为 0。
function Invoke-HiddenProcess {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [Parameter(Mandatory = $true)][string[]]$ArgumentList
    )
    $process = Start-Process -FilePath $FilePath -ArgumentList $ArgumentList `
        -Wait -PassThru -WindowStyle Hidden
    if ($process.ExitCode -ne 0) {
        throw "Process failed with exit code $($process.ExitCode): $FilePath"
    }
}

if (-not (Test-IsAdministrator)) {
    throw 'smoke-windows-installer.ps1 must run in an elevated Administrator shell because nndesk.iss uses PrivilegesRequired=admin'
}

$installerPath = [IO.Path]::GetFullPath($Installer)
if (-not (Test-Path -LiteralPath $installerPath -PathType Leaf)) {
    throw "Installer does not exist: $installerPath"
}
if ($ExpectedVersion -notmatch '^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$') {
    throw 'ExpectedVersion must be exact SemVer'
}

$machineUninstallKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{8374C7FE-C4BB-44CF-B535-1F795EB4A7BE}_is1'
$legacyUserUninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\{8374C7FE-C4BB-44CF-B535-1F795EB4A7BE}_is1'

if (Test-Path -LiteralPath $machineUninstallKey) {
    throw "Refusing to run destructive installer smoke while an existing nnDesk machine installation is registered at $machineUninstallKey"
}

$root = Join-Path ([IO.Path]::GetTempPath()) ("nndesk-installer-smoke-" + [guid]::NewGuid().ToString('N'))
# 刻意使用含空格的安装目录名，确保 Inno /DIR 参数转义在含空格系统目录下可靠生效。
$installDir = Join-Path $root 'install dir'

try {
    New-Item -ItemType Directory -Path $root | Out-Null
    $installArguments = @(
        '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/SP-', '/CLOSEAPPLICATIONS',
        "/DIR=""$installDir"""
    )
    if (-not $RunDriverSetup) {
        $installArguments += '/SKIPDRIVERSETUP'
    }
    if (-not $RunHostServiceSetup) {
        $installArguments += '/SKIPHOSTSERVICE'
    }

    Invoke-HiddenProcess -FilePath $installerPath -ArgumentList $installArguments

    $executable = Join-Path $installDir 'nnDesk.exe'
    foreach ($relative in @('nnDesk.exe', 'nndesk-host.exe', 'LICENSE.txt', 'README.md', 'unins000.exe')) {
        $path = Join-Path $installDir $relative
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "Installed payload is missing: $relative"
        }
    }

    if (-not (Test-Path -LiteralPath $machineUninstallKey)) {
        throw "Expected HKLM Inno uninstall registry key is missing: $machineUninstallKey"
    }
    if (Test-Path -LiteralPath $legacyUserUninstallKey) {
        throw "Admin installer unexpectedly left legacy HKCU uninstall registry key behind: $legacyUserUninstallKey"
    }

    $regProps = Get-ItemProperty -LiteralPath $machineUninstallKey
    $registeredDir = ([string]$regProps.InstallLocation).TrimEnd('\')
    if ($registeredDir -ne $installDir.TrimEnd('\')) {
        throw "Registered HKLM InstallLocation mismatch: actual='$registeredDir', expected='$installDir'"
    }
    if ([string]$regProps.DisplayVersion -ne $ExpectedVersion) {
        throw "Registered HKLM DisplayVersion mismatch: actual='$($regProps.DisplayVersion)', expected='$ExpectedVersion'"
    }

    $versionFile = Join-Path $root 'version.txt'
    $versionProcess = Start-Process -FilePath $executable -ArgumentList '--version' `
        -RedirectStandardOutput $versionFile -Wait -PassThru -WindowStyle Hidden
    $versionOutput = if (Test-Path -LiteralPath $versionFile) {
        Get-Content -LiteralPath $versionFile -Raw
    }
    else {
        ''
    }
    if ($versionProcess.ExitCode -ne 0 -or $versionOutput.Trim() -ne "nnDesk $ExpectedVersion") {
        throw "Installed version mismatch: exit=$($versionProcess.ExitCode), output='$versionOutput'"
    }

    # 验证同一安装包支持管理员静默覆盖重装（模拟应用内提权无缝升级事务）。
    Invoke-HiddenProcess -FilePath $installerPath -ArgumentList $installArguments
    foreach ($relative in @('nnDesk.exe', 'nndesk-host.exe', 'LICENSE.txt', 'README.md')) {
        $path = Join-Path $installDir $relative
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "Reinstall removed the payload: $relative"
        }
    }
    if (-not (Test-Path -LiteralPath $machineUninstallKey)) {
        throw "Reinstall removed HKLM uninstall registry key: $machineUninstallKey"
    }

    $uninstaller = Join-Path $installDir 'unins000.exe'
    $uninstallArgs = @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART')
    if (-not $RunDriverSetup) {
        $uninstallArgs += '/SKIPDRIVERSETUP'
    }
    if (-not $RunHostServiceSetup) {
        $uninstallArgs += '/SKIPHOSTSERVICE'
    }
    Invoke-HiddenProcess -FilePath $uninstaller -ArgumentList $uninstallArgs

    foreach ($relative in @('nnDesk.exe', 'nndesk-host.exe', 'LICENSE.txt', 'README.md', 'drivers')) {
        if (Test-Path -LiteralPath (Join-Path $installDir $relative)) {
            throw "Uninstall left the payload behind: $relative"
        }
    }
    if (Test-Path -LiteralPath $machineUninstallKey) {
        throw "Uninstall left HKLM registry key behind: $machineUninstallKey"
    }
}
finally {
    $resolvedTemp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
    $resolvedRoot = [IO.Path]::GetFullPath($root)
    if ($resolvedRoot.StartsWith($resolvedTemp, [StringComparison]::OrdinalIgnoreCase) -and
        (Split-Path -Leaf $resolvedRoot).StartsWith('nndesk-installer-smoke-', [StringComparison]::Ordinal)) {
        Remove-Item -LiteralPath $resolvedRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Write-Host 'Windows admin installer HKLM install/reinstall/uninstall smoke passed.'
