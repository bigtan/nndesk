//! 单会话升级状态机。自动轮次受限，手动请求直接唤醒等待中的 actor。@author kongweiguang

use crate::{
    multiplexer::IrohPeerTransport,
    multiplexer_sidecar::SidecarMux,
    p2p_upgrade_round::{RoundContext, nonce, receive, signal},
    quic_adapter::QuicConn,
    stats::{ConnectionStatsTracker, inspect_connection_path},
};
use nndesk_application::{
    AppError,
    ports::transport::{PeerConnectionStats, PeerTransport},
};
use nndesk_domain::{P2pUpgradePhase, TransportPathKind};
use nndesk_protocol::{FEAT_OOB_P2P_UPGRADE, P2pUpgradeMessage as Signal, PunchMode};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::mpsc, time::Instant};

#[derive(Clone, Debug)]
pub struct OobUpgradeTimingConfig {
    /// 仅隔离环回端点可模拟中继触发条件，生产路径始终查询 Iroh。
    pub exercise_loopback_relay: bool,
    pub initial_delay: Duration,
    pub backoff: [Duration; 3],
}
impl Default for OobUpgradeTimingConfig {
    /// 让出 Iroh 的首轮原生 QNT，随后最多追加三次重试。
    fn default() -> Self {
        Self {
            exercise_loopback_relay: false,
            initial_delay: Duration::from_millis(4500),
            backoff: [20, 60, 180].map(Duration::from_secs),
        }
    }
}
#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Idle,
    Probing,
    Handshaking,
    ActiveDirect,
    Cooldown,
}
struct State {
    stage: Mutex<Stage>,
    enabled: AtomicBool,
}
enum Start {
    Manual,
    Offer(Signal),
}
pub(crate) struct P2pUpgradeController {
    state: Arc<State>,
    start: mpsc::Sender<Start>,
    signals: mpsc::Sender<Signal>,
    initiator: bool,
    force: bool,
    policy: tokio::sync::watch::Sender<bool>,
    mux: Arc<SidecarMux>,
}

impl P2pUpgradeController {
    /// 在端点生成会话时捕获身份与策略，演员生命周期受主连接关闭令牌约束。
    pub(crate) fn start(
        mux: Arc<SidecarMux>,
        ctx: RoundContext,
        initiator: bool,
        force: bool,
        timing: OobUpgradeTimingConfig,
    ) -> Self {
        let (start, mut starts) = mpsc::channel(1);
        let (signals, mut rx) = mpsc::channel(16);
        let (policy, mut policy_rx) = tokio::sync::watch::channel(force);
        let state = Arc::new(State {
            stage: Mutex::new(Stage::Idle),
            enabled: AtomicBool::new(false),
        });
        let actor = state.clone();
        let session = mux.clone();
        tokio::spawn(async move {
            let run = async {
                let mut attempts = 0usize;
                let mut failures = 0usize;
                let mut next = Instant::now() + timing.initial_delay;
                loop {
                    let offer = tokio::select! {
                        request=starts.recv()=>match request {Some(Start::Manual)=>None,Some(Start::Offer(msg))=>Some(msg),None=>break},
                        _=tokio::time::sleep_until(next),if initiator && !force && attempts<4=>{
                            let mut stage=actor.stage.lock().unwrap();
                            let relay = (ctx.loopback && timing.exercise_loopback_relay) || inspect_connection_path(&session.primary).path_kind==TransportPathKind::Relay;
                            if *policy_rx.borrow() || !actor.enabled.load(Ordering::Acquire) || !matches!(*stage,Stage::Idle|Stage::Cooldown) || !relay {
                                next=Instant::now()+Duration::from_millis(250);continue;
                            }
                            *stage=Stage::Probing;attempts+=1;None
                        }
                    };
                    let id = offer
                        .as_ref()
                        .map(nonce)
                        .unwrap_or_else(|| uuid::Uuid::new_v4().as_u128() as u64);
                    let mode = match &offer {
                        Some(Signal::Offer { punch_mode, .. }) => *punch_mode,
                        _ if failures > 0 && ctx.symmetric.load(Ordering::Acquire) => {
                            if failures == 1 {
                                PunchMode::LinearStride
                            } else {
                                PunchMode::BirthdaySpray
                            }
                        }
                        _ => PunchMode::ConeDirect,
                    };
                    let round = async {
                        let sidecar = ctx
                            .establish(&session, &mut rx, id, mode, offer, || {
                                *actor.stage.lock().unwrap() = Stage::Handshaking;
                            })
                            .await?;
                        activate(&session, &actor, &mut rx, id, initiator, sidecar).await
                    };
                    let result = tokio::select! { biased;
                        _ = policy_rx.wait_for(|forced|*forced) => Err(AppError::Cancelled("已切换为强制中继".into())),
                        result = round => result,
                    };
                    if let (_, QuicConn::Noq(conn)) = session.route.snapshot() {
                        conn.close(0u32.into(), b"force relay");
                        session.switch(QuicConn::Iroh(session.primary.clone()));
                    }
                    *actor.stage.lock().unwrap() = Stage::Cooldown;
                    if let Err(err) = session
                        .writer
                        .submit(crate::control_writer::WriteOp::Failback(id))
                        .await
                    {
                        tracing::warn!(%err,"无法恢复主控制流");
                        break;
                    }
                    if let Err(err) = result {
                        tracing::debug!(%err,"带外升级轮次结束");
                        failures += 1;
                        let _ = signal(
                            &session,
                            Signal::Abort {
                                session_nonce: id,
                                reason: "升级轮次结束".into(),
                            },
                        )
                        .await;
                    }
                    next = Instant::now() + timing.backoff[attempts.saturating_sub(1).min(2)];
                }
            };
            tokio::select! {_=run=>(),_=session.cancel.cancelled()=>(),_=session.primary.closed()=>()}
            if let (_, QuicConn::Noq(conn)) = session.route.snapshot() {
                conn.close(0u32.into(), b"primary closed");
            }
            *actor.stage.lock().unwrap() = Stage::Idle;
        });
        Self {
            state,
            start,
            signals,
            initiator,
            force,
            policy,
            mux,
        }
    }
    /// 暴露领域层稳定的四态投影。
    pub(crate) fn phase(&self) -> P2pUpgradePhase {
        match *self.state.stage.lock().unwrap() {
            Stage::Idle => P2pUpgradePhase::Idle,
            Stage::Probing | Stage::Handshaking => P2pUpgradePhase::Probing,
            Stage::ActiveDirect => P2pUpgradePhase::UpgradedDirect,
            Stage::Cooldown => P2pUpgradePhase::Cooldown,
        }
    }
    /// 能力、连接存活与阶段在预留轮次时共同检查。
    fn reserve(&self, start: Start) -> bool {
        let mut stage = self.state.stage.lock().unwrap();
        if self.force
            || *self.policy.borrow()
            || !self.state.enabled.load(Ordering::Acquire)
            || self.mux.cancel.is_cancelled()
            || self.mux.primary.close_reason().is_some()
            || !matches!(*stage, Stage::Idle | Stage::Cooldown)
        {
            return false;
        }
        if self.start.try_send(start).is_err() {
            return false;
        }
        *stage = Stage::Probing;
        true
    }
    /// 只有主动端允许人工触发。
    pub(crate) fn trigger(&self) -> bool {
        self.initiator && self.reserve(Start::Manual)
    }
    /// 初始强制中继是拨号约束，远端消息不能覆盖；运行时附加约束由 watch 唤醒。
    pub(crate) fn force_relay(&self, enabled: bool) {
        self.policy.send_replace(self.force || enabled);
    }
}

