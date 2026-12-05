# @author kongweiguang

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Version,
    [Parameter(Mandatory = $true)]
    [string]$OutputDirectory,
    [string]$Target = 'x86_64-pc-windows-msvc',
    [string]$IsccPath = '',
    [switch]$SmokeBuild
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# 校验目录路径不是磁盘根目录，避免清空暂存目录时发生破坏性误删。
function Resolve-SafeDirectory {
    param([string]$Path)

    $resolved = [IO.Path]::GetFullPath($Path)
    if ([string]::IsNullOrWhiteSpace($resolved) -or [IO.Path]::GetPathRoot($resolved) -eq $resolved) {
        throw "Unsafe directory path: $resolved"
    }
    return $resolved
}

# 按显式参数 -> PATH -> Inno Setup 6 标准安装路径顺序定位 ISCC.exe。
function Resolve-IsccExecutable {
    param([string]$ExplicitPath)

    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        $candidate = [IO.Path]::GetFullPath($ExplicitPath)
        if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) {
            throw "ISCC.exe does not exist at explicit path: $candidate"
        }
        return $candidate
    }

    $command = Get-Command ISCC.exe -ErrorAction SilentlyContinue
    if ($null -ne $command) {
        return $command.Source
    }

    $candidates = @(
        'C:\Program Files (x86)\Inno Setup 6\ISCC.exe',
        'C:\Program Files\Inno Setup 6\ISCC.exe'
    )
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            return $candidate
        }
    }

    throw 'Inno Setup 6 compiler (ISCC.exe) was not found; install innosetup or pass -IsccPath'
}

if ($Version -notmatch '^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?$') {
    throw "Version must be exact SemVer: $Version"
}

$repository = Resolve-SafeDirectory (Join-Path $PSScriptRoot '..')
$output = Resolve-SafeDirectory $OutputDirectory
$stage = Resolve-SafeDirectory (Join-Path $output 'windows-inno-stage')
$iscc = Resolve-IsccExecutable $IsccPath

$releaseDir = Join-Path $repository "target\$Target\release"
if (-not (Test-Path -LiteralPath (Join-Path $releaseDir 'nndesk-desktop.exe') -PathType Leaf)) {
    $fallbackDir = Join-Path $repository 'target\release'
    if (Test-Path -LiteralPath (Join-Path $fallbackDir 'nndesk-desktop.exe') -PathType Leaf) {
        $releaseDir = $fallbackDir
    }
}

$desktopBin = Join-Path $releaseDir 'nndesk-desktop.exe'
$hostBin = Join-Path $releaseDir 'nndesk-host.exe'
$iconFile = Join-Path $repository 'resources\icons\nndesk.ico'
$licenseFile = Join-Path $repository 'LICENSE'
$readmeFile = Join-Path $repository 'README.md'
$issScript = Join-Path $repository 'resources\windows\nndesk.iss'

foreach ($required in @($desktopBin, $hostBin, $iconFile, $licenseFile, $readmeFile, $issScript)) {
    if (-not (Test-Path -LiteralPath $required -PathType Leaf)) {
        throw "Required packaging input is missing: $required"
    }
}

if (Test-Path -LiteralPath $stage) {
    Remove-Item -LiteralPath $stage -Recurse -Force
}
New-Item -ItemType Directory -Path $stage, $output -Force | Out-Null

Copy-Item -LiteralPath $desktopBin -Destination (Join-Path $stage 'nnDesk.exe') -Force
Copy-Item -LiteralPath $hostBin -Destination (Join-Path $stage 'nndesk-host.exe') -Force
Copy-Item -LiteralPath $licenseFile -Destination (Join-Path $stage 'LICENSE.txt') -Force
Copy-Item -LiteralPath $readmeFile -Destination (Join-Path $stage 'README.md') -Force
Copy-Item -LiteralPath $iconFile -Destination (Join-Path $stage 'nndesk.ico') -Force

# PE 文件版本号必须是纯数字，SemVer prerelease 后缀仅用于展示版本号。
$fileVersion = $Version.Split('-')[0]
$arguments = @(
    "/DMyAppVersion=$Version"
    "/DMyAppFileVersion=$fileVersion"
    "/DSourceDir=$stage"
    "/DOutputDir=$output"
)
if ($SmokeBuild) {
    $arguments += '/DSmokeBuild'
}
$arguments += $issScript

& $iscc @arguments
if ($LASTEXITCODE -ne 0) {
    throw "ISCC failed with exit code $LASTEXITCODE"
}

$installerPath = Join-Path $output "nnDesk-v$Version-windows-x86_64-setup.exe"
if (-not (Test-Path -LiteralPath $installerPath -PathType Leaf)) {
    throw "Expected Windows installer was not produced: $installerPath"
}

Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
Write-Host "Windows Inno Setup installer created: $installerPath"
