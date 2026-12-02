//! 被控端会话编排器：处理入站握手、防爆破准入、观看模式门禁、虚拟屏生命周期与有界关闭回收。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use chrono::{DateTime, Utc};
use nndesk_domain::{
    AccessDecision, AccessMode, AccessPolicy, BruteForceGuard, DeviceOs, EndpointIdentity,
    SessionId, StreamProfile, TemporaryPin,
};
use nndesk_protocol::{
    AuthMethod, CodecCapabilities, ControlMessage, DisplayDescriptor, PROTOCOL_VERSION,
    StreamNegotiation,
};

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    host::auth::{HostAuthVerifier, generate_challenge_nonce, negotiate_stream_parameters},
    ports::{
        media::{InputInjector, VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
        transport::PeerTransport,
    },
    viewer::handshake::{recv_control_with_deadline, send_control_with_deadline},
};

/// 被控端静态能力与初始显示器配置。
#[derive(Clone, Debug)]
pub struct HostSessionConfig {
    pub host_name: String,
    pub host_os: DeviceOs,
    pub capabilities: CodecCapabilities,
    pub displays: Vec<DisplayDescriptor>,
    pub default_profile: StreamProfile,
}

/// 已通过鉴权并建立协商的活跃入站会话记录。
#[derive(Clone, Debug)]
pub struct HostSessionRecord {
    pub session_id: SessionId,
    pub peer_endpoint: EndpointIdentity,
    pub granted_mode: AccessMode,
    pub negotiated: StreamNegotiation,
    pub active_display_id: u16,
    pub accepted_at: DateTime<Utc>,
}

struct ActiveHostSession {
    record: HostSessionRecord,
    transport: Arc<dyn PeerTransport>,
    virtual_display: Option<VirtualDisplayHandle>,
}

struct HostInternalState {
    policy: AccessPolicy,
    brute_force: BruteForceGuard,
    temporary_pin: Option<TemporaryPin>,
    unattended_secret: Option<Vec<u8>>,
    config: HostSessionConfig,
    sessions: HashMap<SessionId, ActiveHostSession>,
}

/// 被控端核心编排器：强制执行访问策略、防爆破锁定、能力协商与多客户端会话管理。
pub struct HostSessionOrchestrator {
    state: Mutex<HostInternalState>,
    verifier: Arc<dyn HostAuthVerifier>,
    virtual_display_port: Option<Arc<dyn VirtualDisplayPort>>,
}

impl HostSessionOrchestrator {
    /// 创建被控端编排器，注入安全策略、本机能力配置、鉴权核验器与可选虚拟屏端口。
    pub fn new(
        policy: AccessPolicy,
        config: HostSessionConfig,
        verifier: Arc<dyn HostAuthVerifier>,
        virtual_display_port: Option<Arc<dyn VirtualDisplayPort>>,
    ) -> Result<Self, AppError> {
        policy.validate()?;
        config.default_profile.validate()?;
        Ok(Self {
            state: Mutex::new(HostInternalState {
                policy,
                brute_force: BruteForceGuard::new(),
                temporary_pin: None,
                unattended_secret: None,
                config,
                sessions: HashMap::new(),
            }),
            verifier,
            virtual_display_port,
        })
    }

    /// 轮换本机 6 位临时协助 PIN 并返回新 PIN 供远程协助页展示。
    pub fn rotate_temporary_pin(
        &self,
        entropy: [u8; 8],
        now: DateTime<Utc>,
        ttl_secs: u64,
        single_use: bool,
    ) -> Result<TemporaryPin, AppError> {
        let pin = TemporaryPin::generate_from_entropy(entropy, now, ttl_secs, single_use)?;
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        guard.temporary_pin = Some(pin.clone());
        Ok(pin)
    }

    /// 配置或清除无人值守模式核验密钥（由基础设施层 Vault 解密后注入内存）。
    pub fn set_unattended_secret(&self, secret: Option<Vec<u8>>) {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        guard.unattended_secret = secret;
    }

    /// 更新运行期安全访问策略（先校验不变量再原子替换）。
    pub fn update_access_policy(&self, policy: AccessPolicy) -> Result<(), AppError> {
        policy.validate()?;
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        guard.policy = policy;
        Ok(())
    }

    /// 返回当前所有活跃入站会话快照。
    pub fn active_sessions(&self) -> Vec<HostSessionRecord> {
        let guard = self.state.lock().expect("host state mutex poisoned");
        guard
            .sessions
            .values()
            .map(|entry| entry.record.clone())
            .collect()
    }

