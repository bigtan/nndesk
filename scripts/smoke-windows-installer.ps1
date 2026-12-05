# @author kongweiguang

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Installer,
    [Parameter(Mandatory = $true)]
    [string]$ExpectedVersion
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$installerPath = [IO.Path]::GetFullPath($Installer)
if (-not (Test-Path -LiteralPath $installerPath -PathType Leaf)) {
    throw "Installer does not exist: $installerPath"
}
if ($ExpectedVersion -notmatch '^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$') {
    throw 'ExpectedVersion must be exact SemVer'
}

$uninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\{8374C7FE-C4BB-44CF-B535-1F795EB4A7BE}_is1'
$hadPreexistingInstall = Test-Path -LiteralPath $uninstallKey
if ($hadPreexistingInstall) {
    throw "Refusing to run destructive installer smoke while an existing nnDesk per-user installation is registered at $uninstallKey"
}

$root = Join-Path ([IO.Path]::GetTempPath()) ("nndesk-installer-smoke-" + [guid]::NewGuid().ToString('N'))
# 刻意使用含空格的安装目录名，确保 Inno /DIR 参数转义在含空格用户目录下可靠生效。
$installDir = Join-Path $root 'install dir'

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

try {
    New-Item -ItemType Directory -Path $root | Out-Null
    $installArguments = @(
        '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/SP-', '/CLOSEAPPLICATIONS',
        "/DIR=""$installDir"""
    )
    Invoke-HiddenProcess -FilePath $installerPath -ArgumentList $installArguments

    $executable = Join-Path $installDir 'nnDesk.exe'
    foreach ($relative in @('nnDesk.exe', 'nndesk-host.exe', 'LICENSE.txt', 'README.md', 'unins000.exe')) {
        $path = Join-Path $installDir $relative
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "Installed payload is missing: $relative"
        }
    }

    if (-not (Test-Path -LiteralPath $uninstallKey)) {
        throw "Expected Inno uninstall registry key is missing: $uninstallKey"
    }
    $regProps = Get-ItemProperty -LiteralPath $uninstallKey
    $registeredDir = ([string]$regProps.InstallLocation).TrimEnd('\')
    if ($registeredDir -ne $installDir.TrimEnd('\')) {
        throw "Registered InstallLocation mismatch: actual='$registeredDir', expected='$installDir'"
    }
    if ([string]$regProps.DisplayVersion -ne $ExpectedVersion) {
        throw "Registered DisplayVersion mismatch: actual='$($regProps.DisplayVersion)', expected='$ExpectedVersion'"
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

    # 验证同一安装包支持静默覆盖重装（模拟应用内无缝升级事务）。
    Invoke-HiddenProcess -FilePath $installerPath -ArgumentList $installArguments
    foreach ($relative in @('nnDesk.exe', 'nndesk-host.exe', 'LICENSE.txt', 'README.md')) {
        $path = Join-Path $installDir $relative
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "Reinstall removed the payload: $relative"
        }
    }

    $uninstaller = Join-Path $installDir 'unins000.exe'
    Invoke-HiddenProcess -FilePath $uninstaller -ArgumentList @(
        '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART'
    )
    foreach ($relative in @('nnDesk.exe', 'nndesk-host.exe', 'LICENSE.txt', 'README.md')) {
        if (Test-Path -LiteralPath (Join-Path $installDir $relative)) {
            throw "Uninstall left the payload behind: $relative"
        }
    }
    if (Test-Path -LiteralPath $uninstallKey) {
        throw "Uninstall left registry key behind: $uninstallKey"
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

Write-Host 'Windows installer install/reinstall/uninstall smoke passed.'
