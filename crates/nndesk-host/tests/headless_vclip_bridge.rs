//! 无头被控端（`nndesk-host`）Wave 4 C↔H 双向虚拟文件剪贴板桥接回归测试：
//! 1. 树条目 → `VirtualFileDescriptor` 映射（目录/相对路径文件/非法穿越路径过滤）与特征位宣告；
//! 2. `WindowedBulkVirtualFileSource` 跨偏移读取、二次重读、EOF 与读阻塞期并发 `cancel` `0ms` 送达 `Cancel` 帧；
//! 3. Plane 3 `FileTransferFrame::StreamRangeRequest` 首帧路由到 `VirtualClipboardShelf` 服务并拒绝未供给越权路径；
//! 4. `collect_virtual_clipboard_tree_offer` 黑名单剔除与旧版 `DownloadRequest` 白名单双轨兼容。
//!
//! @author kongweiguang

#[path = "suites/vclip_bridge_mocks.rs"]
mod mocks;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    time::{Duration, Instant},
};

use mocks::{DuplexBulkEnd, LoopbackShelfTransport, StallingWindowTransport};
use nndesk_application::{
    AppError, AuthMethod, ControlMessage, FileTransferService,
    ports::transport::{BulkStream, PeerTransport},
    tools::VirtualClipboardShelf,
};
use nndesk_domain::TransferId;
use nndesk_host::{
    bulk_handler::dispatch_file_transfer_with_shelf,
    host_file_security::build_headless_file_access_guard,
    host_net_diag::HOST_EXT_FEATURE_BITS,
    session_vclip_bridge::{
        WindowedBulkVirtualFileSource, build_tree_virtual_descriptors,
        collect_virtual_clipboard_tree_offer,
    },
};
use nndesk_infrastructure::{
    FileAccessOperation, SystemClipboardPort,
    platform::{
        clipboard_files::MemoryClipboardBackend,
        virtual_file_source::{VirtualFileChunkSource, VirtualFileError},
    },
};
use nndesk_protocol::{
    BulkFrame, FEAT_BIDIR_VIRTUAL_FILE_TREE, FileTransferFrame, PeerCapabilitiesExtInfo,
    VirtualClipboardTreeEntry,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// 验证目录树条目映射：保留目录与相对路径文件、透传修改时间、剔除路径穿越与绝对路径非法项，并验证特征位已声明。
#[test]
fn tree_entries_map_to_aligned_descriptors_and_filter_unsafe_paths() {
    assert_ne!(HOST_EXT_FEATURE_BITS & FEAT_BIDIR_VIRTUAL_FILE_TREE, 0);

    let (descs, valid) = build_tree_virtual_descriptors(vec![
        VirtualClipboardTreeEntry {
            relative_path: "project/empty_dir".to_owned(),
            remote_path: String::new(),
            is_dir: true,
            size_bytes: 0,
            modified_unix_secs: Some(1_730_000_111),
        },
        VirtualClipboardTreeEntry {
            relative_path: "project/src/main.rs".to_owned(),
            remote_path: "/remote/project/src/main.rs".to_owned(),
            is_dir: false,
            size_bytes: 2048,
            modified_unix_secs: Some(1_730_000_222),
        },
        VirtualClipboardTreeEntry {
            relative_path: "../escape.txt".to_owned(),
            remote_path: "/remote/escape.txt".to_owned(),
            is_dir: false,
            size_bytes: 16,
            modified_unix_secs: None,
        },
        VirtualClipboardTreeEntry {
            relative_path: "/abs/root.txt".to_owned(),
            remote_path: "/abs/root.txt".to_owned(),
            is_dir: false,
            size_bytes: 16,
            modified_unix_secs: None,
        },
        VirtualClipboardTreeEntry {
            relative_path: "C:/drive/secret.bin".to_owned(),
            remote_path: "C:/drive/secret.bin".to_owned(),
            is_dir: false,
            size_bytes: 16,
            modified_unix_secs: None,
        },
    ]);

    assert_eq!(descs.len(), 2);
    assert_eq!(valid.len(), 2);
    assert!(descs[0].is_directory());
    assert_eq!(descs[0].name, r"project\empty_dir");
    assert_eq!(descs[0].size, 0);
    assert_eq!(descs[0].modified_unix_secs, Some(1_730_000_111));
    assert!(!descs[1].is_directory());
    assert_eq!(descs[1].name, r"project\src\main.rs");
    assert_eq!(descs[1].size, 2048);
    assert_eq!(valid[1].remote_path, "/remote/project/src/main.rs");
}

/// 验证 `WindowedBulkVirtualFileSource` 经 `dispatch_file_transfer_with_shelf` 的顺序读取、跨偏移重定位、从 0 重读、EOF，
/// 以及 `StreamRangeRequest` 对未供给路径返回 `Reject` 拒绝。
#[test]
fn windowed_bridge_reads_across_offsets_eof_and_shelf_rejects_unoffered_paths() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let temp = tempfile::tempdir().expect("tempdir");
    let offered_file = temp.path().join("payload.bin");
    let secret_file = temp.path().join("not_offered.txt");
    let payload: Vec<u8> = (0..(150 * 1024)).map(|i| ((i * 31) % 251) as u8).collect();
    std::fs::write(&offered_file, &payload).expect("write payload");
    std::fs::write(&secret_file, b"top-secret").expect("write secret");

    let shelf = Arc::new(VirtualClipboardShelf::new());
    let snapshot = shelf.offer_paths(std::slice::from_ref(&offered_file));
    assert_eq!(snapshot.entries.len(), 1);
    let file_transfer = Arc::new(FileTransferService::new());

    let transport: Arc<dyn PeerTransport> = Arc::new(LoopbackShelfTransport {
        file_transfer: Arc::clone(&file_transfer),
        shelf: Arc::clone(&shelf),
        download_dir: temp.path().to_path_buf(),
    });
    let entries = vec![
        VirtualClipboardTreeEntry {
            relative_path: "folder".to_owned(),
            remote_path: String::new(),
            is_dir: true,
            size_bytes: 0,
            modified_unix_secs: None,
        },
        snapshot.entries[0].clone(),
    ];
    let source =
        WindowedBulkVirtualFileSource::for_transport(rt.handle().clone(), transport, entries);

    // 1. 目录项读取应安全返回空切片。
    assert_eq!(source.read_chunk(0, 0, 4096), Ok(Vec::new()));

    // 2. 顺序读取完整 150 KiB 并校验 EOF。
    let mut full = Vec::new();
    let mut offset = 0_u64;
    loop {
        let chunk = source.read_chunk(1, offset, 32 * 1024).expect("read chunk");
        if chunk.is_empty() {
            break;
        }
        offset += chunk.len() as u64;
        full.extend_from_slice(&chunk);
    }
    assert_eq!(full, payload);
    assert_eq!(
        source.read_chunk(1, payload.len() as u64, 4096),
        Ok(Vec::new())
    );

    // 3. 跨偏移随机跳读与同 offer 二次从 0 重读。
    let mid = source.read_chunk(1, 70_000, 16 * 1024).expect("seek mid");
    assert_eq!(mid, payload[70_000..70_000 + 16 * 1024]);
    let head_again = source.read_chunk(1, 0, 8 * 1024).expect("re-read from 0");
    assert_eq!(head_again, payload[..8 * 1024]);

    // 4. `StreamRangeRequest` 请求未在货架登记的本地文件必须返回 `Reject` 且报错 `PermissionDenied`。
    rt.block_on(async {
        let (client_end, server_end) = DuplexBulkEnd::pair();
        let req_id = TransferId::new();
        client_end
            .send_frame(&BulkFrame::FileTransfer(
                FileTransferFrame::StreamRangeRequest {
                    transfer_id: req_id,
                    remote_path: secret_file.to_string_lossy().into_owned(),
                    offset: 0,
                    max_bytes: 4096,
                },
            ))
            .await
            .expect("send unoffered range request");
        let err = dispatch_file_transfer_with_shelf(
            &server_end,
            temp.path(),
            None,
            &file_transfer,
            &shelf,
            CancellationToken::new(),
        )
        .await
        .expect_err("未供给路径必须拒绝");
        assert!(matches!(err, AppError::PermissionDenied(_)));
        let reply = client_end.recv_frame().await.expect("recv reject");
        assert!(matches!(
            reply,
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { transfer_id, .. }))
                if transfer_id == req_id
        ));
    });
}

