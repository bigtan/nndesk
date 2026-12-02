//! 双向剪贴板同步适配器（基于 `arboard 3.7.0` + `image` PNG 编解码 + `blake3` 防回环抑制）。
//!
//! 治本设计要点：
//! - **专用长生命周期单线程持有唯一 `arboard::Clipboard` 实例**：彻底解决 Linux X11/Wayland
//!   （含 `wayland-data-control`）每次读写新建临时 `Clipboard::new()` 后立即 `Drop` 导致 selection owner
//!   退出、写入内容瞬间丢失的根因问题；对象 `Drop` 时发送退出指令并 `join` 后台线程，安全释放系统句柄；
//! - **统一 LF 换行与规范 BLAKE3 内容指纹**：文本在摘要计算与跨端读写前统一规范为 `\n`（LF），图像按解码后的
//!   `(width, height, RGBA8)` 像素矩阵计算摘要，避免 Windows `CRLF` / `CF_DIB` 重编码导致防回环失效；
//! - **1000ms 回环抑制窗口**：在远端写入后的 1000ms 保护期内，即使 X11/Wayland 剪贴板管理器出现短暂空读抖动，
//!   也保留远端写入指纹，防止抖动后的回弹内容被误判为本地新复制而回环广播。
//!
//! @author kongweiguang

