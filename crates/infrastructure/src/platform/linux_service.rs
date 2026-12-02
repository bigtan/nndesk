//! Linux 开机自启（XDG Autostart `.desktop`）、`systemd --user` 单元生成与环境导入诊断，
//! 以及 X11/Wayland Portal 权限状态探针。
//!
//! 设计取舍：
//! - XDG `.desktop` 渲染与参数转义、`systemd --user` unit 渲染、图形环境变量导入诊断以及 X11/Wayland
//!   权限判定规则全部抽离为无 `cfg` 门控纯函数，可在 Windows 本地 100% 离线单测；
//! - Linux 桌面环境下 `systemd --user` 服务常因缺少 `WAYLAND_DISPLAY`/`DISPLAY`/`DBUS_SESSION_BUS_ADDRESS`
//!   导致采集或 Portal 失败，因此提供显式环境变量诊断与 `systemctl --user import-environment` 指导命令。
//!
//! @author kongweiguang

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use nndesk_application::{
    AppError,
    ports::system::{
        AutoStartPort, PermissionStatus, PlatformPermissionPort, PlatformPermissionState,
    },
};

use crate::{error::InfraError, storage::atomic::atomic_write_file};

/// XDG Autostart 桌面入口文件名（写入 `~/.config/autostart/nndesk.desktop`）。
pub const LINUX_AUTOSTART_DESKTOP_FILENAME: &str = "nndesk.desktop";

/// `systemd --user` 被控端用户服务单元文件名。
pub const LINUX_SYSTEMD_UNIT_FILENAME: &str = "nndesk-host.service";

/// 推荐执行的用户级 systemd 图形环境变量导入命令。
pub const LINUX_SYSTEMD_IMPORT_ENV_COMMAND: &str = "systemctl --user import-environment WAYLAND_DISPLAY DISPLAY DBUS_SESSION_BUS_ADDRESS XDG_CURRENT_DESKTOP XDG_SESSION_TYPE";

/// 计算 XDG Autostart `.desktop` 文件路径：优先遵循非空 `XDG_CONFIG_HOME`，否则回落 `~/.config/autostart/nndesk.desktop`。
pub fn xdg_autostart_desktop_path(xdg_config_home: Option<&Path>, home_dir: &Path) -> PathBuf {
    resolve_xdg_config_root(xdg_config_home, home_dir)
        .join("autostart")
        .join(LINUX_AUTOSTART_DESKTOP_FILENAME)
}

/// 计算 `systemd --user` 服务单元文件路径（`~/.config/systemd/user/nndesk-host.service`）。
pub fn systemd_user_unit_path(xdg_config_home: Option<&Path>, home_dir: &Path) -> PathBuf {
    resolve_xdg_config_root(xdg_config_home, home_dir)
        .join("systemd")
        .join("user")
        .join(LINUX_SYSTEMD_UNIT_FILENAME)
}

/// 按 XDG Base Directory 规范解析用户配置根目录。
fn resolve_xdg_config_root(xdg_config_home: Option<&Path>, home_dir: &Path) -> PathBuf {
    match xdg_config_home {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => home_dir.join(".config"),
    }
}