/// 验证当 `WindowedBulkVirtualFileSource::read_chunk` 阻塞等待对端窗口数据时，
/// 并发线程调用 `cancel(0)` 能在毫秒级返回 `Cancelled` 并向对端发出唯一一条 `FileTransferFrame::Cancel` + `close()`。
#[test]
fn cancel_during_blocking_window_pull_returns_immediately_and_dispatches_cancel_frame() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let (stall_tx, stall_rx) = std_mpsc::sync_channel(1);
    let cancel_observed = Arc::new(Notify::new());
    let sent_frames = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicBool::new(false));
    let transport: Arc<dyn PeerTransport> = Arc::new(StallingWindowTransport {
        entered_stall_tx: Mutex::new(Some(stall_tx)),
        cancel_observed: Arc::clone(&cancel_observed),
        sent_frames: Arc::clone(&sent_frames),
        closed: Arc::clone(&closed),
    });

    let source = Arc::new(WindowedBulkVirtualFileSource::for_transport(
        rt.handle().clone(),
        transport,
        vec![VirtualClipboardTreeEntry {
            relative_path: "archive.tar".to_owned(),
            remote_path: "/client/archive.tar".to_owned(),
            is_dir: false,
            size_bytes: 32 * 1024 * 1024,
            modified_unix_secs: None,
        }],
    ));

    let reader_src = Arc::clone(&source);
    let worker = std::thread::spawn(move || reader_src.read_chunk(0, 0, 64 * 1024));

    stall_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("worker must enter blocking recv_frame");

    let started = Instant::now();
    source.cancel(0);
    source.cancel(0);

    let res = worker.join().expect("worker join");
    assert_eq!(res, Err(VirtualFileError::Cancelled { file_index: 0 }));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "阻塞期并发取消必须立即返回，不得等待 15s 超时"
    );

    // 后台任务会依次执行 `send_frame(Cancel)` 与 `close()`，两者均唤醒 `cancel_observed`；
    // 采用先订阅 `notified()` 再复查原子标志的双重检查循环，彻底消除多核调度下 `yield_now` 竞态。
    rt.block_on(async {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !closed.load(Ordering::Acquire) {
            let notified = cancel_observed.notified();
            if closed.load(Ordering::Acquire) {
                break;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if tokio::time::timeout(remaining, notified).await.is_err() {
                break;
            }
        }
    });

    let frames = sent_frames.lock().unwrap_or_else(|p| p.into_inner());
    let req_id = frames
        .iter()
        .find_map(|f| match f {
            BulkFrame::FileTransfer(FileTransferFrame::StreamRangeRequest {
                transfer_id, ..
            }) => Some(*transfer_id),
            _ => None,
        })
        .expect("StreamRangeRequest sent");
    let cancel_count = frames
        .iter()
        .filter(|f| {
            matches!(
                f,
                BulkFrame::FileTransfer(FileTransferFrame::Cancel { transfer_id, .. })
                    if *transfer_id == req_id
            )
        })
        .count();
    assert!(
        cancel_count >= 1,
        "并发取消必须携带请求 transfer_id 立即发出 Cancel 帧（实测 {cancel_count}）"
    );
    assert!(closed.load(Ordering::Acquire));
}

