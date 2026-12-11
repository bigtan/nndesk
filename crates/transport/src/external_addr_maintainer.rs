//! 周期刷新公网映射诊断；只有端口保持的出口轮换才可改写 Iroh 通告。
//!
//! @author kongweiguang

use std::{future::Future, net::SocketAddr, time::Duration};

use iroh::Endpoint;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::stun::{StunTopologyProbe, probe_stun_holding_socket_with_custom};

pub(crate) struct ExternalAddrMaintainer {
    cached: watch::Receiver<StunTopologyProbe>,
    pub(crate) cancel: CancellationToken,
}

impl ExternalAddrMaintainer {
    /// 每代端点独占缓存与取消令牌，使热切换后正在返回的旧样本无法污染新端点。
    pub(crate) fn new(
        endpoint: &Endpoint,
        initial: StunTopologyProbe,
        extras: &[SocketAddr],
        enabled: bool,
    ) -> Self {
        let (sender, cached) = watch::channel(initial);
        let cancel = CancellationToken::new();
        if enabled {
            let extras = extras.to_vec();
            tokio::spawn(run_external_addr_maintainer(
                endpoint.clone(),
                sender,
                Duration::from_secs(60),
                cancel.clone(),
                move || {
                    let extras = extras.clone();
                    async move {
                        probe_stun_holding_socket_with_custom(&extras)
                            .await
                            .map(|(_, probe)| probe)
                            .unwrap_or_default()
                    }
                },
            ));
        }
        Self { cached, cancel }
    }

    /// 读取同一轮完整快照，防止混用不同轮次的拓扑和端口。
    pub(crate) fn snapshot(&self) -> StunTopologyProbe {
        self.cached.borrow().clone()
    }
}

impl Drop for ExternalAddrMaintainer {
    /// 宿主释放或替换端点时唤醒定时器及尚未结束的网络探测。
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// 缓存所有探测结果，但仅跟踪本任务拥有的通告；临时套接字上翻译过的端口不能推广到 Iroh。
pub async fn run_external_addr_maintainer<F: Future<Output = StunTopologyProbe>>(
    endpoint: Endpoint,
    cache: watch::Sender<StunTopologyProbe>,
    period: Duration,
    cancel: CancellationToken,
    mut probe: impl FnMut() -> F,
) {
    let bound = endpoint
        .bound_sockets()
        .into_iter()
        .find(SocketAddr::is_ipv4);
    let mut known_ip = cache.borrow().external_addr.map(|addr| addr.ip());
    let mut published = {
        let initial = cache.borrow();
        if bound.is_some_and(|addr| initial.local_port == addr.port()) {
            initial.predicted_external_addrs()
        } else if initial.port_preserved
            && let Some(bound) = bound
        {
            initial
                .external_addr
                .map(|addr| SocketAddr::new(addr.ip(), bound.port()))
                .into_iter()
                .collect()
        } else {
            Vec::new()
        }
    };
    loop {
        let sample = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            sample = async { tokio::time::sleep(period).await; probe().await } => sample,
        };
        if sample.port_preserved
            && let Some(mapped) = sample.external_addr.filter(SocketAddr::is_ipv4)
            && Some(mapped.ip()) != known_ip
            && let Some(bound) = endpoint
                .bound_sockets()
                .into_iter()
                .find(SocketAddr::is_ipv4)
        {
            let next = SocketAddr::new(mapped.ip(), bound.port());
            endpoint.add_external_addr(next).await;
            for old in published.drain(..) {
                endpoint.remove_external_addr(&old).await;
            }
            published.push(next);
            known_ip = Some(mapped.ip());
        }
        cache.send_replace(sample);
    }
}
