//! 会话代次防串扰与 `TokioTaskExecutor` 有界关闭协调器回归测试。
//!
//! @author kongweiguang

mod support;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, ApplicationTaskExecutor, ShutdownDeadline, TokioTaskExecutor,
    ViewerSessionOrchestrator,
};
use nndesk_domain::{
    AccessMode, DomainErrorCode, EndpointIdentity, SessionGeneration, StreamProfile,
    TelemetrySnapshot, TransportPathKind,
};
use support::MemoryEndpoint;

#[tokio::test]
async fn viewer_orchestrator_rejects_stale_generation_telemetry() {
    let viewer_id = EndpointIdentity::parse("nndesk_gen_viewer_0123456789").expect("valid");
    let host_id = EndpointIdentity::parse("nndesk_gen_host_0123456789").expect("valid");
    let (viewer_ep, _host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep,
        host_id,
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer");

    let current = viewer.snapshot().generation;
    let metrics = TelemetrySnapshot {
        path_kind: TransportPathKind::DirectLan,
        rtt_ms: 4,
        fps: 120.0,
        ..TelemetrySnapshot::default()
    };
    viewer
        .record_telemetry(current, metrics.clone())
        .expect("current generation accepted");

    let stale_err = viewer
        .record_telemetry(SessionGeneration(current.0 + 99), metrics)
        .expect_err("mismatched generation rejected");
    match stale_err {
        AppError::Domain(err) => assert_eq!(err.code(), DomainErrorCode::StaleGeneration),
        other => panic!("expected StaleGeneration, got {other:?}"),
    }
}

#[tokio::test]
async fn tokio_task_executor_cancels_and_reaps_tasks_within_shutdown_deadline() {
    let executor = TokioTaskExecutor::new(tokio::runtime::Handle::current());
    let dropped_flag = Arc::new(AtomicBool::new(false));
    let flag_clone = Arc::clone(&dropped_flag);
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();

    struct DropGuard(Arc<AtomicBool>);
    impl Drop for DropGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let handle = executor.spawn_boxed(
        "long-lived-worker",
        Box::pin(async move {
            let _guard = DropGuard(flag_clone);
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        }),
    );

    started_rx.await.expect("worker started");
    assert_eq!(handle.name(), "long-lived-worker");
    assert_eq!(executor.active_task_count(), 1);

    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
    executor
        .shutdown(deadline)
        .await
        .expect("bounded shutdown completes");

    assert_eq!(executor.active_task_count(), 0);
    assert!(handle.is_finished());
    assert!(dropped_flag.load(Ordering::SeqCst));
}
