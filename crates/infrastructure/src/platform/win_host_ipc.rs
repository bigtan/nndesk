//! Windows 系统服务被控端（`nndesk-host --worker`）与交互桌面端（`nnDesk.exe`）之间的极简控制面 IPC。
//!
//! 设计约束：
//! - 传输介质采用 Windows 命名管道 `\\.\pipe\nndesk-host-ctrl-v1` + 4 字节小端长度前缀 JSON 帧（单帧上限 256 KiB）；
//! - 严格只依赖 `nndesk-domain` 与 `nndesk-application` 端口类型，不引入 `nndesk-protocol` 以遵守 DDD 依赖边界；
//! - **开机锁屏无用户登录安全兼容**：内核管道实例采用 `D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;IU)` + `PIPE_REJECT_REMOTE_CLIENTS`
//!   （阻断所有远程 SMB 访问），并在服务端每次 `connect()` 后二次核验客户端 PID 所属会话等于当前物理控制台活跃会话
//!   （且令牌 SID 为 `SYSTEM`、本机管理员组或当前控制台真实登录用户），彻底堵死跨会话/多用户越权读取 PIN 与密钥。
//!
//! @author kongweiguang

use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use nndesk_application::ports::transport::RelayPolicy;
use nndesk_domain::{AccessMode, AccessPolicy, DeviceOs, EndpointIdentity, SessionId};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::InfraError;

/// Windows 系统服务被控端默认控制面命名管道路径。
pub const HOST_CONTROL_PIPE_NAME: &str = r"\\.\pipe\nndesk-host-ctrl-v1";

/// 控制面命名管道内核 DACL：仅放行 LocalSystem (`SY`)、本机管理员 (`BA`) 与本地交互会话 (`IU`)。
pub const HOST_CONTROL_PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;IU)";

/// 单条控制面 JSON 帧的最大安全字节上限（256 KiB），防止畸形长度前缀触发 OOM。
pub const MAX_HOST_CONTROL_IPC_FRAME_BYTES: usize = 256 * 1024;

/// 远程协助鉴权模式跨进程 DTO，映射应用层 `AssistAuthMode`。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostAssistAuthModeDto {
    PinOnly,
    UnattendedOnly,
    Both,
}

/// 正在远控本机系统服务的入站主控端会话快照 DTO。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostIncomingControllerDto {
    pub session_id: SessionId,
    pub peer_endpoint: EndpointIdentity,
    pub client_name: String,
    pub client_os: DeviceOs,
    pub access_mode: AccessMode,
    pub same_account: bool,
    pub connected_secs: u64,
}

/// 系统服务被控端运行状态完整只读快照（供桌面端 0ms 缓存渲染主控制台与被控胶囊）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostServiceSnapshot {
    pub endpoint_id: EndpointIdentity,
    #[serde(default)]
    pub direct_addrs: Vec<String>,
    #[serde(default)]
    pub relay_url: Option<String>,
    #[serde(default)]
    pub relay_connected: bool,
    #[serde(default)]
    pub observed_public_addrs: usize,
    #[serde(default)]
    pub relay_last_error: Option<String>,
    pub host_name: String,
    pub current_pin: String,
    pub allow_incoming: bool,
    pub allow_file_transfer: bool,
    pub identity_adopted: bool,
    #[serde(default)]
    pub incoming_controllers: Vec<HostIncomingControllerDto>,
}

/// 桌面端增量同步至系统服务被控端的配置补丁（所有字段均为 `Option`，未设置则保持服务侧现值）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HostServiceConfigPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_policy: Option<RelayPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_policy: Option<AccessPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_lan_discovery: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assist_auth_mode: Option<HostAssistAuthModeDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_file_transfer: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_same_account: Option<bool>,
    /// `None` 表示不修改；`Some(None)` 表示清空无人值守密码；`Some(Some(b64))` 表示更新挑战密钥。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unattended_secret_b64: Option<Option<String>>,
    /// `None` 表示不修改；`Some(None)` 表示清空云端会话；`Some(Some(json))` 表示更新 `StoredHostAccountSession`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_session_json: Option<Option<String>>,
    /// `None` 表示不修改；`Some(val)` 表示更新首选虚拟显示器驱动标识。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_virtual_display: Option<Option<String>>,
    /// `None` 表示不修改；`Some(val)` 表示更新首选虚拟麦克风标识。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_virtual_audio: Option<Option<String>>,
}