use std::{
    borrow::Cow,
    io::Cursor,
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use image::{
    ExtendedColorType, ImageEncoder, ImageFormat, ImageReader, Limits, codecs::png::PngEncoder,
};
use nndesk_application::{
    AppError,
    ports::system::{ClipboardPayload, ClipboardPort},
};
use tokio::task;

use crate::error::InfraError;

/// 与协议控制帧上限保持一致（4 MiB），防止超大剪贴板对象引发 OOM。
const MAX_CLIPBOARD_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
const MAX_CLIPBOARD_IMAGE_EDGE: u32 = 8192;
const MAX_CLIPBOARD_IMAGE_PIXELS: usize = 16_777_216;
const TEXT_DIGEST_DOMAIN: &[u8] = b"nndesk:clipboard:text:v1:";
const IMAGE_DIGEST_DOMAIN: &[u8] = b"nndesk:clipboard:rgba:v1:";

/// 剪贴板远端写入后的默认回环抑制保护窗口（毫秒），覆盖 X11/Wayland 剪贴板管理器交接抖动。
pub const CLIPBOARD_LOOP_SUPPRESSION_WINDOW_MS: u64 = 1_000;

/// 剪贴板远端写入后的默认回环抑制保护时长（1000ms）。
pub const CLIPBOARD_LOOP_SUPPRESSION_WINDOW: Duration =
    Duration::from_millis(CLIPBOARD_LOOP_SUPPRESSION_WINDOW_MS);

/// 剪贴板底层平台读写抽象，便于生产使用长生命周期 `arboard` 工作线程、隔离测试注入确定性内存后端。
pub trait ClipboardBackend: Send + Sync {
    /// 读取底层剪贴板原始内容（文本或 PNG 图像）；剪贴板为空或非支持格式返回 `Ok(None)`。
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError>;

    /// 将文本或 PNG 图像写入底层剪贴板。
    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError>;
}

/// 专用剪贴板后台单线程内持有的单实例驱动抽象（无需 `Send`，确保全部平台句柄在同一线程创建与销毁）。
pub trait SingleThreadClipboardDriver {
    /// 读取当前底层剪贴板内容；无支持格式返回 `Ok(None)`。
    fn read(&mut self) -> Result<Option<ClipboardPayload>, InfraError>;

    /// 将载荷写入当前底层剪贴板，并在该实例存活期间维持 X11/Wayland selection ownership。
    fn write(&mut self, payload: &ClipboardPayload) -> Result<(), InfraError>;
}

/// 发送给专用剪贴板后台线程的同步请求消息。
enum WorkerCommand {
    Read {
        reply: mpsc::Sender<Result<Option<ClipboardPayload>, InfraError>>,
    },
    Write {
        payload: ClipboardPayload,
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    Shutdown,
}

/// 后台剪贴板工作线程句柄：持有发送端与线程 `JoinHandle`，用于优雅停机与确定性资源回收。
struct WorkerHandle {
    tx: Option<mpsc::Sender<WorkerCommand>>,
    thread: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    /// 发送优雅退出信号并阻塞等待后台剪贴板线程结束，确保 `arboard::Clipboard` 在进程退出前 cleanly dropped。
    fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WorkerCommand::Shutdown);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for WorkerHandle {
    /// 防御性兜底：句柄释放时强制优雅回收后台线程。
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 专用剪贴板驱动工厂类型别名：在后台单线程内部惰性构造唯一驱动实例。
type DriverFactory<D> = Box<dyn FnMut() -> Result<D, InfraError> + Send + 'static>;

/// 通用长生命周期单线程剪贴板后端：惰性拉起单一后台线程并永久复用同一个底层驱动实例，
/// 彻底避免每次读写新建/销毁导致的 Linux X11/Wayland 剪贴板丢失与 Windows 跨线程冲突。
pub struct PersistentClipboardWorkerBackend {
    state: Mutex<WorkerSlot>,
}

/// 惰性初始化槽：未首次访问前仅保存驱动工厂闭包，首次读写时启动后台线程并转为 `Running`。
enum WorkerSlot {
    Uninitialized(Option<Box<dyn FnOnce() -> Result<WorkerHandle, InfraError> + Send>>),
    Running(WorkerHandle),
    Stopped,
}

impl PersistentClipboardWorkerBackend {
    /// 使用自定义单线程驱动工厂构造惰性持久后台工作后端（适用于 `arboard` 生产实现与生命周期单测）。
    pub fn from_factory<D, F>(factory: F) -> Self
    where
        D: SingleThreadClipboardDriver + 'static,
        F: FnMut() -> Result<D, InfraError> + Send + 'static,
    {
        let starter = Box::new(move || {
            let boxed_factory: DriverFactory<D> = Box::new(factory);
            spawn_clipboard_worker_thread(boxed_factory)
        });
        Self {
            state: Mutex::new(WorkerSlot::Uninitialized(Some(starter))),
        }
    }

    /// 向后台单线程投递同步命令并等待结果；若线程尚未拉起则按需惰性初始化。
    fn dispatch<T>(
        &self,
        build_command: impl FnOnce(mpsc::Sender<Result<T, InfraError>>) -> WorkerCommand,
    ) -> Result<T, InfraError> {
        let tx = {
            let mut slot = self.state.lock().map_err(|_| InfraError::Clipboard {
                reason: "剪贴板后台线程状态锁已中毒".to_owned(),
            })?;
            match &mut *slot {
                WorkerSlot::Uninitialized(starter_opt) => {
                    let starter = starter_opt.take().ok_or_else(|| InfraError::Clipboard {
                        reason: "剪贴板后台线程初始化工厂已失效".to_owned(),
                    })?;
                    let handle = starter()?;
                    let sender = handle.tx.clone().ok_or_else(|| InfraError::Clipboard {
                        reason: "剪贴板后台线程通道未就绪".to_owned(),
                    })?;
                    *slot = WorkerSlot::Running(handle);
                    sender
                }
                WorkerSlot::Running(handle) => {
                    handle.tx.clone().ok_or_else(|| InfraError::Clipboard {
                        reason: "剪贴板后台线程已关闭".to_owned(),
                    })?
                }
                WorkerSlot::Stopped => {
                    return Err(InfraError::Clipboard {
                        reason: "剪贴板后台线程已停止，拒绝新请求".to_owned(),
                    });
                }
            }
        };

        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(build_command(reply_tx))
            .map_err(|_| InfraError::Clipboard {
                reason: "剪贴板后台工作线程已意外退出".to_owned(),
            })?;
        reply_rx.recv().map_err(|_| InfraError::Clipboard {
            reason: "等待剪贴板后台工作线程响应失败".to_owned(),
        })?
    }
}

impl ClipboardBackend for PersistentClipboardWorkerBackend {
    /// 通过持久后台单线程读取剪贴板，保持底层剪贴板对象长期存活。
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        self.dispatch(|reply| WorkerCommand::Read { reply })
    }

    /// 通过持久后台单线程写入剪贴板，保持 X11/Wayland selection owner 持续有效。
    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        let cloned = payload.clone();
        self.dispatch(|reply| WorkerCommand::Write {
            payload: cloned,
            reply,
        })
    }
}

impl Drop for PersistentClipboardWorkerBackend {
    /// 释放时优雅关闭后台工作线程并等待其完整退出，确保底层剪贴板实例在线程内安全销毁。
    fn drop(&mut self) {
        if let Ok(mut slot) = self.state.lock()
            && let WorkerSlot::Running(mut handle) =
                std::mem::replace(&mut *slot, WorkerSlot::Stopped)
        {
            handle.shutdown();
        }
    }
}

/// 启动命名后台单线程，在其整个生命周期内独占并复用单个 `SingleThreadClipboardDriver` 实例。
fn spawn_clipboard_worker_thread<D>(
    mut factory: DriverFactory<D>,
) -> Result<WorkerHandle, InfraError>
where
    D: SingleThreadClipboardDriver + 'static,
{
    let (tx, rx) = mpsc::channel::<WorkerCommand>();
    let thread = thread::Builder::new()
        .name("nndesk-clipboard-worker".to_owned())
        .spawn(move || {
            let mut driver: Option<D> = None;
            while let Ok(command) = rx.recv() {
                match command {
                    WorkerCommand::Read { reply } => {
                        let result =
                            ensure_driver(&mut driver, &mut factory).and_then(|d| d.read());
                        let _ = reply.send(result);
                    }
                    WorkerCommand::Write { payload, reply } => {
                        let result = ensure_driver(&mut driver, &mut factory)
                            .and_then(|d| d.write(&payload));
                        let _ = reply.send(result);
                    }
                    WorkerCommand::Shutdown => break,
                }
            }
            // 在工作线程内部显式释放驱动实例，满足 arboard/X11/Wayland 同线程销毁约束。
            drop(driver);
        })
        .map_err(|err| InfraError::Clipboard {
            reason: format!("启动专用剪贴板后台线程失败：{err}"),
        })?;
    Ok(WorkerHandle {
        tx: Some(tx),
        thread: Some(thread),
    })
}

/// 若后台线程尚未初始化剪贴板驱动实例则创建并缓存，已初始化则直接复用同一实例。
fn ensure_driver<'a, D>(
    slot: &'a mut Option<D>,
    factory: &mut DriverFactory<D>,
) -> Result<&'a mut D, InfraError> {
    if slot.is_none() {
        *slot = Some(factory()?);
    }
    slot.as_mut().ok_or_else(|| InfraError::Clipboard {
        reason: "剪贴板驱动实例不可用".to_owned(),
    })
}

