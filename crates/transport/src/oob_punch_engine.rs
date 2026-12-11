//! 一轮探测由一个 future 独占全部 socket。读、写、限速与交接共享生命周期。
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::poll_fn,
    io,
    net::SocketAddr,
    task::Poll,
    time::Duration,
};

use nndesk_application::AppError;
use nndesk_protocol::{MAX_P2P_UPGRADE_CANDIDATES, PunchMode};
use tokio::{
    io::ReadBuf,
    net::UdpSocket,
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;

use crate::{
    oob_punch_wire::{
        BIRTHDAY_TARGETS, PACKET_LEN, PunchKind, STRIDE_WINDOW, build_birthday_target_ports,
        build_stride_targets, decode_punch_packet, derive_punch_key, encode_punch_packet,
    },
    udp_socket::{bind_resilient_udp_socket, is_transient_udp_recv_error, try_set_low_ttl},
};

const MAX_SOCKETS: usize = 128;
const MAX_RATE: u32 = 150;
const GRACE: Duration = Duration::from_millis(60);
// 协调端选定一条实测路径后才置位，解决多对端口同时命中时双端各自选胜的问题。
const NOMINATED: u16 = 1 << 15;
// 同一公网地址下可能收到自己的探测，以发起方向区分 NAT 回环与有效对端。
const FOLLOWER: u16 = 1 << 14;
type Path = (usize, SocketAddr);

pub struct OobPunchConfig {
    pub session_nonce: u64,
    pub local_id: String,
    pub remote_id: String,
    pub local_cert_sha256: [u8; 32],
    pub remote_cert_sha256: [u8; 32],
    pub mode: PunchMode,
    pub remote_candidates: Vec<SocketAddr>,
    pub remote_port_stride: Option<i32>,
    pub timeout: Duration,
    pub birthday_socket_count: usize,
    pub max_packets_per_sec: u32,
    pub enable_low_ttl_prewarm: bool,
}

impl Default for OobPunchConfig {
    /// 默认预算限制单轮持续时间与连接跟踪开销，身份和候选由本轮信令填充。
    fn default() -> Self {
        Self {
            session_nonce: 0,
            local_id: String::new(),
            remote_id: String::new(),
            local_cert_sha256: [0; 32],
            remote_cert_sha256: [0; 32],
            mode: PunchMode::ConeDirect,
            remote_candidates: Vec::new(),
            remote_port_stride: None,
            timeout: Duration::from_secs(3),
            birthday_socket_count: MAX_SOCKETS,
            max_packets_per_sec: MAX_RATE,
            enable_low_ttl_prewarm: true,
        }
    }
}

pub struct OobPunchSuccess {
    pub socket: std::net::UdpSocket,
    pub local_addr: SocketAddr,
    pub remote_addr: SocketAddr,
    pub rtt: Duration,
    pub mode: PunchMode,
}

/// 生日模式使用独立端口维持多个 NAT 映射，其他模式复用单端口。
pub async fn bind_punch_sockets(
    mode: PunchMode,
    birthday_count: usize,
    bind_v6: bool,
) -> Result<Vec<UdpSocket>, AppError> {
    let count = if mode == PunchMode::BirthdaySpray {
        birthday_count.clamp(1, MAX_SOCKETS)
    } else {
        1
    };
    let addr = if bind_v6 {
        SocketAddr::from(([0u16; 8], 0))
    } else {
        SocketAddr::from(([0u8; 4], 0))
    };
    let mut sockets = Vec::with_capacity(count);
    for _ in 0..count {
        sockets.push(bind_resilient_udp_socket(addr).await.map_err(transport)?);
    }
    Ok(sockets)
}

/// 保留系统错误文本供控制流诊断。
fn transport(error: io::Error) -> AppError {
    AppError::Transport(error.to_string())
}

/// 实测候选优先，各 IP 的预测端口按列交错，避免首个地址占满整轮预算。
fn targets(config: &OobPunchConfig) -> Vec<SocketAddr> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let mut predictions = Vec::new();
    let ports = build_birthday_target_ports(
        config.session_nonce,
        if config.mode == PunchMode::BirthdaySpray {
            BIRTHDAY_TARGETS
        } else {
            0
        },
    );
    for &base in &config.remote_candidates {
        if seen.insert(base) {
            result.push(base);
        }
        predictions.push(match config.mode {
            PunchMode::LinearStride => config
                .remote_port_stride
                .filter(|s| *s != 0)
                .map(|stride| build_stride_targets(base, stride, STRIDE_WINDOW))
                .unwrap_or_default(),
            PunchMode::BirthdaySpray => ports
                .iter()
                .map(|port| {
                    let mut addr = base;
                    addr.set_port(*port);
                    addr
                })
                .collect(),
            PunchMode::ConeDirect => Vec::new(),
        });
    }
    for column in 0..predictions.iter().map(Vec::len).max().unwrap_or(0) {
        for row in &predictions {
            if let Some(&addr) = row.get(column)
                && seen.insert(addr)
            {
                result.push(addr);
            }
        }
    }
    result
}