/// 按 FreeDesktop Desktop Entry 规范转义 `Exec=` 单个参数，防止空格、`%` 字段码与壳特殊字符注入。
pub fn escape_desktop_exec_arg(arg: &str) -> String {
    let pct_escaped = arg.replace('%', "%%");
    let needs_quoting = pct_escaped.is_empty()
        || pct_escaped.chars().any(|ch| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '"' | '\''
                        | '`'
                        | '\\'
                        | '$'
                        | '>'
                        | '<'
                        | '~'
                        | '|'
                        | '&'
                        | ';'
                        | '*'
                        | '?'
                        | '#'
                        | '('
                        | ')'
                )
        });
    if !needs_quoting {
        return pct_escaped;
    }

    let mut quoted = String::with_capacity(pct_escaped.len() + 2);
    quoted.push('"');
    for ch in pct_escaped.chars() {
        if matches!(ch, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    quoted
}

/// 生成标准 XDG Autostart `.desktop` 文件内容。
pub fn render_xdg_autostart_desktop(
    executable_path: &Path,
    args: &[String],
) -> Result<String, InfraError> {
    let exe_str = executable_path.to_str().ok_or_else(|| {
        InfraError::invalid_input("executable_path", "可执行文件路径包含非 UTF-8 字符")
    })?;
    if exe_str.trim().is_empty() {
        return Err(InfraError::invalid_input(
            "executable_path",
            "可执行文件路径不能为空",
        ));
    }

    let mut exec_parts = Vec::with_capacity(1 + args.len());
    exec_parts.push(escape_desktop_exec_arg(exe_str));
    for arg in args {
        exec_parts.push(escape_desktop_exec_arg(arg));
    }

    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=NNDesk\n\
         GenericName=Remote Desktop\n\
         Comment=NNDesk 跨平台远程桌面\n\
         Exec={exec}\n\
         Terminal=false\n\
         StartupNotify=false\n\
         Categories=Network;RemoteAccess;\n\
         X-GNOME-Autostart-enabled=true\n",
        exec = exec_parts.join(" ")
    ))
}

/// 按 systemd `ExecStart=` 引用规则转义单个命令行参数。
pub fn escape_systemd_exec_arg(arg: &str) -> String {
    let needs_quoting = arg.is_empty()
        || arg
            .chars()
            .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '\\' | '%'));
    if !needs_quoting {
        return arg.to_owned();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    for ch in arg.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

/// 生成 `systemd --user` 宿主服务单元文件，显式声明图形会话依赖与 `PassEnvironment` 传递列表。
pub fn render_systemd_user_unit(
    executable_path: &Path,
    args: &[String],
    config_root: Option<&Path>,
) -> Result<String, InfraError> {
    let exe_str = executable_path.to_str().ok_or_else(|| {
        InfraError::invalid_input("executable_path", "可执行文件路径包含非 UTF-8 字符")
    })?;
    if exe_str.trim().is_empty() {
        return Err(InfraError::invalid_input(
            "executable_path",
            "可执行文件路径不能为空",
        ));
    }

    let mut exec_parts = Vec::with_capacity(1 + args.len() + 2);
    exec_parts.push(escape_systemd_exec_arg(exe_str));
    for arg in args {
        exec_parts.push(escape_systemd_exec_arg(arg));
    }
    if let Some(root) = config_root {
        let root_str = root.to_str().ok_or_else(|| {
            InfraError::invalid_input("config_root", "配置根目录路径包含非 UTF-8 字符")
        })?;
        if root_str.trim().is_empty() {
            return Err(InfraError::invalid_input(
                "config_root",
                "配置根目录路径不能为空",
            ));
        }
        exec_parts.push("--config-root".to_owned());
        exec_parts.push(escape_systemd_exec_arg(root_str));
    }

    Ok(format!(
        "[Unit]\n\
         Description=NNDesk Remote Desktop Host\n\
         After=graphical-session.target network-online.target\n\
         PartOf=graphical-session.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec_start}\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         PassEnvironment=WAYLAND_DISPLAY DISPLAY DBUS_SESSION_BUS_ADDRESS XDG_CURRENT_DESKTOP XDG_SESSION_TYPE\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target\n",
        exec_start = exec_parts.join(" ")
    ))
}

/// Linux 图形会话类型分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum LinuxDisplaySessionKind {
    Wayland,
    X11,
    Headless,
}

/// Linux 图形与 D-Bus 会话环境变量快照，便于纯函数诊断与确定性单测。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LinuxDisplayEnvSnapshot {
    pub wayland_display: Option<String>,
    pub display: Option<String>,
    pub dbus_session_bus_address: Option<String>,
    pub xdg_session_type: Option<String>,
    pub xdg_runtime_dir: Option<String>,
}