/// 基于 `arboard 3.7.0` 的单线程剪贴板驱动，由 `ArboardClipboardBackend` 在专用后台线程内长期持有。
struct ArboardSingleThreadDriver {
    clipboard: arboard::Clipboard,
}

impl ArboardSingleThreadDriver {
    /// 在后台工作线程内打开唯一 `arboard::Clipboard` 实例（Linux 自动启用 `wayland-data-control` / X11）。
    fn open() -> Result<Self, InfraError> {
        let clipboard = arboard::Clipboard::new().map_err(|err| InfraError::Clipboard {
            reason: format!("初始化系统剪贴板失败：{err}"),
        })?;
        Ok(Self { clipboard })
    }
}

impl SingleThreadClipboardDriver for ArboardSingleThreadDriver {
    /// 优先尝试读取 UTF-8 文本，若不可用则尝试读取位图并编码为标准 PNG。
    fn read(&mut self) -> Result<Option<ClipboardPayload>, InfraError> {
        match self.clipboard.get_text() {
            Ok(text) => {
                if text.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
                    return Err(InfraError::Clipboard {
                        reason: format!(
                            "剪贴板文本超过上限（{} > {MAX_CLIPBOARD_PAYLOAD_BYTES} 字节）",
                            text.len()
                        ),
                    });
                }
                return Ok(Some(ClipboardPayload::Text(text)));
            }
            Err(arboard::Error::ContentNotAvailable) => {}
            Err(err) => {
                return Err(InfraError::Clipboard {
                    reason: format!("读取系统剪贴板文本失败：{err}"),
                });
            }
        }

