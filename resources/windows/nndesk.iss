; @author kongweiguang
; NNDesk Windows x64 per-user installer (Inno Setup 6).
; Installs to %LOCALAPPDATA%\Programs\nnDesk without requiring UAC elevation so in-app
; silent upgrades work seamlessly. Keeps nndesk-host.exe alongside nnDesk.exe and
; hot-stashes locked host binaries into .stale\ to avoid blocking upgrades.

#ifndef MyAppVersion
  #error MyAppVersion must be provided by ISCC
#endif
#ifndef SourceDir
  #error SourceDir must be provided by ISCC
#endif
#ifndef OutputDir
  #error OutputDir must be provided by ISCC
#endif
#ifndef MyAppFileVersion
  #define MyAppFileVersion MyAppVersion
#endif
#ifndef MyAppId
  #define MyAppId "{{8374C7FE-C4BB-44CF-B535-1F795EB4A7BE}"
#endif

#define MyAppName "nnDesk"
#define MyAppPublisher "kongweiguang"
#define MyAppExeName "nnDesk.exe"
#define MyHostExeName "nndesk-host.exe"

[Setup]
AppId={#MyAppId}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL=https://github.com/kongweiguang/nndesk
AppSupportURL=https://github.com/kongweiguang/nndesk/issues
AppUpdatesURL=https://github.com/kongweiguang/nndesk/releases
DefaultDirName={localappdata}\Programs\nnDesk
DefaultGroupName=nnDesk
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename=nnDesk-v{#MyAppVersion}-windows-x86_64-setup
SetupIconFile={#SourceDir}\nndesk.ico
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no
AppMutex=Local\nnDesk_PerUser_Running_Mutex
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName}
VersionInfoVersion={#MyAppFileVersion}
VersionInfoCompany={#MyAppPublisher}
VersionInfoDescription=nnDesk Remote Desktop Setup
VersionInfoProductName={#MyAppName}
VersionInfoProductVersion={#MyAppFileVersion}
LicenseFile={#SourceDir}\LICENSE.txt

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceDir}\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\{#MyHostExeName}"; DestDir: "{app}"; Flags: ignoreversion; Check: PrepareHostBinaryForInstall
Source: "{#SourceDir}\LICENSE.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
#ifndef SmokeBuild
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon
#endif

[UninstallDelete]
Type: filesandordirs; Name: "{app}\.stale"
Type: files; Name: "{app}\{#MyAppExeName}.old"
Type: files; Name: "{app}\{#MyHostExeName}.old"

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#MyAppName}}"; Flags: nowait postinstall skipifsilent

[Code]
// 若目标 nndesk-host.exe 正被后台无头服务进程占用而无法直接覆盖，利用 Windows 允许同卷重命名
// 正在运行二进制的特性，将其移入 {app}\.stale\*.old，确保新版无阻碍落盘，由主程序下次启动回收。
// 若极端高权限锁死导致重命名也失败，则记录日志并跳过覆盖，避免阻断主客户端 nnDesk.exe 升级。
function PrepareHostBinaryForInstall(): Boolean;
var
  TargetPath: String;
  StaleDir: String;
  Stamp: String;
  StalePath: String;
  Attempt: Integer;
begin
  Result := True;
  TargetPath := ExpandConstant('{app}\{#MyHostExeName}');
  if not FileExists(TargetPath) then
    Exit;
  if DeleteFile(TargetPath) then
    Exit;

  StaleDir := ExpandConstant('{app}\.stale');
  ForceDirectories(StaleDir);
  Stamp := GetDateTimeString('yyyymmddhhnnss', '', '');
  for Attempt := 0 to 15 do
  begin
    StalePath := StaleDir + '\nndesk-host-' + Stamp + '-' + IntToStr(Attempt) + '.exe.old';
    if not FileExists(StalePath) then
      Break;
  end;

  if RenameFile(TargetPath, StalePath) then
    Exit;

  Log('nndesk-host.exe is locked and cannot be stashed; preserving running host binary while upgrading nnDesk.exe');
  Result := False;
end;

// 卸载时同步清理用户开启的登录自启注册表项，防止卸载后留下无效启动项。
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
  begin
    RegDeleteValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', 'NNDesk');
  end;
end;