impl LinuxDisplayEnvSnapshot {
    /// 从当前进程环境变量采集快照（自动忽略空字符串或纯空白值）。
    pub fn from_current_env() -> Self {
        Self {
            wayland_display: read_non_empty_env("WAYLAND_DISPLAY"),
            display: read_non_empty_env("DISPLAY"),
            dbus_session_bus_address: read_non_empty_env("DBUS_SESSION_BUS_ADDRESS"),
            xdg_session_type: read_non_empty_env("XDG_SESSION_TYPE"),
            xdg_runtime_dir: read_non_empty_env("XDG_RUNTIME_DIR"),
        }
    }

    /// 根据 `WAYLAND_DISPLAY`、`DISPLAY` 与 `XDG_SESSION_TYPE` 判定当前图形会话类型。
    pub fn session_kind(&self) -> LinuxDisplaySessionKind {
        let xdg_is_wayland = self
            .xdg_session_type
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("wayland"));
        let xdg_is_x11 = self
            .xdg_session_type
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("x11"));

        if self.wayland_display.is_some() || xdg_is_wayland {
            LinuxDisplaySessionKind::Wayland
        } else if self.display.is_some() || xdg_is_x11 {
            LinuxDisplaySessionKind::X11
        } else {
            LinuxDisplaySessionKind::Headless
        }
    }
}

/// 读取非空环境变量并去除首尾空白。
fn read_non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
}

/// `systemd --user` 图形会话环境变量导入诊断结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinuxDisplayEnvDiagnostic {
    pub session_kind: LinuxDisplaySessionKind,
    pub has_graphical_display: bool,
    pub has_dbus_session: bool,
    pub missing_env_vars: Vec<String>,
    pub import_environment_command: String,
    pub summary: String,
}

impl LinuxDisplayEnvDiagnostic {
    /// 判断当前环境是否已满足 `systemd --user` 拉起图形远控服务所需的最小变量集合。
    pub fn is_systemd_user_ready(&self) -> bool {
        self.has_graphical_display && self.has_dbus_session && self.missing_env_vars.is_empty()
    }
}

/// 诊断 `WAYLAND_DISPLAY` / `DISPLAY` / `DBUS_SESSION_BUS_ADDRESS` 是否齐全，并给出可执行的 `systemd --user` 导入指引。
pub fn diagnose_linux_systemd_user_env(
    snapshot: &LinuxDisplayEnvSnapshot,
) -> LinuxDisplayEnvDiagnostic {
    let session_kind = snapshot.session_kind();
    let has_dbus_session = snapshot.dbus_session_bus_address.is_some();
    let mut missing = Vec::new();

    let has_graphical_display = match session_kind {
        LinuxDisplaySessionKind::Wayland => {
            if snapshot.wayland_display.is_none() {
                missing.push("WAYLAND_DISPLAY".to_owned());
                false
            } else {
                true
            }
        }
        LinuxDisplaySessionKind::X11 => {
            if snapshot.display.is_none() {
                missing.push("DISPLAY".to_owned());
                false
            } else {
                true
            }
        }
        LinuxDisplaySessionKind::Headless => {
            missing.push("WAYLAND_DISPLAY/DISPLAY".to_owned());
            false
        }
    };

    if !has_dbus_session {
        missing.push("DBUS_SESSION_BUS_ADDRESS".to_owned());
    }

    let summary = if missing.is_empty() {
        format!("Linux 图形会话环境变量就绪（{session_kind:?}），可直接运行 systemd --user 服务。")
    } else {
        format!(
            "缺少图形/会话环境变量：{}；请在桌面会话中执行 `{LINUX_SYSTEMD_IMPORT_ENV_COMMAND}` 后重启服务。",
            missing.join(", ")
        )
    };

    LinuxDisplayEnvDiagnostic {
        session_kind,
        has_graphical_display,
        has_dbus_session,
        missing_env_vars: missing,
        import_environment_command: LINUX_SYSTEMD_IMPORT_ENV_COMMAND.to_owned(),
        summary,
    }
}