        match self.clipboard.get_image() {
            Ok(image_data) => {
                let width = u32::try_from(image_data.width).map_err(|_| InfraError::Clipboard {
                    reason: "剪贴板图像宽度超出 u32 范围".to_owned(),
                })?;
                let height =
                    u32::try_from(image_data.height).map_err(|_| InfraError::Clipboard {
                        reason: "剪贴板图像高度超出 u32 范围".to_owned(),
                    })?;
                let png = encode_rgba_to_png(width, height, image_data.bytes.as_ref())?;
                if png.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
                    return Err(InfraError::Clipboard {
                        reason: format!(
                            "剪贴板 PNG 图像超过上限（{} > {MAX_CLIPBOARD_PAYLOAD_BYTES} 字节）",
                            png.len()
                        ),
                    });
                }
                Ok(Some(ClipboardPayload::ImagePng(png)))
            }
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(err) => Err(InfraError::Clipboard {
                reason: format!("读取系统剪贴板图像失败：{err}"),
            }),
        }
    }

    /// 将文本直接写入系统剪贴板，或将 PNG 解码为 RGBA8 后以 `arboard::ImageData` 写入系统剪贴板。
    fn write(&mut self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        match payload {
            ClipboardPayload::Text(text) => {
                if text.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
                    return Err(InfraError::Clipboard {
                        reason: "待写入剪贴板文本超过大小上限".to_owned(),
                    });
                }
                self.clipboard
                    .set_text(text.as_str())
                    .map_err(|err| InfraError::Clipboard {
                        reason: format!("写入系统剪贴板文本失败：{err}"),
                    })
            }
            ClipboardPayload::ImagePng(png) => {
                let (width, height, rgba) = decode_png_to_rgba(png)?;
                let image_data = arboard::ImageData {
                    width: width as usize,
                    height: height as usize,
                    bytes: Cow::Owned(rgba),
                };
                self.clipboard
                    .set_image(image_data)
                    .map_err(|err| InfraError::Clipboard {
                        reason: format!("写入系统剪贴板图像失败：{err}"),
                    })
            }
        }
    }
}

/// 基于 `arboard 3.7.0` 的真实操作系统剪贴板后端：内部通过专用长生命周期单线程独占单一 `arboard::Clipboard` 实例，
/// 彻底根治 Linux X11/Wayland 写入即丢失问题，并消除 Windows 剪贴板跨线程并发占用冲突。
pub struct ArboardClipboardBackend {
    worker: PersistentClipboardWorkerBackend,
}

impl Default for ArboardClipboardBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl ArboardClipboardBackend {
    /// 构造默认操作系统剪贴板后端（首次读写时在专用后台线程惰性打开唯一 `arboard::Clipboard` 实例）。
    pub fn new() -> Self {
        Self {
            worker: PersistentClipboardWorkerBackend::from_factory(ArboardSingleThreadDriver::open),
        }
    }
}

impl ClipboardBackend for ArboardClipboardBackend {
    /// 通过持久后台单线程读取系统剪贴板文本或图像。
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        self.worker.read_raw()
    }

    /// 通过持久后台单线程写入系统剪贴板文本或图像，维持 selection owner 存活。
    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        self.worker.write_raw(payload)
    }
}

/// 进程内确定性内存剪贴板后端，供单元测试与回环抑制集成测试使用，不污染宿主真实剪贴板。
///
/// 可选开启 `reencode_png_on_write`，模拟 Windows `CF_DIB` 往返重新压缩 PNG 后字节变化但像素等价的场景。
#[derive(Default)]
pub struct MemoryClipboardBackend {
    slot: Mutex<Option<ClipboardPayload>>,
    reencode_png_on_write: bool,
}

