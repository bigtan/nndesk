//! 双向剪贴板同步适配器（基于 `arboard 3.7.0` + `image` PNG 编解码 + `blake3` 防回环抑制）。
//!
//! 设计要点：
//! - 文本按 UTF-8 规范摘要，图像按解码后的 `(width, height, RGBA8)` 像素矩阵计算 `blake3` 摘要，
//!   避免 Windows `CF_DIB` 往返重编码 PNG 后字节微变导致防回环失效；
//! - 本机写入远端同步内容后记录摘要，后续轮询读取到相同摘要时直接抑制返回 `Ok(None)`，
//!   直到本地用户复制了新内容才放行并清除抑制态。
//!
//! @author kongweiguang

use std::{
    borrow::Cow,
    io::Cursor,
    sync::{Arc, Mutex},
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

/// 剪贴板底层平台读写抽象，便于生产使用 `arboard`、隔离测试注入确定性内存后端。
pub trait ClipboardBackend: Send + Sync {
    /// 读取底层剪贴板原始内容（文本或 PNG 图像）；剪贴板为空或非支持格式返回 `Ok(None)`。
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError>;

    /// 将文本或 PNG 图像写入底层剪贴板。
    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError>;
}

/// 基于 `arboard 3.7.0` 的真实操作系统剪贴板后端，内部串行化访问避免 Windows 剪贴板并发占用冲突。
#[derive(Default)]
pub struct ArboardClipboardBackend {
    access_lock: Mutex<()>,
}

impl ArboardClipboardBackend {
    /// 构造默认操作系统剪贴板后端。
    pub fn new() -> Self {
        Self::default()
    }
}

impl ClipboardBackend for ArboardClipboardBackend {
    /// 优先尝试读取 UTF-8 文本，若不可用则尝试读取位图并编码为标准 PNG。
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        let _guard = self.access_lock.lock().map_err(|_| InfraError::Clipboard {
            reason: "剪贴板互斥锁已中毒".to_owned(),
        })?;
        let mut clipboard = arboard::Clipboard::new().map_err(|err| InfraError::Clipboard {
            reason: format!("初始化系统剪贴板失败：{err}"),
        })?;

        match clipboard.get_text() {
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

        match clipboard.get_image() {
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
    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        let _guard = self.access_lock.lock().map_err(|_| InfraError::Clipboard {
            reason: "剪贴板互斥锁已中毒".to_owned(),
        })?;
        let mut clipboard = arboard::Clipboard::new().map_err(|err| InfraError::Clipboard {
            reason: format!("初始化系统剪贴板失败：{err}"),
        })?;

        match payload {
            ClipboardPayload::Text(text) => {
                if text.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
                    return Err(InfraError::Clipboard {
                        reason: "待写入剪贴板文本超过大小上限".to_owned(),
                    });
                }
                clipboard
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
                clipboard
                    .set_image(image_data)
                    .map_err(|err| InfraError::Clipboard {
                        reason: format!("写入系统剪贴板图像失败：{err}"),
                    })
            }
        }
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

/// 回环抑制内部状态，追踪最近一次由远端写入的规范摘要与最近一次已上报的本地摘要。
#[derive(Default)]
struct LoopSuppressionState {
    last_remote_written_digest: Option<blake3::Hash>,
    last_observed_local_digest: Option<blake3::Hash>,
}

/// 带 `blake3` 防回环抑制的 `ClipboardPort` 生产实现。
#[derive(Clone)]
pub struct SystemClipboardPort {
    backend: Arc<dyn ClipboardBackend>,
    guard: Arc<Mutex<LoopSuppressionState>>,
}

impl SystemClipboardPort {
    /// 使用真实操作系统 `arboard` 后端构造剪贴板端口。
    pub fn system() -> Self {
        Self::with_backend(Arc::new(ArboardClipboardBackend::new()))
    }

    /// 使用注入的自定义后端构造剪贴板端口（适用于依赖注入与隔离测试）。
    pub fn with_backend(backend: Arc<dyn ClipboardBackend>) -> Self {
        Self {
            backend,
            guard: Arc::new(Mutex::new(LoopSuppressionState::default())),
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
        Ok(state.last_remote_written_digest)
    }

    /// 同步读取剪贴板并执行防回环与可选的本地去重逻辑；与写入共享同一临界区消除 TOCTOU 竞态。
    fn read_inner(&self, deduplicate_local: bool) -> Result<Option<ClipboardPayload>, InfraError> {
        let mut state = self.guard.lock().map_err(|_| InfraError::Clipboard {
            reason: "剪贴板防回环状态锁已中毒".to_owned(),
        })?;
        let Some(payload) = self.backend.read_raw()? else {
            state.last_remote_written_digest = None;
            state.last_observed_local_digest = None;
            return Ok(None);
        };
        let digest = canonical_clipboard_digest(&payload)?;

        if state.last_remote_written_digest == Some(digest) {
            // 命中本机刚刚从远端写入的内容摘要，抑制回传以切断死循环。
            return Ok(None);
        }
        // 本机内容已变化，解除对上一次远端写入的抑制标记。
        state.last_remote_written_digest = None;

        if deduplicate_local && state.last_observed_local_digest == Some(digest) {
            return Ok(None);
        }
        state.last_observed_local_digest = Some(digest);
        Ok(Some(payload))
    }

    /// 同步写入剪贴板并在同一临界区内登记远端写入摘要，确保并发轮询无法在写入瞬间漏抑制回环。
    fn write_inner(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        let digest = canonical_clipboard_digest(payload)?;
        let mut state = self.guard.lock().map_err(|_| InfraError::Clipboard {
            reason: "剪贴板防回环状态锁已中毒".to_owned(),
        })?;
        self.backend.write_raw(payload)?;
        state.last_remote_written_digest = Some(digest);
        state.last_observed_local_digest = Some(digest);
        Ok(())
    }
}

#[async_trait::async_trait]
impl ClipboardPort for SystemClipboardPort {
    /// 读取本机当前剪贴板文本或 PNG；若内容与本机刚写入的远端同步内容摘要一致，则抑制返回 `Ok(None)`。
    async fn read(&self) -> Result<Option<ClipboardPayload>, AppError> {
        let port = self.clone();
        task::spawn_blocking(move || port.read_inner(false))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("读取系统剪贴板：{err}"),
            })?
            .map_err(AppError::from)
    }

    /// 将远端同步的文本或 PNG 写入本机剪贴板，并记录其规范 `blake3` 摘要以抑制回环。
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

/// 计算剪贴板载荷的规范 `blake3` 内容摘要（文本按 UTF-8，图像按解码后 RGBA8 尺寸与像素矩阵）。
pub fn canonical_clipboard_digest(payload: &ClipboardPayload) -> Result<blake3::Hash, InfraError> {
    let mut hasher = blake3::Hasher::new();
    match payload {
        ClipboardPayload::Text(text) => {
            if text.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
                return Err(InfraError::Clipboard {
                    reason: "剪贴板文本超过最大允许长度".to_owned(),
                });
            }
            hasher.update(TEXT_DIGEST_DOMAIN);
            hasher.update(text.as_bytes());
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