/// 被动端回送主动端的同一切换代次；两侧均消费主流栅栏后才交付直连业务。
async fn activate(
    session: &SidecarMux,
    state: &State,
    rx: &mut mpsc::Receiver<Signal>,
    id: u64,
    initiator: bool,
    sidecar: (
        Arc<crate::oob_quic_sidecar::DirectQuicSidecar>,
        noq::SendStream,
        noq::RecvStream,
    ),
) -> Result<(), AppError> {
    let (sidecar, stream, recv) = sidecar;
    let connection = sidecar.connection().clone();
    let epoch = if initiator {
        (session.route.snapshot().0 + 1) as u32
    } else {
        marker(rx, id).await?
    };
    session
        .writer
        .submit(crate::control_writer::WriteOp::Cutover {
            nonce: id,
            epoch,
            stream,
            connection: connection.clone(),
        })
        .await?;
    if initiator && marker(rx, id).await? != epoch {
        return Err(AppError::InvalidState("切换代次不匹配".into()));
    }
    let local_epoch = session.switch(QuicConn::Noq(connection.clone()));
    *state.stage.lock().unwrap() = Stage::ActiveDirect;
    session.serve(connection, local_epoch, id, recv).await;
    sidecar.connection().close(0u32.into(), b"failback");
    session.switch(QuicConn::Iroh(session.primary.clone()));
    tokio::spawn(async move { sidecar.close(b"failback").await });
    Ok(())
}

/// 同一主控制流上的消息类型和轮号必须同时匹配。
async fn marker(rx: &mut mpsc::Receiver<Signal>, id: u64) -> Result<u32, AppError> {
    match receive(rx, id).await? {
        Signal::DirectSwitchReady { switch_epoch, .. } => Ok(switch_epoch),
        _ => Err(AppError::InvalidState("缺少主流切换栅栏".into())),
    }
}

impl IrohPeerTransport {
    /// 端点已绑定本地策略，此处仅启用对端实际通告的能力。
    pub fn configure_p2p_upgrade(&self, bits: u64) {
        if let Some(actor) = &self.upgrade {
            actor
                .state
                .enabled
                .store(bits & FEAT_OOB_P2P_UPGRADE != 0, Ordering::Release);
        }
    }
    /// 业务接收泵只投递信令，网络等待完全由单飞 actor 持有。
    pub fn handle_p2p_upgrade_signal(&self, msg: Signal) {
        if let Some(actor) = &self.upgrade
            && actor.state.enabled.load(Ordering::Acquire)
            && !actor.force
        {
            if matches!(msg, Signal::Offer { .. }) {
                if !actor.initiator {
                    actor.reserve(Start::Offer(msg));
                }
            } else if matches!(actor.phase(), P2pUpgradePhase::Probing) {
                let _ = actor.signals.try_send(msg);
            }
        }
    }
    /// 只关闭直连，供链路复位与运行态验证共用。
    pub fn close_direct_path(&self) -> bool {
        if let (_, QuicConn::Noq(conn)) = self.mux.route.snapshot() {
            conn.close(0u32.into(), b"reset direct path");
            true
        } else {
            false
        }
    }
    /// 采样路由、阶段来自当前会话，供 HUD 与 ABR 共用。
    pub(crate) fn sample_active(
        &self,
        tracker: &mut ConnectionStatsTracker,
    ) -> PeerConnectionStats {
        let (epoch, conn) = self.mux.route.snapshot();
        let mut stats = tracker.sample_route(&conn, epoch);
        stats.p2p_upgrade_phase = self.p2p_upgrade_phase();
        stats
    }
}