impl MemoryClipboardBackend {
    /// 构造空白内存剪贴板后端。
    pub fn new() -> Self {
        Self::default()
    }

    /// 构造开启 PNG 解码再重编码模拟的内存后端，用于验证跨格式往返的像素级防回环。
    pub fn with_png_reencode_simulation() -> Self {
        Self {
            slot: Mutex::new(None),
            reencode_png_on_write: true,
        }
    }

    /// 直接模拟本地用户在宿主机上复制新内容（绕过远端 `ClipboardPort::write` 路径）。
    pub fn simulate_local_copy(&self, payload: Option<ClipboardPayload>) -> Result<(), InfraError> {
        let mut guard = self.slot.lock().map_err(|_| InfraError::Clipboard {
            reason: "内存剪贴板锁已中毒".to_owned(),
        })?;
        *guard = payload;
        Ok(())
    }
}

impl ClipboardBackend for MemoryClipboardBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        let guard = self.slot.lock().map_err(|_| InfraError::Clipboard {
            reason: "内存剪贴板锁已中毒".to_owned(),
        })?;
        Ok(guard.clone())
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        let stored = match payload {
            ClipboardPayload::Text(text) => ClipboardPayload::Text(text.clone()),
            ClipboardPayload::ImagePng(png) => {
                let (w, h, rgba) = decode_png_to_rgba(png)?;
                if self.reencode_png_on_write {
                    ClipboardPayload::ImagePng(encode_rgba_to_png(w, h, &rgba)?)
                } else {
                    ClipboardPayload::ImagePng(png.clone())
                }
            }
        };
        let mut guard = self.slot.lock().map_err(|_| InfraError::Clipboard {
            reason: "内存剪贴板锁已中毒".to_owned(),
        })?;
        *guard = Some(stored);
        Ok(())
    }
}

/// 剪贴板读取防回环状态机判定结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardReadDecision {
    /// 命中最近一次远端写入指纹，判定为回环回声并抑制。
    SuppressRemoteEcho,
    /// 增量轮询模式下内容与上次已上报本地指纹一致，抑制重复广播。
    SuppressUnchangedLocal,
    /// 确认为新的本地剪贴板内容，放行同步。
    Emit,
}

/// 纯逻辑剪贴板回环抑制状态机：结合 BLAKE3 规范内容指纹与 1000ms 回环保护窗口，
/// 既阻断同内容无限回声，也防止 X11/Wayland 写入后短暂空读抖动导致抑制态过早失效。
#[derive(Clone, Debug)]
pub struct ClipboardLoopSuppressor {
    suppression_window: Duration,
    last_remote_written_digest: Option<blake3::Hash>,
    last_remote_write_at: Option<Instant>,
    last_observed_local_digest: Option<blake3::Hash>,
}

impl Default for ClipboardLoopSuppressor {
    fn default() -> Self {
        Self::new(CLIPBOARD_LOOP_SUPPRESSION_WINDOW)
    }
}

impl ClipboardLoopSuppressor {
    /// 以指定抑制窗口构造防回环状态机（生产默认 `CLIPBOARD_LOOP_SUPPRESSION_WINDOW` = 1000ms）。
    pub fn new(suppression_window: Duration) -> Self {
        Self {
            suppression_window,
            last_remote_written_digest: None,
            last_remote_write_at: None,
            last_observed_local_digest: None,
        }
    }

    /// 登记一次成功的远端剪贴板写入指纹及其发生时刻，开启 1000ms 回环抑制窗口。
    pub fn record_remote_write(&mut self, digest: blake3::Hash, now: Instant) {
        self.last_remote_written_digest = Some(digest);
        self.last_remote_write_at = Some(now);
        self.last_observed_local_digest = Some(digest);
    }