/// Linux X11/Wayland Portal 权限探测快照（纯数据结构，支持跨平台确定性单测）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LinuxPermissionProbeSnapshot {
    pub env: LinuxDisplayEnvSnapshot,
    pub portal_screencast_available: bool,
    pub portal_remote_desktop_available: bool,
    pub uinput_accessible: bool,
    pub pipewire_or_pulse_available: bool,
}

/// 根据 Linux 会话类型与 Portal/uinput 探测快照评估被控端权限状态与可读修复建议。
pub fn evaluate_linux_permissions(
    snapshot: &LinuxPermissionProbeSnapshot,
) -> PlatformPermissionState {
    let env_diag = diagnose_linux_systemd_user_env(&snapshot.env);
    let audio_status = if snapshot.pipewire_or_pulse_available {
        PermissionStatus::Granted
    } else {
        PermissionStatus::NotDetermined
    };

    match env_diag.session_kind {
        LinuxDisplaySessionKind::Headless => PlatformPermissionState {
            screen_capture: PermissionStatus::Denied,
            input_injection: PermissionStatus::Denied,
            audio_capture: audio_status,
            missing_permissions: vec!["linux_display_session".to_owned()],
            guidance: Some(env_diag.summary),
        },
        LinuxDisplaySessionKind::X11 => {
            if !env_diag.has_graphical_display {
                return PlatformPermissionState {
                    screen_capture: PermissionStatus::Denied,
                    input_injection: PermissionStatus::Denied,
                    audio_capture: audio_status,
                    missing_permissions: vec!["x11_display".to_owned()],
                    guidance: Some(env_diag.summary),
                };
            }
            PlatformPermissionState {
                screen_capture: PermissionStatus::Granted,
                input_injection: PermissionStatus::Granted,
                audio_capture: audio_status,
                missing_permissions: Vec::new(),
                guidance: None,
            }
        }
        LinuxDisplaySessionKind::Wayland => {
            let mut missing = Vec::new();
            let mut hints = Vec::new();

            if !env_diag.has_dbus_session {
                missing.push("dbus_session_bus".to_owned());
                hints.push(format!(
                    "未检测到 DBUS_SESSION_BUS_ADDRESS，请先执行 `{LINUX_SYSTEMD_IMPORT_ENV_COMMAND}`"
                ));
            }

            let screen_capture = if env_diag.has_dbus_session
                && snapshot.portal_screencast_available
            {
                PermissionStatus::Granted
            } else {
                missing.push("wayland_screencast_portal".to_owned());
                hints.push(
                    "请安装并启用 xdg-desktop-portal 及对应桌面后端（gnome/kde/wlr/hyprland）以支持 Wayland 屏幕共享"
                        .to_owned(),
                );
                PermissionStatus::Denied
            };

            let input_injection = if (env_diag.has_dbus_session
                && snapshot.portal_remote_desktop_available)
                || snapshot.uinput_accessible
            {
                PermissionStatus::Granted
            } else {
                missing.push("wayland_remote_desktop_portal".to_owned());
                hints.push(
                    "请启用 xdg-desktop-portal RemoteDesktop 接口，或将当前用户加入 input 组以授予 /dev/uinput 写权限"
                        .to_owned(),
                );
                PermissionStatus::Denied
            };

            let guidance = if hints.is_empty() {
                None
            } else {
                Some(hints.join("；"))
            };

            PlatformPermissionState {
                screen_capture,
                input_injection,
                audio_capture: audio_status,
                missing_permissions: missing,
                guidance,
            }
        }
    }
}