/// 借用 socket 注册同一个 waker，取消即解除所有读操作，无需后台任务或 Arc 回收。
async fn receive(
    sockets: &[UdpSocket],
    cursor: usize,
    bytes: &mut [u8],
) -> io::Result<(Path, usize)> {
    poll_fn(|cx| {
        for offset in 0..sockets.len() {
            let index = (cursor + offset) % sockets.len();
            let mut buffer = ReadBuf::new(bytes);
            match sockets[index].poll_recv_from(cx, &mut buffer) {
                Poll::Ready(result) => {
                    return Poll::Ready(result.map(|addr| ((index, addr), buffer.filled().len())));
                }
                Poll::Pending => (),
            }
        }
        Poll::Pending
    })
    .await
}

#[derive(Default)]
struct Evidence {
    samples: u8,
    rtt: Duration,
    saw_ping: bool,
    replied: bool,
}

/// 同一个序号只消费一次，限定路径与真实发送时间，拒绝重复或猜测的 Pong。
struct Attempt {
    leader: bool,
    focus: Option<Path>,
    observed: Option<Path>,
    replies: VecDeque<(Path, u16)>,
    pending: HashMap<(Path, u16), Instant>,
    evidence: HashMap<Path, Evidence>,
    winner: Option<(Path, Instant)>,
}

struct Scan {
    targets: Vec<SocketAddr>,
    ipv6: Vec<bool>,
    cursor: usize,
    warmed: Vec<bool>,
    retry: Option<Path>,
}

impl Scan {
    /// 先覆盖完整候选域，再轮换套接字相位，有限预算不会反复扫描同一段端口。
    fn next_path(&mut self) -> Result<Path, AppError> {
        let cycle = self.targets.len() * self.ipv6.len();
        for _ in 0..cycle {
            let column = self.cursor % self.targets.len();
            let index = (column + self.cursor / self.targets.len()) % self.ipv6.len();
            self.cursor = (self.cursor + 1) % cycle;
            let addr = self.targets[column];
            if self.ipv6[index] == addr.is_ipv6() {
                return Ok((index, addr));
            }
        }
        Err(AppError::InvalidState("候选与绑定地址族不匹配".into()))
    }
}

impl Attempt {
    /// Ping 只改变观察路径；多端口同时可达时由身份序较小的一端提名。
    fn on_ping(&mut self, path: Path, seq: u16) {
        if self.focus.is_some_and(|focus| focus != path) {
            return;
        }
        if self.leader || seq & NOMINATED != 0 {
            self.focus = Some(path);
        }
        self.observed = Some(path);
        self.evidence.entry(path).or_default().saw_ping = true;
        if self.replies.len() < 16 && !self.replies.contains(&(path, seq)) {
            self.replies.push_back((path, seq));
        }
    }

    /// 胜出后继续服务对端 60ms，保证最后一个 RTT 样本也能在对端闭合。
    fn on_pong(&mut self, path: Path, seq: u16, now: Instant) {
        let Some(sent) = self.pending.remove(&(path, seq)) else {
            return;
        };
        if self.focus.is_some_and(|focus| focus != path) {
            return;
        }
        let evidence = self.evidence.entry(path).or_default();
        evidence.samples = evidence.samples.saturating_add(1);
        evidence.rtt = now - sent;
        self.observed = Some(path);
        if self.leader {
            self.focus = Some(path);
        }
        if evidence.samples >= 2 && (self.focus == Some(path) || !evidence.saw_ping) {
            self.winner.get_or_insert((path, now + GRACE));
        }
    }

    /// 每次只安排一个等长数据报。连续 Ping 最多占用一半回包时隙，防止反探饿死。
    fn next_packet(
        &mut self,
        scan: &mut Scan,
        just_replied: bool,
        seq: &mut u16,
    ) -> Result<(Path, PunchKind, u16), AppError> {
        if !just_replied && let Some((path, number)) = self.replies.pop_front() {
            return Ok((path, PunchKind::Pong, number));
        }
        let path = match self.focus.or(self.observed).or_else(|| scan.retry.take()) {
            Some(path) => path,
            None => scan.next_path()?,
        };
        *seq = seq.wrapping_add(1) & !(NOMINATED | FOLLOWER);
        let direction = if self.leader { 0 } else { FOLLOWER };
        let nomination = if self.leader && self.focus.is_some() {
            NOMINATED
        } else {
            0
        };
        Ok((path, PunchKind::Ping, *seq | direction | nomination))
    }
}