    /// 判断给定时刻 `now` 是否仍处于最近一次远端写入后的回环保护窗口内。
    pub fn is_within_suppression_window(&self, now: Instant) -> bool {
        self.last_remote_write_at.is_some_and(|written_at| {
            now.saturating_duration_since(written_at) < self.suppression_window
        })
    }

    /// 返回当前生效的远端写入抑制指纹。
    pub fn last_suppressed_digest(&self) -> Option<blake3::Hash> {
        self.last_remote_written_digest
    }

    /// 处理空剪贴板读取：在 1000ms 保护期内保留远端写入指纹以抵御 X11/Wayland 选区交接瞬时空读，
    /// 超出保护期后才清空抑制态与已观测本地指纹。
    pub fn on_empty_read(&mut self, now: Instant) {
        if self.is_within_suppression_window(now) {
            return;
        }
        self.last_remote_written_digest = None;
        self.last_remote_write_at = None;
        self.last_observed_local_digest = None;
    }

    /// 评估一次读取到的规范指纹应被抑制还是放行，并原子更新内部抑制与去重状态。
    pub fn evaluate_read(
        &mut self,
        digest: blake3::Hash,
        deduplicate_local: bool,
        now: Instant,
    ) -> ClipboardReadDecision {
        if self.last_remote_written_digest == Some(digest) {
            return ClipboardReadDecision::SuppressRemoteEcho;
        }

        // 内容已变化为不同于远端写入的新指纹，解除远端抑制标记。
        self.last_remote_written_digest = None;
        self.last_remote_write_at = None;

        if deduplicate_local && self.last_observed_local_digest == Some(digest) {
            return ClipboardReadDecision::SuppressUnchangedLocal;
        }
        self.last_observed_local_digest = Some(digest);
        let _ = now;
        ClipboardReadDecision::Emit
    }
}

/// 带 `blake3` 指纹、1000ms 保护窗口与 LF 规范化的 `ClipboardPort` 生产实现。
#[derive(Clone)]
pub struct SystemClipboardPort {
    backend: Arc<dyn ClipboardBackend>,
    guard: Arc<Mutex<ClipboardLoopSuppressor>>,
}

impl SystemClipboardPort {
    /// 使用真实操作系统持久单线程 `arboard` 后端构造剪贴板端口。
    pub fn system() -> Self {
        Self::with_backend(Arc::new(ArboardClipboardBackend::new()))
    }

    /// 使用注入的自定义后端构造剪贴板端口（适用于依赖注入与隔离测试）。
    pub fn with_backend(backend: Arc<dyn ClipboardBackend>) -> Self {
        Self {
            backend,
            guard: Arc::new(Mutex::new(ClipboardLoopSuppressor::default())),
        }
    }

    /// 面向定时轮询的增量读取：除抑制远端回环外，对连续未变化的本地内容也返回 `Ok(None)`，避免重复广播。
    pub async fn poll_changed(&self) -> Result<Option<ClipboardPayload>, AppError> {
        let port = self.clone();
        task::spawn_blocking(move || port.read_inner(true))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("轮询剪贴板变化：{err}"),
            })?
            .map_err(AppError::from)
    }

    /// 返回当前记录的最近一次远端写入 `blake3` 摘要，供状态诊断与回环测试核对。
    pub fn last_suppressed_digest(&self) -> Result<Option<blake3::Hash>, InfraError> {
        let state = self.guard.lock().map_err(|_| InfraError::Clipboard {
            reason: "剪贴板防回环状态锁已中毒".to_owned(),
        })?;
        Ok(state.last_suppressed_digest())
    }

    /// 同步读取剪贴板并执行 LF 规范化、防回环与可选的本地去重逻辑；与写入共享同一临界区消除 TOCTOU 竞态。
    fn read_inner(&self, deduplicate_local: bool) -> Result<Option<ClipboardPayload>, InfraError> {
        let mut state = self.guard.lock().map_err(|_| InfraError::Clipboard {
            reason: "剪贴板防回环状态锁已中毒".to_owned(),
        })?;
        let now = Instant::now();
        let Some(raw_payload) = self.backend.read_raw()? else {
            state.on_empty_read(now);
            return Ok(None);
        };
        let payload = normalize_clipboard_payload(raw_payload);
        let digest = canonical_clipboard_digest(&payload)?;

        match state.evaluate_read(digest, deduplicate_local, now) {
            ClipboardReadDecision::SuppressRemoteEcho
            | ClipboardReadDecision::SuppressUnchangedLocal => Ok(None),
            ClipboardReadDecision::Emit => Ok(Some(payload)),
        }
    }

    /// 同步规范化换行后写入剪贴板，并在同一临界区内登记远端写入摘要与 1000ms 抑制窗口，消除并发轮询竞态。
    fn write_inner(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        let normalized = normalize_clipboard_payload(payload.clone());
        let digest = canonical_clipboard_digest(&normalized)?;
        let mut state = self.guard.lock().map_err(|_| InfraError::Clipboard {
            reason: "剪贴板防回环状态锁已中毒".to_owned(),
        })?;
        self.backend.write_raw(&normalized)?;
        state.record_remote_write(digest, Instant::now());
        Ok(())
    }
}