/// 首次开启系统服务时的平滑身份移交载荷（保留老用户原 `EndpointId`、云端绑定与全部安全策略）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostServiceAdoptPayload {
    /// 原始 32 字节 Ed25519 节点种子的无填充 Base64 编码。
    pub node_seed_b64: String,
    /// 随同身份一并迁移的配置与账号会话补丁。
    #[serde(default)]
    pub config: HostServiceConfigPatch,
}

/// 桌面端发往系统服务被控端的控制面单次请求枚举。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HostServiceRequest {
    GetSnapshot,
    AdoptAndSync(HostServiceAdoptPayload),
    UpdateConfig(HostServiceConfigPatch),
    RotatePin,
    KickSession { session_id: SessionId },
    KickAllSessions,
    RefreshDriversAndBroadcast,
    ClearCloudSession,
}

/// 系统服务被控端返回的控制面单次响应枚举。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HostServiceResponse {
    Snapshot(HostServiceSnapshot),
    PinRotated { pin: String },
    AdoptedRestarting,
    Ok,
    Error { message: String },
}

/// 将敏感二进制载荷编码为无填充标准 Base64 供控制面 JSON 传输。
pub fn encode_host_secret_b64(bytes: &[u8]) -> String {
    STANDARD_NO_PAD.encode(bytes)
}

/// 解码控制面 JSON 中的无填充标准 Base64 敏感载荷。
pub fn decode_host_secret_b64(encoded: &str) -> Result<Vec<u8>, InfraError> {
    STANDARD_NO_PAD
        .decode(encoded.trim())
        .map_err(|err| InfraError::InvalidInput {
            field: "secret_b64",
            reason: format!("控制面 Base64 载荷解码失败：{err}"),
        })
}

/// 由 32 字节 Ed25519 种子确定性推导其公开 `EndpointIdentity`（与 Iroh `SecretKey::public()` 字节完全一致）。
pub fn endpoint_id_from_ed25519_seed(seed: &[u8; 32]) -> Result<EndpointIdentity, InfraError> {
    let verifying = ed25519_dalek::SigningKey::from_bytes(seed).verifying_key();
    let mut hex = String::with_capacity(64);
    for byte in verifying.to_bytes() {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    EndpointIdentity::parse(hex).map_err(|err| InfraError::InvalidInput {
        field: "ed25519_seed",
        reason: format!("推导节点 EndpointIdentity 失败：{err}"),
    })
}

/// 将控制面消息编码为 `[u32_le len][json bytes]` 帧并校验安全长度上限。
pub fn encode_host_ipc_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>, InfraError> {
    let payload = serde_json::to_vec(msg).map_err(|err| InfraError::InvalidInput {
        field: "ipc_frame",
        reason: format!("序列化控制面消息失败：{err}"),
    })?;
    if payload.is_empty() || payload.len() > MAX_HOST_CONTROL_IPC_FRAME_BYTES {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!(
                "控制面帧长度超出安全范围：{} 字节（上限 {} 字节）",
                payload.len(),
                MAX_HOST_CONTROL_IPC_FRAME_BYTES
            ),
        });
    }
    let mut framed = Vec::with_capacity(4 + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    framed.extend_from_slice(&payload);
    Ok(framed)
}

/// 从带 4 字节长度前缀的字节切片中解码单条控制面消息（供单元测试与校验复用）。
pub fn decode_host_ipc_frame<T: DeserializeOwned>(framed: &[u8]) -> Result<T, InfraError> {
    if framed.len() < 4 {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: "控制面帧长度不足 4 字节帧头".to_owned(),
        });
    }
    let len = u32::from_le_bytes([framed[0], framed[1], framed[2], framed[3]]) as usize;
    if len == 0 || len > MAX_HOST_CONTROL_IPC_FRAME_BYTES {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!("非法控制面帧长度：{len}"),
        });
    }
    if framed.len() != 4 + len {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!(
                "控制面帧载荷长度不匹配：声明 {len} 字节，实际 {} 字节",
                framed.len().saturating_sub(4)
            ),
        });
    }
    serde_json::from_slice(&framed[4..]).map_err(|err| InfraError::InvalidInput {
        field: "ipc_frame",
        reason: format!("反序列化控制面消息失败：{err}"),
    })
}