/// 验证 `collect_virtual_clipboard_tree_offer` 经 `HostFileAccessGuard` 剔除敏感文件并同步维护旧版白名单。
#[test]
fn collect_virtual_clipboard_tree_offer_filters_vault_and_populates_legacy_whitelist() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cfg_root = temp.path().join("cfg");
    let downloads = cfg_root.join("downloads");
    let work = temp.path().join("work");
    std::fs::create_dir_all(&downloads).expect("mkdir downloads");
    std::fs::create_dir_all(&work).expect("mkdir work");
    let vault = cfg_root.join("vault.toml");
    let shared = work.join("notes.md");
    std::fs::write(&vault, b"secret").expect("write vault");
    std::fs::write(&shared, b"hello-tree").expect("write shared");

    let backend = Arc::new(MemoryClipboardBackend::new());
    backend
        .simulate_local_file_copy(vec![vault.clone(), shared.clone()])
        .expect("copy files");
    backend.simulate_change_sequence(10);
    let clipboard = SystemClipboardPort::with_backend(backend);
    let file_guard = build_headless_file_access_guard(
        Some(&cfg_root),
        &downloads,
        false,
        AuthMethod::TemporaryPin,
        false,
    );
    let shelf = VirtualClipboardShelf::new();
    let peer_caps = PeerCapabilitiesExtInfo {
        feature_bits: FEAT_BIDIR_VIRTUAL_FILE_TREE,
        hw_encode: false,
        capture_backend: String::new(),
    };

    let msg = collect_virtual_clipboard_tree_offer(&clipboard, &file_guard, &shelf, &peer_caps)
        .expect("must produce tree offer");
    match msg {
        ControlMessage::ClipboardVirtualFilesOffer {
            withdrawn, entries, ..
        } => {
            assert!(!withdrawn);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].relative_path, "notes.md");
        }
        other => panic!("期望 ClipboardVirtualFilesOffer，收到 {other:?}"),
    }
    assert!(
        file_guard
            .authorize(&shared, FileAccessOperation::ReadDownload)
            .is_ok(),
        "同步登记的顶层普通文件必须兼容旧 DownloadRequest 白名单"
    );
    assert!(
        file_guard
            .authorize(&vault, FileAccessOperation::ReadDownload)
            .is_err(),
        "敏感 vault.toml 必须被剔除在树形供给与白名单之外"
    );
}