#[async_trait::async_trait]
impl ClipboardPort for SystemClipboardPort {
    /// 读取本机当前剪贴板文本（已统一为 LF）或 PNG；若命中远端同步回环抑制则返回 `Ok(None)`。
    async fn read(&self) -> Result<Option<ClipboardPayload>, AppError> {
        let port = self.clone();
        task::spawn_blocking(move || port.read_inner(false))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("读取系统剪贴板：{err}"),
            })?
            .map_err(AppError::from)
    }

    /// 将远端同步的文本（统一为 LF）或 PNG 写入本机剪贴板，并记录规范 `blake3` 摘要与 1000ms 抑制窗口。
    async fn write(&self, payload: &ClipboardPayload) -> Result<(), AppError> {
        let port = self.clone();
        let payload = payload.clone();
        task::spawn_blocking(move || port.write_inner(&payload))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("写入系统剪贴板：{err}"),
            })?
            .map_err(AppError::from)
    }
}

/// 将任意平台的文本换行符（Windows `CRLF` `\r\n` 与经典 Mac `CR` `\r`）统一规范为 Unix `LF` `\n`。
pub fn normalize_clipboard_line_endings(text: &str) -> String {
    if !text.as_bytes().contains(&b'\r') {
        return text.to_owned();
    }
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            normalized.push('\n');
        } else {
            normalized.push(ch);
        }
    }
    normalized
}

/// 对剪贴板载荷执行跨平台规范化：文本统一为 LF 换行，PNG 载荷原样透传。
pub fn normalize_clipboard_payload(payload: ClipboardPayload) -> ClipboardPayload {
    match payload {
        ClipboardPayload::Text(text) => {
            ClipboardPayload::Text(normalize_clipboard_line_endings(&text))
        }
        ClipboardPayload::ImagePng(png) => ClipboardPayload::ImagePng(png),
    }
}

/// 计算剪贴板载荷的规范 `blake3` 内容摘要（文本先统一为 LF 再按 UTF-8 摘要，图像按解码后 RGBA8 尺寸与像素矩阵）。
pub fn canonical_clipboard_digest(payload: &ClipboardPayload) -> Result<blake3::Hash, InfraError> {
    let mut hasher = blake3::Hasher::new();
    match payload {
        ClipboardPayload::Text(text) => {
            if text.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
                return Err(InfraError::Clipboard {
                    reason: "剪贴板文本超过最大允许长度".to_owned(),
                });
            }
            let normalized = normalize_clipboard_line_endings(text);
            hasher.update(TEXT_DIGEST_DOMAIN);
            hasher.update(normalized.as_bytes());
        }
        ClipboardPayload::ImagePng(png) => {
            let (width, height, rgba) = decode_png_to_rgba(png)?;
            hasher.update(IMAGE_DIGEST_DOMAIN);
            hasher.update(&width.to_le_bytes());
            hasher.update(&height.to_le_bytes());
            hasher.update(&rgba);
        }
    }
    Ok(hasher.finalize())
}

