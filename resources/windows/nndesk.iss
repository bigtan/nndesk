; @author kongweiguang
; NNDesk Windows x64 系统级管理员安装脚本（Inno Setup 6）。
; - 统一以 PrivilegesRequired=admin 安装至 {autopf}\nnDesk（C:\Program Files\nnDesk）并写入 HKLM；
; - 通过 AppMutex=Global\nnDesk_Running_Mutex 实现跨会话与 UAC 提权态运行实例感知；
; - 支持内置虚拟显示器驱动（MttVDD）组件及本机 Steam 官方 WHQL 虚拟声卡按需一键启用；
; - 自动平滑迁移并清理历史 HKCU 每用户安装、旧目录与旧自启项，升级前后优雅启停 NNDeskHostService；
; - 正常安装及静默升级（/RELAUNCH）均严格通过 runasoriginaluser 以普通用户权限启动 nnDesk.exe，避免 UIPI 破坏拖放。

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
#ifndef MyAppIdRaw
  #define MyAppIdRaw "{8374C7FE-C4BB-44CF-B535-1F795EB4A7BE}"
#endif
#ifndef MyAppId
  #define MyAppId "{" + MyAppIdRaw
#endif
#ifndef HasBundledVdd
  #if DirExists(SourceDir + "\drivers\vdd")
    #define HasBundledVdd
  #endif
#endif

#define MyAppName "nnDesk"
#define MyAppPublisher "kongweiguang"
#define MyAppExeName "nnDesk.exe"
#define MyHostExeName "nndesk-host.exe"
#define MyHostServiceName "NNDeskHostService"

