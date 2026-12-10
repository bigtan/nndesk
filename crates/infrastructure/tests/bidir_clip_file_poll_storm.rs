//! Wave 4 复审回归：本地复制文件（`CF_HDROP`，无文本/图像）后同一轮询周期交替调用
//! `poll_changed_files()` / `poll_changed()` / `read()`，文件供给只上报一次，绝不每拍无限重发。
//!
//! @author kongweiguang

use std::{path::PathBuf, sync::Arc};

use nndesk_application::ports::system::{ClipboardPayload, ClipboardPort};
use nndesk_infrastructure::platform::clipboard::{
    ClipboardBackend, MemoryClipboardBackend, SystemClipboardPort,
};

/// 构造“本地复制文件”剪贴板场景：无文本/图像载荷、存在非载荷格式、含指定文件列表；`seq == 0` 表示平台无序列号。
fn local_file_copy_port(
    files: Vec<PathBuf>,
    seq: u64,
) -> (Arc<MemoryClipboardBackend>, SystemClipboardPort) {
    let backend = Arc::new(MemoryClipboardBackend::new());
    backend.simulate_local_copy(None).expect("clear payload");
    backend.simulate_non_payload_format(true);
    backend.simulate_local_file_copy(files).expect("copy files");
    if seq != 0 {
        backend.simulate_change_sequence(seq);
    }
    let dyn_backend: Arc<dyn ClipboardBackend> = backend.clone();
    (backend, SystemClipboardPort::with_backend(dyn_backend))
}

/// 交替轮询文本/图像与文件通道若干轮，断言文件通道始终不再重复上报。
async fn assert_no_repeat_file_emit(port: &SystemClipboardPort, rounds: usize) {
    for round in 0..rounds {
        assert_eq!(port.poll_changed().await.expect("poll text"), None);
        assert_eq!(port.read().await.expect("read text"), None);
        assert_eq!(
            port.poll_changed_files().expect("poll files"),
            None,
            "第 {round} 轮不得重复上报同一批本地文件"
        );
    }
}

#[tokio::test]
async fn local_file_copy_emits_once_across_interleaved_polls_without_os_sequence() {
    let files = vec![PathBuf::from("D:\\Docs\\a.pdf")];
    let (_backend, port) = local_file_copy_port(files.clone(), 0);

    assert_eq!(port.poll_changed_files().expect("first"), Some(files));
    assert_no_repeat_file_emit(&port, 6).await;
}

#[tokio::test]
async fn local_file_copy_uses_independent_file_cursor_and_reemits_only_on_real_user_actions() {
    let a = vec![PathBuf::from("D:\\Docs\\a.pdf")];
    let b = vec![PathBuf::from("D:\\Docs\\b.pdf")];
    let (backend, port) = local_file_copy_port(a.clone(), 700);

    assert_eq!(port.poll_changed_files().expect("emit a"), Some(a.clone()));
    assert_no_repeat_file_emit(&port, 4).await;

    // 用户复制另一批文件：序列号推进，正常上报
    backend.simulate_local_file_copy(b.clone()).expect("copy b");
    backend.simulate_change_sequence(701);
    assert_eq!(port.poll_changed_files().expect("emit b"), Some(b));
    assert_no_repeat_file_emit(&port, 2).await;

    // 用户改复制文本（文件列表消失）后再次复制 a：属于新的用户动作，必须重新上报
    backend
        .simulate_local_file_copy(Vec::new())
        .expect("clear files");
    backend.simulate_non_payload_format(false);
    backend
        .simulate_local_copy(Some(ClipboardPayload::Text("plain".to_owned())))
        .expect("copy text");
    backend.simulate_change_sequence(702);
    assert_eq!(port.poll_changed_files().expect("text only"), None);

    backend.simulate_local_copy(None).expect("clear text");
    backend.simulate_non_payload_format(true);
    backend
        .simulate_local_file_copy(a.clone())
        .expect("copy a again");
    backend.simulate_change_sequence(703);
    assert_eq!(port.poll_changed_files().expect("re-emit a"), Some(a));
    assert_no_repeat_file_emit(&port, 2).await;
}