/// 异步写入一条带 4 字节长度前缀的控制面 JSON 帧并刷新管道缓冲。
pub async fn write_host_ipc_frame<W, T>(writer: &mut W, msg: &T) -> Result<(), InfraError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let framed = encode_host_ipc_frame(msg)?;
    writer
        .write_all(&framed)
        .await
        .map_err(|err| InfraError::storage_io("写入控制面命名管道帧", err))?;
    writer
        .flush()
        .await
        .map_err(|err| InfraError::storage_io("刷新控制面命名管道缓冲", err))
}

/// 异步读取一条带 4 字节长度前缀的控制面 JSON 帧；遇到正常 EOF 时返回 `Ok(None)`。
pub async fn read_host_ipc_frame<R, T>(reader: &mut R) -> Result<Option<T>, InfraError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let len = match reader.read_u32_le().await {
        Ok(n) => n as usize,
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(InfraError::storage_io("读取控制面命名管道帧长", err)),
    };
    if len == 0 || len > MAX_HOST_CONTROL_IPC_FRAME_BYTES {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!("非法控制面帧长度：{len}"),
        });
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .await
        .map_err(|err| InfraError::storage_io("读取控制面命名管道载荷", err))?;
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|err| InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!("反序列化控制面消息失败：{err}"),
        })
}