/// Linux XDG Autostart 开机自启适配器，读写 `~/.config/autostart/nndesk.desktop`。
#[derive(Clone, Debug, Default)]
pub struct LinuxAutoStart {
    desktop_path_override: Option<PathBuf>,
    executable_path_override: Option<PathBuf>,
    args: Vec<String>,
}

impl LinuxAutoStart {
    /// 构造默认 Linux XDG Autostart 适配器（遵循 `XDG_CONFIG_HOME` 与当前可执行文件路径）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 使用显式 `.desktop` 目标路径与可执行文件路径构造适配器（供跨平台隔离测试使用）。
    pub fn with_paths(
        desktop_path: impl Into<PathBuf>,
        executable_path: impl Into<PathBuf>,
        args: Vec<String>,
    ) -> Self {
        Self {
            desktop_path_override: Some(desktop_path.into()),
            executable_path_override: Some(executable_path.into()),
            args,
        }
    }

    /// 解析最终 `.desktop` 目标路径。
    fn resolve_desktop_path(&self) -> Result<PathBuf, InfraError> {
        if let Some(path) = &self.desktop_path_override {
            return Ok(path.clone());
        }
        let xdg_config_home = read_non_empty_env("XDG_CONFIG_HOME").map(PathBuf::from);
        let home = dirs::home_dir().ok_or_else(|| {
            InfraError::invalid_input("home_dir", "无法定位当前用户主目录以配置 XDG Autostart")
        })?;
        Ok(xdg_autostart_desktop_path(
            xdg_config_home.as_deref(),
            &home,
        ))
    }

    /// 解析写入 `Exec=` 的可执行文件路径。
    fn resolve_executable_path(&self) -> Result<PathBuf, InfraError> {
        if let Some(path) = &self.executable_path_override {
            return Ok(path.clone());
        }
        std::env::current_exe().map_err(|err| InfraError::storage_io("获取当前可执行文件路径", err))
    }
}