[Setup]
AppId={#MyAppId}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL=https://github.com/kongweiguang/nndesk
AppSupportURL=https://github.com/kongweiguang/nndesk/issues
AppUpdatesURL=https://github.com/kongweiguang/nndesk/releases
DefaultDirName={autopf}\nnDesk
DefaultGroupName=nnDesk
DisableProgramGroupPage=yes
PrivilegesRequired=admin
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
AppMutex=Global\nnDesk_Running_Mutex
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

[Components]
Name: "main"; Description: "nnDesk Application & Host Service (Required)"; Types: full compact custom; Flags: fixed
#ifdef HasBundledVdd
Name: "vdd"; Description: "Virtual Display Driver (MttVDD, Recommended)"; Types: full
#endif
Name: "steam_audio"; Description: "Enable Steam WHQL Virtual Audio Driver (Virtual Microphone)"; Types: full; Check: HasSteamAudioDriverInf

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceDir}\{#MyAppExeName}"; DestDir: "{app}"; Components: main; Flags: ignoreversion
Source: "{#SourceDir}\{#MyHostExeName}"; DestDir: "{app}"; Components: main; Flags: ignoreversion; Check: PrepareHostBinaryForInstall
Source: "{#SourceDir}\LICENSE.txt"; DestDir: "{app}"; Components: main; Flags: ignoreversion
Source: "{#SourceDir}\README.md"; DestDir: "{app}"; Components: main; Flags: ignoreversion
#ifdef HasBundledVdd
Source: "{#SourceDir}\drivers\vdd\*"; DestDir: "{app}\drivers\vdd"; Components: vdd; Flags: ignoreversion recursesubdirs createallsubdirs
#endif

[Icons]
#ifndef SmokeBuild
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon
#endif

[UninstallDelete]
Type: filesandordirs; Name: "{app}\.stale"
Type: filesandordirs; Name: "{app}\drivers"
Type: files; Name: "{app}\{#MyAppExeName}.old"
Type: files; Name: "{app}\{#MyHostExeName}.old"

[Run]
#ifdef HasBundledVdd
Filename: "{app}\{#MyHostExeName}"; Parameters: "--setup-vdd"; Components: vdd; Check: ShouldRunVddSetup; StatusMsg: "Installing virtual display driver..."; Flags: runhidden waituntilterminated
#endif
Filename: "{app}\{#MyHostExeName}"; Parameters: "--setup-steam-audio"; Components: steam_audio; Check: ShouldRunSteamAudioSetup; StatusMsg: "Enabling Steam virtual audio driver..."; Flags: runhidden waituntilterminated
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#MyAppName}}"; Flags: nowait postinstall runasoriginaluser skipifsilent
Filename: "{app}\{#MyAppExeName}"; Flags: nowait postinstall runasoriginaluser skipifnotsilent; Check: HasRelaunchSwitch

[Code]
const
  SC_MANAGER_CONNECT = $0001;
  SERVICE_QUERY_STATUS = $0004;
  SERVICE_START = $0010;
  SERVICE_STOP = $0020;
  SERVICE_CONTROL_STOP = $00000001;
  SERVICE_STOPPED = $00000001;
  SERVICE_START_PENDING = $00000002;
  SERVICE_STOP_PENDING = $00000003;
  SERVICE_RUNNING = $00000004;

type
  TServiceStatus = record
    dwServiceType: DWORD;
    dwCurrentState: DWORD;
    dwControlsAccepted: DWORD;
    dwWin32ExitCode: DWORD;
    dwServiceSpecificExitCode: DWORD;
    dwCheckPoint: DWORD;
    dwWaitHint: DWORD;
  end;

var
  WasHostServiceRunning: Boolean;

function OpenSCManager(lpMachineName, lpDatabaseName: Longint; dwDesiredAccess: DWORD): THandle;
  external 'OpenSCManagerW@advapi32.dll stdcall';
function OpenService(hSCManager: THandle; lpServiceName: String; dwDesiredAccess: DWORD): THandle;
  external 'OpenServiceW@advapi32.dll stdcall';
function QueryServiceStatus(hService: THandle; var lpServiceStatus: TServiceStatus): Boolean;
  external 'QueryServiceStatus@advapi32.dll stdcall';
function ControlService(hService: THandle; dwControl: DWORD; var lpServiceStatus: TServiceStatus): Boolean;
  external 'ControlService@advapi32.dll stdcall';
function StartService(hService: THandle; dwNumServiceArgs: DWORD; lpServiceArgVectors: Longint): Boolean;
  external 'StartServiceW@advapi32.dll stdcall';
function CloseServiceHandle(hSCObject: THandle): Boolean;
  external 'CloseServiceHandle@advapi32.dll stdcall';

// 检查安装或卸载命令行是否显式携带指定开关（大小写不敏感）。
function HasCommandLineSwitch(const SwitchName: String): Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
  begin
    if CompareText(ParamStr(I), SwitchName) = 0 then
    begin
      Result := True;
      Exit;
    end;
  end;
end;

// 判断静默升级是否要求安装完毕后自动以原普通用户身份重启 nnDesk.exe（由更新器传入 /RELAUNCH）。
function HasRelaunchSwitch(): Boolean;
begin
  Result := HasCommandLineSwitch('/RELAUNCH');
end;

// 判断命令行是否传入 /SKIPDRIVERSETUP（供自动化冒烟测试跳过修改宿主机 PnP 驱动库）。
function ShouldSkipDriverSetup(): Boolean;
begin
  Result := HasCommandLineSwitch('/SKIPDRIVERSETUP');
end;

// 检测本机是否已存在 Steam 官方 WHQL 虚拟声卡驱动 INF 文件，决定是否显示并启用 steam_audio 组件。
function HasSteamAudioDriverInf(): Boolean;
var
  CommonFilesX86: String;
  CommonFiles: String;
begin
  CommonFilesX86 := GetEnv('CommonProgramFiles(x86)');
  if (CommonFilesX86 <> '') and
     FileExists(AddBackslash(CommonFilesX86) + 'Steam\drivers\Windows10\x64\SteamStreamingSpeakers.inf') then
  begin
    Result := True;
    Exit;
  end;

  CommonFiles := GetEnv('CommonProgramFiles');
  Result := (CommonFiles <> '') and
    FileExists(AddBackslash(CommonFiles) + 'Steam\drivers\Windows10\x64\SteamStreamingSpeakers.inf');
end;

#ifdef HasBundledVdd
// 校验安装目录内确实落地了至少一个虚拟屏驱动 .inf 文件且未跳过驱动安装，避免无载荷时误触发。
function ShouldRunVddSetup(): Boolean;
var
  FindRec: TFindRec;
begin
  Result := False;
  if ShouldSkipDriverSetup() then
    Exit;

  if FindFirst(ExpandConstant('{app}\drivers\vdd\*.inf'), FindRec) then
  begin
    try
      Result := True;
    finally
      FindClose(FindRec);
    end;
  end;
end;
#endif

// 校验满足 Steam WHQL 虚拟声卡激活条件且未跳过驱动安装。
function ShouldRunSteamAudioSetup(): Boolean;
begin
  Result := (not ShouldSkipDriverSetup()) and HasSteamAudioDriverInf();
end;

// 规范化目录路径用于比较（去引号与非根尾反斜杠），防止迁移清理误删当前目标安装目录。
function NormalizeDirForCompare(const RawDir: String): String;
begin
  Result := RemoveBackslashUnlessRoot(Trim(RemoveQuotes(RawDir)));
end;

// 若 NNDeskHostService 系统服务正在运行，则优雅发送停止信号并等待其落盘退出，避免文件占用锁死。
procedure StopHostServiceIfRunning(var WasRunning: Boolean);
var
  Scm: THandle;
  Svc: THandle;
  Status: TServiceStatus;
  Attempt: Integer;
begin
  WasRunning := False;
  Scm := OpenSCManager(0, 0, SC_MANAGER_CONNECT);
  if Scm = 0 then
    Exit;
  try
    Svc := OpenService(Scm, '{#MyHostServiceName}', SERVICE_QUERY_STATUS or SERVICE_STOP);
    if Svc = 0 then
      Exit;
    try
      if not QueryServiceStatus(Svc, Status) then
        Exit;
      if (Status.dwCurrentState = SERVICE_RUNNING) or
         (Status.dwCurrentState = SERVICE_START_PENDING) then
      begin
        WasRunning := True;
        Log('Stopping running {#MyHostServiceName} before install/uninstall...');
        ControlService(Svc, SERVICE_CONTROL_STOP, Status);
      end
      else if Status.dwCurrentState <> SERVICE_STOP_PENDING then
      begin
        Exit;
      end;

      for Attempt := 0 to 30 do
      begin
        if not QueryServiceStatus(Svc, Status) then
          Break;
        if Status.dwCurrentState = SERVICE_STOPPED then
          Break;
        Sleep(250);
      end;
    finally
      CloseServiceHandle(Svc);
    end;
  finally
    CloseServiceHandle(Scm);
  end;
end;

// 安装/升级完成后，若升级前 NNDeskHostService 处于运行态则自动恢复启动。
procedure StartHostServiceIfNeeded();
var
  Scm: THandle;
  Svc: THandle;
begin
  if not WasHostServiceRunning then
    Exit;
  WasHostServiceRunning := False;

  Scm := OpenSCManager(0, 0, SC_MANAGER_CONNECT);
  if Scm = 0 then
    Exit;
  try
    Svc := OpenService(Scm, '{#MyHostServiceName}', SERVICE_START);
    if Svc = 0 then
      Exit;
    try
      Log('Restarting {#MyHostServiceName} after upgrade...');
      StartService(Svc, 0, 0);
    finally
      CloseServiceHandle(Svc);
    end;
  finally
    CloseServiceHandle(Scm);
  end;
end;

// 若目标 nndesk-host.exe 仍被意外残留进程占用，利用同卷重命名移入 {app}\.stale\*.old 兜底，
// 防止极端锁文件阻断主客户端 nnDesk.exe 覆盖升级，残留由主程序下次启动自动回收。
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

// 判断旧版每用户安装目录是否为可安全整目录删除的独占子目录（绝不允许盘符根或用户共享目录）。
// 设计原因：若用户历史曾将旧版装在 D:\Tools 等非独占目录，DelTree 会误删无关文件；
// 仅当目录非盘符根且为默认 %LOCALAPPDATA%\Programs\nnDesk 或末级目录名为 nnDesk 时才允许整目录删除。
function IsSafeDedicatedLegacyDir(const DirPath, DefaultLegacyDir: String): Boolean;
var
  DriveRoot: String;
  LeafName: String;
begin
  Result := False;
  if (DirPath = '') or (Length(DirPath) <= 3) then
    Exit;
  DriveRoot := RemoveBackslashUnlessRoot(ExtractFileDrive(DirPath) + '\');
  if CompareText(DirPath, DriveRoot) = 0 then
    Exit;

  LeafName := ExtractFileName(DirPath);
  if (CompareText(DirPath, DefaultLegacyDir) = 0) or (CompareText(LeafName, 'nnDesk') = 0) then
    Result := True;
end;

// 对非独占自定义历史目录仅删除已知 NNDesk 产物文件并尝试删除空目录，避免伤及无关用户数据。
procedure CleanupKnownLegacyFilesInDir(const DirPath: String);
var
  StaleDir: String;
begin
  DeleteFile(DirPath + '\{#MyAppExeName}');
  DeleteFile(DirPath + '\{#MyHostExeName}');
  DeleteFile(DirPath + '\{#MyAppExeName}.old');
  DeleteFile(DirPath + '\{#MyHostExeName}.old');
  DeleteFile(DirPath + '\LICENSE.txt');
  DeleteFile(DirPath + '\README.md');
  DeleteFile(DirPath + '\unins000.exe');
  DeleteFile(DirPath + '\unins000.dat');
  StaleDir := DirPath + '\.stale';
  if DirExists(StaleDir) then
    DelTree(StaleDir, True, True, True);
  RemoveDir(DirPath);
end;

// 自动探测并平滑清理历史 HKCU 每用户安装（旧卸载项、%LOCALAPPDATA%\Programs\nnDesk 与旧登录自启项），
// 杜绝升级至系统级 Program Files 后出现双卸载项或双实例自启抢占。
procedure CleanupLegacyPerUserInstall();
var
  LegacyUninstallKey: String;
  CurrentAppDir: String;
  LegacyInstallDir: String;
  DefaultLegacyDir: String;
  UninsStr: String;
  UninsExe: String;
  RunVal: String;
  LegacyMenuDir: String;
  ResultCode: Integer;
  FoundLegacy: Boolean;
  MatchesLegacyRun: Boolean;
begin
  LegacyUninstallKey := 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{#MyAppIdRaw}_is1';
  CurrentAppDir := NormalizeDirForCompare(ExpandConstant('{app}'));
  DefaultLegacyDir := NormalizeDirForCompare(ExpandConstant('{localappdata}\Programs\nnDesk'));
  LegacyInstallDir := '';
  FoundLegacy := False;

  if RegKeyExists(HKEY_CURRENT_USER, LegacyUninstallKey) then
  begin
    FoundLegacy := True;
    if RegQueryStringValue(HKEY_CURRENT_USER, LegacyUninstallKey, 'InstallLocation', LegacyInstallDir) then
      LegacyInstallDir := NormalizeDirForCompare(LegacyInstallDir);

    if RegQueryStringValue(HKEY_CURRENT_USER, LegacyUninstallKey, 'UninstallString', UninsStr) then
    begin
      UninsExe := Trim(RemoveQuotes(UninsStr));
      if (UninsExe <> '') and FileExists(UninsExe) and
         (CompareText(NormalizeDirForCompare(ExtractFileDir(UninsExe)), CurrentAppDir) <> 0) then
      begin
        Log('Running legacy per-user uninstaller for smooth migration: ' + UninsExe);
        Exec(UninsExe, '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
      end;
    end;

    RegDeleteKeyIncludingSubkeys(HKEY_CURRENT_USER, LegacyUninstallKey);

    if (LegacyInstallDir <> '') and
       (CompareText(LegacyInstallDir, CurrentAppDir) <> 0) and
       DirExists(LegacyInstallDir) then
    begin
      if IsSafeDedicatedLegacyDir(LegacyInstallDir, DefaultLegacyDir) then
      begin
        Log('Removing leftover dedicated legacy per-user install directory: ' + LegacyInstallDir);
        DelTree(LegacyInstallDir, True, True, True);
      end
      else
      begin
        Log('Cleaning known NNDesk files in non-dedicated legacy directory: ' + LegacyInstallDir);
        CleanupKnownLegacyFilesInDir(LegacyInstallDir);
      end;
    end;
  end;

  // 若默认旧每用户独占目录仍残留可执行文件且不同于当前目标目录，一并彻底清理。
  if (DefaultLegacyDir <> '') and
     (CompareText(DefaultLegacyDir, CurrentAppDir) <> 0) and
     IsSafeDedicatedLegacyDir(DefaultLegacyDir, DefaultLegacyDir) and
     DirExists(DefaultLegacyDir) and
     (FileExists(DefaultLegacyDir + '\{#MyAppExeName}') or FileExists(DefaultLegacyDir + '\unins000.exe')) then
  begin
    FoundLegacy := True;
    Log('Removing default legacy per-user directory: ' + DefaultLegacyDir);
    DelTree(DefaultLegacyDir, True, True, True);
  end;

  // 仅清理未指向当前目标安装目录、且归属旧版每用户路径的登录自启项，保留已指向新版目录的合法自启。
  if RegQueryStringValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', 'NNDesk', RunVal) then
  begin
    if (CurrentAppDir = '') or (Pos(Uppercase(CurrentAppDir), Uppercase(RunVal)) = 0) then
    begin
      MatchesLegacyRun := FoundLegacy or
        ((DefaultLegacyDir <> '') and (Pos(Uppercase(DefaultLegacyDir), Uppercase(RunVal)) > 0)) or
        ((LegacyInstallDir <> '') and (Pos(Uppercase(LegacyInstallDir), Uppercase(RunVal)) > 0));
      if MatchesLegacyRun then
      begin
        Log('Cleaning legacy HKCU Run\NNDesk autostart entry');
        RegDeleteValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', 'NNDesk');
      end;
    end;
  end;

  if FoundLegacy then
  begin
    LegacyMenuDir := ExpandConstant('{userprograms}\nnDesk');
    if DirExists(LegacyMenuDir) then
      DelTree(LegacyMenuDir, True, True, True);
  end;
end;

// 安装主生命周期钩子：安装前停服并清理旧版每用户安装，安装完成后按需恢复宿主服务。
procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssInstall then
  begin
    StopHostServiceIfRunning(WasHostServiceRunning);
    CleanupLegacyPerUserInstall();
  end
  else if CurStep = ssPostInstall then
  begin
    StartHostServiceIfNeeded();
  end;
end;

// 卸载主生命周期钩子：卸载文件前先停止宿主服务、安全卸载由 NNDesk 托管的虚拟屏驱动，并清理登录自启项。
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DummyWasRunning: Boolean;
  HostExe: String;
  ResultCode: Integer;
begin
  if CurUninstallStep = usUninstall then
  begin
    StopHostServiceIfRunning(DummyWasRunning);

    HostExe := ExpandConstant('{app}\{#MyHostExeName}');
    if (not ShouldSkipDriverSetup()) and FileExists(HostExe) then
    begin
      Log('Invoking nndesk-host.exe --uninstall-vdd to clean managed virtual display driver...');
      Exec(HostExe, '--uninstall-vdd', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    end;

    RegDeleteValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', 'NNDesk');
    RegDeleteValue(HKEY_LOCAL_MACHINE, 'Software\Microsoft\Windows\CurrentVersion\Run', 'NNDesk');
  end;
end;