/// 创建受严格 SDDL（`SY + BA + IU`）与 `PIPE_REJECT_REMOTE_CLIENTS` 保护的异步命名管道服务端实例。
#[cfg(windows)]
pub fn create_host_control_pipe_server(
    pipe_name: &str,
) -> Result<tokio::net::windows::named_pipe::NamedPipeServer, InfraError> {
    use windows::{
        Win32::{
            Foundation::{HLOCAL, INVALID_HANDLE_VALUE, LocalFree},
            Security::{
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                },
                PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
            },
            Storage::FileSystem::{FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX},
            System::Pipes::{
                CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
                PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
            },
        },
        core::PCWSTR,
    };

    if !pipe_name.starts_with(r"\\.\pipe\") || pipe_name.len() <= r"\\.\pipe\".len() {
        return Err(InfraError::InvalidInput {
            field: "pipe_name",
            reason: format!("非法 Windows 命名管道路径：{pipe_name}"),
        });
    }

    let sddl_wide: Vec<u16> = HOST_CONTROL_PIPE_SDDL
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let pipe_wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();

    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl_wide` 以 NUL 结尾，返回的 `sd` 在 `CreateNamedPipeW` 完成后立即通过 `LocalFree` 释放。
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .map_err(|err| InfraError::InvalidInput {
        field: "pipe_sddl",
        reason: format!("编译控制面命名管道 SDDL 失败：{err}"),
    })?;

    let sec_attrs = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };

    // SAFETY: 显式传入严格限定 `SY + BA + IU` 的安全描述符与 `PIPE_REJECT_REMOTE_CLIENTS` 阻断网络 SMB 访问。
    let raw_handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(pipe_wide.as_ptr()),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            Some(&sec_attrs),
        )
    };
    // SAFETY: 内核已完成安全描述符拷贝，立即释放由 `ConvertStringSecurityDescriptorToSecurityDescriptorW` 分配的堆内存。
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }

    if raw_handle.is_invalid() || raw_handle == INVALID_HANDLE_VALUE {
        return Err(InfraError::storage_io(
            "创建控制面命名管道",
            std::io::Error::last_os_error(),
        ));
    }

    // SAFETY: `raw_handle` 是由 `CreateNamedPipeW` 新建并带 `FILE_FLAG_OVERLAPPED` 的独占管道句柄。
    unsafe {
        tokio::net::windows::named_pipe::NamedPipeServer::from_raw_handle(raw_handle.0)
            .map_err(|err| InfraError::storage_io("绑定控制面命名管道至 IOCP", err))
    }
}

/// 在服务端 `connect()` 成功后核验客户端进程身份：
/// 放行本进程自连、LocalSystem、或处于当前物理控制台活跃会话且为活跃登录用户 / 本机管理员组的进程。
#[cfg(windows)]
pub fn verify_host_control_pipe_client(
    pipe: &tokio::net::windows::named_pipe::NamedPipeServer,
    enforce_console_session: bool,
) -> Result<(), InfraError> {
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree},
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_GROUPS, TOKEN_QUERY,
            TOKEN_USER, TokenGroups, TokenUser,
        },
        System::{
            Pipes::GetNamedPipeClientProcessId,
            RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken},
            Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    };
    use windows::core::PWSTR;

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: 句柄由 Win32 API 独占返回且仅在此释放一次。
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn sid_to_string(psid: windows::Win32::Security::PSID) -> Option<String> {
        let mut raw_str = PWSTR::null();
        // SAFETY: `psid` 指向有效 SID 缓冲区；`ConvertSidToStringSidW` 分配的宽串在复制后立刻 `LocalFree`。
        if unsafe { ConvertSidToStringSidW(psid, &mut raw_str) }.is_err() || raw_str.is_null() {
            return None;
        }
        let converted = unsafe { raw_str.to_string() }.ok();
        unsafe {
            let _ = LocalFree(Some(HLOCAL(raw_str.0.cast())));
        }
        converted
    }

    fn query_token_user_sid(token: HANDLE) -> Option<String> {
        let mut needed = 0u32;
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
        if needed == 0 || needed > 64 * 1024 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        if unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
        }
        .is_err()
        {
            return None;
        }
        // SAFETY: `GetTokenInformation(TokenUser)` 成功返回后缓冲区头部即 `TOKEN_USER`。
        let user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
        sid_to_string(user.User.Sid)
    }

    fn token_has_builtin_admin_group(token: HANDLE) -> bool {
        let mut needed = 0u32;
        let _ = unsafe { GetTokenInformation(token, TokenGroups, None, 0, &mut needed) };
        if needed == 0 || needed > 256 * 1024 {
            return false;
        }
        let mut buf = vec![0u8; needed as usize];
        if unsafe {
            GetTokenInformation(
                token,
                TokenGroups,
                Some(buf.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
        }
        .is_err()
        {
            return false;
        }
        // SAFETY: `GetTokenInformation(TokenGroups)` 成功返回后缓冲区为 `TOKEN_GROUPS` 变长结构。
        let groups = unsafe { &*(buf.as_ptr().cast::<TOKEN_GROUPS>()) };
        let slice = unsafe {
            std::slice::from_raw_parts(groups.Groups.as_ptr(), groups.GroupCount as usize)
        };
        slice.iter().any(|entry| {
            sid_to_string(entry.Sid).is_some_and(|sid| sid.eq_ignore_ascii_case("S-1-5-32-544"))
        })
    }

    let mut client_pid = 0u32;
    // SAFETY: `pipe.as_raw_handle()` 是当前已连接的合法命名管道句柄。
    unsafe { GetNamedPipeClientProcessId(HANDLE(pipe.as_raw_handle()), &mut client_pid) }.map_err(
        |err| InfraError::InvalidInput {
            field: "pipe_client",
            reason: format!("查询命名管道客户端 PID 失败：{err}"),
        },
    )?;

    if client_pid == std::process::id() {
        return Ok(());
    }

    let mut client_session = 0u32;
    // SAFETY: `ProcessIdToSessionId` 为标准只读查询 API。
    unsafe { ProcessIdToSessionId(client_pid, &mut client_session) }.map_err(|err| {
        InfraError::InvalidInput {
            field: "pipe_client_session",
            reason: format!("查询命名管道客户端会话 ID 失败：{err}"),
        }
    })?;

    // SAFETY: 仅申请只读受限查询权限以核验客户端令牌 SID。
    let proc_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, client_pid) }
        .map_err(|err| InfraError::InvalidInput {
            field: "pipe_client_process",
            reason: format!("打开客户端进程句柄以核验身份失败：{err}"),
        })?;
    let _proc_guard = HandleGuard(proc_handle);

    let mut token_handle = HANDLE::default();
    // SAFETY: `proc_handle` 有效，仅申请只读 `TOKEN_QUERY`。
    unsafe { OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token_handle) }.map_err(|err| {
        InfraError::InvalidInput {
            field: "pipe_client_token",
            reason: format!("读取客户端进程令牌失败：{err}"),
        }
    })?;
    let _token_guard = HandleGuard(token_handle);

    let client_sid =
        query_token_user_sid(token_handle).ok_or_else(|| InfraError::InvalidInput {
            field: "pipe_client_sid",
            reason: "无法解析控制面管道客户端用户 SID".to_owned(),
        })?;

    if client_sid.eq_ignore_ascii_case("S-1-5-18") {
        return Ok(());
    }
    if !enforce_console_session {
        return Ok(());
    }

    let active_console =
        crate::platform::win_session::active_console_session_id().ok_or_else(|| {
            InfraError::InvalidInput {
                field: "console_session",
                reason: "当前无物理控制台活跃会话，已拒绝控制面管道请求".to_owned(),
            }
        })?;
    if client_session != active_console {
        return Err(InfraError::InvalidInput {
            field: "pipe_client_session",
            reason: format!(
                "控制面管道客户端会话 {client_session} 不匹配当前物理控制台会话 {active_console}"
            ),
        });
    }

    if token_has_builtin_admin_group(token_handle) {
        return Ok(());
    }

    let mut console_token = HANDLE::default();
    // SAFETY: 在 LocalSystem 服务上下文内查询当前物理控制台登录用户令牌用于比对 SID。
    if unsafe { WTSQueryUserToken(active_console, &mut console_token) }.is_ok() {
        let _console_guard = HandleGuard(console_token);
        if let Some(active_user_sid) = query_token_user_sid(console_token)
            && active_user_sid.eq_ignore_ascii_case(&client_sid)
        {
            return Ok(());
        }
        return Err(InfraError::InvalidInput {
            field: "pipe_client_sid",
            reason: "控制面管道客户端用户 SID 与当前控制台登录用户不匹配".to_owned(),
        });
    }

    Err(InfraError::InvalidInput {
        field: "pipe_client_sid",
        reason: "当前控制台尚无已登录交互用户，拒绝非特权控制面请求".to_owned(),
    })
}

/// 向系统服务控制面命名管道发送单条请求并在给定超时内等待完整响应（支持 `ERROR_PIPE_BUSY` 短重试）。
pub async fn send_host_control_request(
    pipe_name: &str,
    request: &HostServiceRequest,
    timeout: Duration,
) -> Result<HostServiceResponse, InfraError> {
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;

        const ERROR_PIPE_BUSY: i32 = 231;
        let deadline = tokio::time::Instant::now() + timeout;

        let mut client = loop {
            match ClientOptions::new().open(pipe_name) {
                Ok(c) => break c,
                Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(InfraError::storage_io("等待控制面命名管道空闲超时", err));
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(err) => {
                    return Err(InfraError::storage_io("连接控制面命名管道", err));
                }
            }
        };

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(InfraError::InvalidInput {
                field: "ipc_timeout",
                reason: "控制面请求在写入前已超时".to_owned(),
            });
        }

        tokio::time::timeout(remaining, async {
            write_host_ipc_frame(&mut client, request).await?;
            read_host_ipc_frame::<_, HostServiceResponse>(&mut client)
                .await?
                .ok_or_else(|| InfraError::InvalidInput {
                    field: "ipc_eof",
                    reason: "控制面命名管道在返回响应前被关闭".to_owned(),
                })
        })
        .await
        .map_err(|_| InfraError::InvalidInput {
            field: "ipc_timeout",
            reason: "等待系统服务控制面响应超时".to_owned(),
        })?
    }
    #[cfg(not(windows))]
    {
        let _ = (pipe_name, request, timeout);
        Err(InfraError::UnsupportedPlatform {
            operation: "send_host_control_request",
        })
    }
}