/// 在统一截止时间内驱动整个轮次；调用方直接丢弃 future 也会同步释放所有 socket。
pub async fn execute_oob_punch(
    mut local_sockets: Vec<UdpSocket>,
    config: OobPunchConfig,
    cancel: CancellationToken,
) -> Result<OobPunchSuccess, AppError> {
    if local_sockets.is_empty()
        || local_sockets.len() > MAX_SOCKETS
        || config.remote_candidates.is_empty()
        || config.remote_candidates.len() > MAX_P2P_UPGRADE_CANDIDATES
        || config.local_id.is_empty()
        || config.remote_id.is_empty()
        || config.local_id == config.remote_id
        || config.local_cert_sha256 == [0; 32]
        || config.remote_cert_sha256 == [0; 32]
        || config.max_packets_per_sec == 0
        || config.remote_candidates.iter().any(|addr| {
            addr.port() == 0
                || addr.ip().is_unspecified()
                || addr.ip().is_multicast()
                || addr.ip() == std::net::Ipv4Addr::BROADCAST
        })
    {
        return Err(AppError::InvalidState("无效的打洞身份、候选或预算".into()));
    }
    let (path, rtt) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled("带外打洞".into())),
        result = tokio::time::timeout(config.timeout, drive(&local_sockets, &config)) => result.map_err(|_| AppError::Timeout("带外打洞".into()))??,
    };
    let socket = local_sockets
        .swap_remove(path.0)
        .into_std()
        .map_err(transport)?;
    drop(local_sockets);
    Ok(OobPunchSuccess {
        local_addr: socket.local_addr().map_err(transport)?,
        remote_addr: path.1,
        mode: config.mode,
        rtt,
        socket,
    })
}

/// 按实际发送时刻推进全局节拍；延迟调度不追赶积压，回复、反向探测和预热均占同一预算。
async fn drive(
    sockets: &[UdpSocket],
    config: &OobPunchConfig,
) -> Result<(Path, Duration), AppError> {
    let key = derive_punch_key(
        config.session_nonce,
        &config.local_id,
        &config.remote_id,
        &config.local_cert_sha256,
        &config.remote_cert_sha256,
    );
    let ipv6 = sockets
        .iter()
        .map(|socket| socket.local_addr().map(|addr| addr.is_ipv6()))
        .collect::<io::Result<Vec<_>>>()
        .map_err(transport)?;
    let interval = Duration::from_nanos(
        1_000_000_000u64.div_ceil(u64::from(config.max_packets_per_sec.min(MAX_RATE))),
    );
    let mut attempt = Attempt {
        leader: config.local_id < config.remote_id,
        focus: None,
        observed: None,
        replies: VecDeque::new(),
        pending: HashMap::new(),
        evidence: HashMap::new(),
        winner: None,
    };
    let mut scan = Scan {
        targets: targets(config),
        ipv6,
        cursor: 0,
        warmed: vec![false; sockets.len()],
        retry: None,
    };
    let mut next = Instant::now();
    let mut receive_cursor = 0;
    let mut seq = 0u16;
    let mut just_replied = false;
    let mut buffer = [0; PACKET_LEN + 1];
    loop {
        if let Some((path, until)) = attempt.winner
            && Instant::now() >= until
        {
            let evidence = &attempt.evidence[&path];
            if (!evidence.saw_ping || evidence.replied)
                && !attempt.replies.iter().any(|(queued, _)| *queued == path)
            {
                return Ok((path, evidence.rtt));
            }
        }
        tokio::select! {
            biased;
            _ = sleep_until(next) => {
                let (path, kind, number) = attempt.next_packet(&mut scan, just_replied, &mut seq)?;
                let socket = &sockets[path.0];
                let warm = config.enable_low_ttl_prewarm && config.mode != PunchMode::ConeDirect
                    && kind == PunchKind::Ping && !std::mem::replace(&mut scan.warmed[path.0], true)
                    && try_set_low_ttl(socket, 3);
                let packet = encode_punch_packet(kind, number, config.session_nonce, &key);
                let result = socket.send_to(&packet, path.1).await;
                if warm {
                    scan.retry = Some(path);
                    if !try_set_low_ttl(socket, 64) { tracing::debug!("带外预热后恢复跳数失败"); }
                }
                let now = Instant::now();
                just_replied = kind == PunchKind::Pong;
                next = now + interval;
                match result {
                    Ok(_) if kind == PunchKind::Ping => {
                        attempt.pending.retain(|_, sent| now.duration_since(*sent) <= Duration::from_secs(3));
                        attempt.pending.insert((path, number), now);
                    }
                    Ok(_) => attempt.evidence.entry(path).or_default().replied = true,
                    Err(err) if is_transient_udp_recv_error(&err) || matches!(err.kind(), io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable) => (),
                    Err(err) => return Err(transport(err)),
                }
            }
            result = receive(sockets, receive_cursor, &mut buffer) => {
                let (path, size) = match result {
                    Ok(value) => value,
                    Err(err) if is_transient_udp_recv_error(&err) || err.raw_os_error() == Some(10040) => continue,
                    Err(err) => return Err(transport(err)),
                };
                receive_cursor = (path.0 + 1) % sockets.len();
                if !config.remote_candidates.iter().any(|addr| addr.ip() == path.1.ip()) { continue; }
                if let Some(packet) = decode_punch_packet(&buffer[..size], config.session_nonce, &key) {
                    match packet.kind {
                        PunchKind::Ping if (packet.seq & FOLLOWER != 0) == attempt.leader => attempt.on_ping(path, packet.seq),
                        PunchKind::Ping => (),
                        PunchKind::Pong => attempt.on_pong(path, packet.seq, Instant::now()),
                    }
                }
            }
        }
    }
}