    /// 接入一条新的入站 P2P 连接并完成全量握手、防爆破校验、鉴权、拓扑同步与流协商。
    pub async fn handle_incoming_peer(
        &self,
        transport: Box<dyn PeerTransport>,
        now: DateTime<Utc>,
        deadline: ShutdownDeadline,
    ) -> Result<HostSessionRecord, AppError> {
        let transport: Arc<dyn PeerTransport> = Arc::from(transport);
        let peer_id = transport.remote_endpoint_id();

        let (decision, methods) = {
            let guard = self.state.lock().expect("host state mutex poisoned");
            guard.brute_force.check_allowed(&peer_id, now)?;
            let decision = guard.policy.evaluate_peer(&peer_id, now);
            let methods = build_allowed_methods(&decision, &guard);
            (decision, methods)
        };

        if let AccessDecision::Denied { reason } = decision {
            let _ = transport
                .send_control(&ControlMessage::AuthResult {
                    accepted: false,
                    reason: Some(reason.clone()),
                    granted_mode: AccessMode::ViewOnly,
                })
                .await;
            let _ = transport
                .close("access denied", deadline.as_instant())
                .await;
            return Err(AppError::PermissionDenied(reason));
        }

        let hello = match recv_control_with_deadline(&transport, deadline).await? {
            ControlMessage::Hello(hello) => hello,
            other => {
                let _ = transport
                    .close("unexpected hello", deadline.as_instant())
                    .await;
                return Err(AppError::Transport(format!("期望 Hello，收到 {other:?}")));
            }
        };

        if hello.protocol_version != PROTOCOL_VERSION {
            let _ = transport
                .send_control(&ControlMessage::AuthResult {
                    accepted: false,
                    reason: Some(format!(
                        "协议版本不兼容：主机 v{PROTOCOL_VERSION}，客户端 v{}",
                        hello.protocol_version
                    )),
                    granted_mode: AccessMode::ViewOnly,
                })
                .await;
            let _ = transport
                .close("version mismatch", deadline.as_instant())
                .await;
            return Err(AppError::AuthFailed("协议版本不兼容".to_owned()));
        }

        let nonce = generate_challenge_nonce();
        send_control_with_deadline(
            &transport,
            &ControlMessage::AuthChallenge {
                nonce,
                methods: methods.clone(),
            },
            deadline,
        )
        .await?;

        let proof = match recv_control_with_deadline(&transport, deadline).await? {
            ControlMessage::AuthResponse(proof) => proof,
            other => {
                let _ = transport
                    .close("unexpected auth", deadline.as_instant())
                    .await;
                return Err(AppError::AuthFailed(format!(
                    "期望 AuthResponse，收到 {other:?}"
                )));
            }
        };

        let (verified, granted_mode, displays, host_caps, default_profile) = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let method_allowed = methods.contains(&proof.method);
            let ok = method_allowed
                && self.verifier.verify_proof(
                    &peer_id,
                    &nonce,
                    &proof,
                    guard.temporary_pin.as_ref(),
                    guard.unattended_secret.as_deref(),
                    now,
                );
            if !ok {
                let policy_snapshot = guard.policy.clone();
                guard
                    .brute_force
                    .record_failure(&peer_id, &policy_snapshot, now);
                (
                    false,
                    AccessMode::ViewOnly,
                    Vec::new(),
                    guard.config.capabilities.clone(),
                    guard.config.default_profile.clone(),
                )
            } else {
                guard.brute_force.record_success(&peer_id);
                if proof.method == AuthMethod::TemporaryPin
                    && let Some(pin) = guard.temporary_pin.as_mut()
                {
                    let code = pin.code().to_owned();
                    let _ = pin.verify_and_consume(&code, now);
                }
                let max_mode = match decision {
                    AccessDecision::TrustedDirect { granted_mode } => granted_mode,
                    AccessDecision::RequireAuthentication { max_mode, .. } => max_mode,
                    AccessDecision::Denied { .. } => AccessMode::ViewOnly,
                };
                let granted = guard
                    .policy
                    .resolve_granted_mode(hello.requested_mode, max_mode);
                (
                    true,
                    granted,
                    guard.config.displays.clone(),
                    guard.config.capabilities.clone(),
                    guard.config.default_profile.clone(),
                )
            }
        };

        if !verified {
            let _ = send_control_with_deadline(
                &transport,
                &ControlMessage::AuthResult {
                    accepted: false,
                    reason: Some("凭据错误或临时 PIN 已过期".to_owned()),
                    granted_mode: AccessMode::ViewOnly,
                },
                deadline,
            )
            .await;
            let _ = transport.close("auth failed", deadline.as_instant()).await;
            return Err(AppError::AuthFailed("凭据错误或临时 PIN 已过期".to_owned()));
        }