/// 将 RGBA8 像素缓冲区编码为标准 PNG 字节流，并强制校验尺寸边界与缓冲区长度一致。
pub fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, InfraError> {
    validate_image_dimensions(width, height)?;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| InfraError::Clipboard {
            reason: "剪贴板图像尺寸计算溢出".to_owned(),
        })?;
    if rgba.len() != expected {
        return Err(InfraError::Clipboard {
            reason: format!(
                "RGBA 缓冲区长度不匹配：期望 {expected} 字节，实际 {} 字节",
                rgba.len()
            ),
        });
    }

    let mut out = Cursor::new(Vec::new());
    let encoder = PngEncoder::new(&mut out);
    encoder
        .write_image(rgba, width, height, ExtendedColorType::Rgba8)
        .map_err(|err| InfraError::Clipboard {
            reason: format!("编码剪贴板 PNG 图像失败：{err}"),
        })?;
    Ok(out.into_inner())
}

/// 将 PNG 字节流解码为 `(width, height, rgba8)`：解码前先读 PNG 头部尺寸并注入 `Limits` 防解压炸弹。
pub fn decode_png_to_rgba(png: &[u8]) -> Result<(u32, u32, Vec<u8>), InfraError> {
    if png.is_empty() || png.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
        return Err(InfraError::Clipboard {
            reason: format!(
                "剪贴板 PNG 长度非法（{} 字节，允许 1..={MAX_CLIPBOARD_PAYLOAD_BYTES}）",
                png.len()
            ),
        });
    }

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_CLIPBOARD_IMAGE_EDGE);
    limits.max_image_height = Some(MAX_CLIPBOARD_IMAGE_EDGE);
    limits.max_alloc = Some((MAX_CLIPBOARD_IMAGE_PIXELS as u64) * 4);

    let mut header_reader = ImageReader::with_format(Cursor::new(png), ImageFormat::Png);
    header_reader.limits(limits.clone());
    let (width, height) = header_reader
        .into_dimensions()
        .map_err(|err| InfraError::Clipboard {
            reason: format!("读取剪贴板 PNG 头部尺寸失败：{err}"),
        })?;
    validate_image_dimensions(width, height)?;

    let mut decoder = ImageReader::with_format(Cursor::new(png), ImageFormat::Png);
    decoder.limits(limits);
    let decoded = decoder.decode().map_err(|err| InfraError::Clipboard {
        reason: format!("解码剪贴板 PNG 图像失败：{err}"),
    })?;
    let actual_w = decoded.width();
    let actual_h = decoded.height();
    validate_image_dimensions(actual_w, actual_h)?;
    let rgba = decoded.into_rgba8().into_raw();
    Ok((actual_w, actual_h, rgba))
}

/// 校验剪贴板图像宽高非零且不超过单边与总像素安全上限。
fn validate_image_dimensions(width: u32, height: u32) -> Result<(), InfraError> {
    if width == 0 || height == 0 {
        return Err(InfraError::Clipboard {
            reason: "剪贴板图像宽高不能为 0".to_owned(),
        });
    }
    if width > MAX_CLIPBOARD_IMAGE_EDGE || height > MAX_CLIPBOARD_IMAGE_EDGE {
        return Err(InfraError::Clipboard {
            reason: format!(
                "剪贴板图像尺寸 {width}x{height} 超过单边上限 {MAX_CLIPBOARD_IMAGE_EDGE}"
            ),
        });
    }
    let total_pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| InfraError::Clipboard {
            reason: "剪贴板图像像素总数溢出".to_owned(),
        })?;
    if total_pixels > MAX_CLIPBOARD_IMAGE_PIXELS {
        return Err(InfraError::Clipboard {
            reason: format!(
                "剪贴板图像总像素数 {total_pixels} 超过安全上限 {MAX_CLIPBOARD_IMAGE_PIXELS}"
            ),
        });
    }
    Ok(())
}