impl AutoStartPort for LinuxAutoStart {
    /// 检查 XDG Autostart `.desktop` 文件是否存在。
    fn is_enabled(&self) -> Result<bool, AppError> {
        let path = self.resolve_desktop_path().map_err(AppError::from)?;
        match fs::symlink_metadata(&path) {
            Ok(meta) => Ok(meta.is_file()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
            Err(err) => Err(AppError::from(InfraError::storage_io(
                "读取 Linux XDG Autostart 状态",
                err,
            ))),
        }
    }

    /// 开启时原子写入 `~/.config/autostart/nndesk.desktop`；关闭时幂等删除。
    fn set_enabled(&self, enabled: bool) -> Result<(), AppError> {
        let desktop_path = self.resolve_desktop_path().map_err(AppError::from)?;
        if enabled {
            let exe = self.resolve_executable_path().map_err(AppError::from)?;
            let content = render_xdg_autostart_desktop(&exe, &self.args).map_err(AppError::from)?;
            atomic_write_file(&desktop_path, content.as_bytes()).map_err(AppError::from)?;
        } else {
            match fs::remove_file(&desktop_path) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(AppError::from(InfraError::storage_io(
                        "移除 Linux XDG Autostart 文件",
                        err,
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Linux X11 / Wayland Portal 权限状态探针适配器。
#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxPermissionChecker;

impl LinuxPermissionChecker {
    /// 构造默认 Linux 权限探针。
    pub fn new() -> Self {
        Self
    }
}

impl PlatformPermissionPort for LinuxPermissionChecker {
    /// 探测当前 Linux 会话的 X11/Wayland Portal、`/dev/uinput` 与 PipeWire/PulseAudio 可用状态。
    fn check_permissions(&self) -> PlatformPermissionState {
        #[cfg(target_os = "linux")]
        {
            let snapshot = linux_probe::probe_current_permissions();
            evaluate_linux_permissions(&snapshot)
        }
        #[cfg(not(target_os = "linux"))]
        {
            PlatformPermissionState {
                screen_capture: PermissionStatus::Unsupported,
                input_injection: PermissionStatus::Unsupported,
                audio_capture: PermissionStatus::Unsupported,
                missing_permissions: Vec::new(),
                guidance: Some("当前非 Linux 平台，Linux Portal/X11 权限探针不适用".to_owned()),
            }
        }
    }

    /// Linux 权限由桌面 Portal 会话或系统组配置控制，直接返回最新实时探针快照。
    fn request_missing_permissions(&self) -> Result<PlatformPermissionState, AppError> {
        Ok(self.check_permissions())
    }
}

#[cfg(target_os = "linux")]
mod linux_probe {
    use std::{ffi::CString, path::Path};

    use super::{LinuxDisplayEnvSnapshot, LinuxPermissionProbeSnapshot};

    /// 在真实 Linux 环境下非破坏性地探测图形会话、xdg-desktop-portal 接口、`/dev/uinput` 与音频套接字。
    pub(super) fn probe_current_permissions() -> LinuxPermissionProbeSnapshot {
        let env = LinuxDisplayEnvSnapshot::from_current_env();
        let uinput_accessible = check_path_writable("/dev/uinput");
        let pipewire_or_pulse_available =
            check_audio_socket_available(env.xdg_runtime_dir.as_deref());
        let (portal_screencast_available, portal_remote_desktop_available) =
            if env.dbus_session_bus_address.is_some() {
                probe_xdg_desktop_portal_interfaces()
            } else {
                (false, false)
            };

        LinuxPermissionProbeSnapshot {
            env,
            portal_screencast_available,
            portal_remote_desktop_available,
            uinput_accessible,
            pipewire_or_pulse_available,
        }
    }

    /// 通过 `libc::access(W_OK)` 检查 `/dev/uinput` 是否对当前进程可写。
    fn check_path_writable(path: &str) -> bool {
        let Ok(c_path) = CString::new(path) else {
            return false;
        };
        // SAFETY: `c_path` 为合法 NUL 结尾路径字符串。
        unsafe { libc::access(c_path.as_ptr(), libc::W_OK) == 0 }
    }

    /// 检查 `XDG_RUNTIME_DIR` 下是否存在 PipeWire 或 PulseAudio 活跃套接字。
    fn check_audio_socket_available(xdg_runtime_dir: Option<&str>) -> bool {
        let Some(dir) = xdg_runtime_dir else {
            return false;
        };
        let base = Path::new(dir);
        base.join("pipewire-0").exists() || base.join("pulse").join("native").exists()
    }

    /// 在独立轻量 Tokio 线程上通过 `zbus` 查询 `org.freedesktop.portal.Desktop` 内省 XML，
    /// 检测 `ScreenCast` 与 `RemoteDesktop` 接口是否由当前桌面 Portal 提供。
    fn probe_xdg_desktop_portal_interfaces() -> (bool, bool) {
        let handle = std::thread::Builder::new()
            .name("nndesk-portal-probe".to_owned())
            .spawn(|| {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return (false, false);
                };
                rt.block_on(async {
                    let Ok(conn) = zbus::Connection::session().await else {
                        return (false, false);
                    };
                    let Ok(reply) = conn
                        .call_method(
                            Some("org.freedesktop.portal.Desktop"),
                            "/org/freedesktop/portal/desktop",
                            Some("org.freedesktop.DBus.Introspectable"),
                            "Introspect",
                            &(),
                        )
                        .await
                    else {
                        return (false, false);
                    };
                    let Ok(xml) = reply.body().deserialize::<String>() else {
                        return (false, false);
                    };
                    (
                        xml.contains("org.freedesktop.portal.ScreenCast"),
                        xml.contains("org.freedesktop.portal.RemoteDesktop"),
                    )
                })
            });

        handle
            .ok()
            .and_then(|join| join.join().ok())
            .unwrap_or((false, false))
    }
}