        send_control_with_deadline(
            &transport,
            &ControlMessage::AuthResult {
                accepted: true,
                reason: None,
                granted_mode,
            },
            deadline,
        )
        .await?;

        let requested_profile = match recv_control_with_deadline(&transport, deadline).await? {
            ControlMessage::UpdateProfile(profile) => {
                profile.validate()?;
                profile
            }
            _ => default_profile,
        };

        let negotiated = negotiate_stream_parameters(
            &requested_profile,
            &hello.capabilities,
            &host_caps,
            &displays,
        );

        send_control_with_deadline(
            &transport,
            &ControlMessage::DisplayTopology(displays),
            deadline,
        )
        .await?;
        send_control_with_deadline(
            &transport,
            &ControlMessage::NegotiateStream(negotiated.clone()),
            deadline,
        )
        .await?;

        let record = HostSessionRecord {
            session_id: SessionId::new(),
            peer_endpoint: peer_id,
            granted_mode,
            active_display_id: negotiated.display_id,
            negotiated,
            accepted_at: now,
        };

        let mut guard = self.state.lock().expect("host state mutex poisoned");
        guard.sessions.insert(
            record.session_id,
            ActiveHostSession {
                record: record.clone(),
                transport,
                virtual_display: None,
            },
        );
        Ok(record)
    }

    /// 处理已建链会话的可靠控制消息：在被控端再次强制校验 `ViewOnly` 权限边界，不信任客户端自律。
    pub fn handle_control_message(
        &self,
        session_id: SessionId,
        message: &ControlMessage,
        input_injector: &mut dyn InputInjector,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let entry = guard
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;

        match message {
            ControlMessage::InputReliable(event) => {
                if entry.record.granted_mode == AccessMode::ViewOnly {
                    return Err(AppError::PermissionDenied(
                        "观看模式会话禁止向被控端注入输入事件".to_owned(),
                    ));
                }
                input_injector.inject_reliable(event)
            }
            ControlMessage::SwitchDisplay { display_id } => {
                entry.record.active_display_id = *display_id;
                Ok(())
            }
            ControlMessage::RequestVirtualDisplay {
                width,
                height,
                refresh_hz,
                make_primary,
            } => {
                if entry.record.granted_mode == AccessMode::ViewOnly {
                    return Err(AppError::PermissionDenied(
                        "观看模式会话禁止变更远端显示器拓扑".to_owned(),
                    ));
                }
                let port = self.virtual_display_port.as_ref().ok_or_else(|| {
                    AppError::InvalidState("当前主机未启用虚拟显示器能力".to_owned())
                })?;
                let handle = port.create_or_activate(VirtualDisplaySpec {
                    width: *width,
                    height: *height,
                    refresh_hz: *refresh_hz,
                    make_primary: *make_primary,
                })?;
                entry.record.active_display_id = handle.display_id;
                entry.virtual_display = Some(handle);
                Ok(())
            }
            ControlMessage::RestoreDisplays => {
                if let (Some(port), Some(handle)) = (
                    self.virtual_display_port.as_ref(),
                    entry.virtual_display.take(),
                ) {
                    port.restore_physical_topology(&handle)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// 按统一绝对截止时间关闭所有活跃入站连接，并无条件还原所有已激活虚拟显示器拓扑。
    pub async fn shutdown_all(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        let drained: Vec<ActiveHostSession> = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            guard.sessions.drain().map(|(_, value)| value).collect()
        };

        for session in drained {
            let _ = session
                .transport
                .close("host shutting down", deadline.as_instant())
                .await;
            if let (Some(port), Some(handle)) =
                (self.virtual_display_port.as_ref(), session.virtual_display)
            {
                let _ = port.restore_physical_topology(&handle);
            }
        }

        if let Some(port) = self.virtual_display_port.as_ref() {
            port.restore_all()?;
        }
        Ok(())
    }
}

/// 根据准入决策与当前可用凭据组装允许的鉴权方式列表。
fn build_allowed_methods(decision: &AccessDecision, state: &HostInternalState) -> Vec<AuthMethod> {
    let mut methods = Vec::new();
    if matches!(decision, AccessDecision::TrustedDirect { .. }) {
        methods.push(AuthMethod::TrustedPeerKey);
    }
    if state.temporary_pin.is_some() {
        methods.push(AuthMethod::TemporaryPin);
    }
    if state.policy.allow_unattended && state.unattended_secret.is_some() {
        methods.push(AuthMethod::UnattendedPassword);
    }
    methods
}
