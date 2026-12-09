//! 跨机虚拟文件按需拉流平台无关核心：提供虚拟文件元数据描述、防路径穿越文件名净化、
//! 上层拉流端口 Trait（供上层通过通道桥接 Plane 3）以及纯逻辑可测的顺序只读流状态机。
//!
//! 设计约束：
//! - 本模块位于 `nndesk-infrastructure`，严禁反向依赖 `protocol` / `transport` / `media` / `ui`；
//! - 单次向上游拉流严格按 `DEFAULT_VIRTUAL_FILE_CHUNK_BYTES`（64 KiB）分块，零临时目录落盘；
//! - 顺序只读流在未到达 EOF 时被释放（如资源管理器取消复制）自动补发一次幂等 `cancel(file_index)`。
//!
//! @author kongweiguang

use std::{fmt, sync::Arc};

use thiserror::Error;

use crate::error::InfraError;

/// 跨机虚拟文件按需拉流的默认分块大小（64 KiB），与传输层背压窗口和原生拷贝进度粒度对齐。
pub const DEFAULT_VIRTUAL_FILE_CHUNK_BYTES: usize = 64 * 1024;

/// Windows `FILEDESCRIPTORW::cFileName` 可容纳的最大 UTF-16 码元数（固定数组 260 扣减 1 位 NUL）。
pub const MAX_VIRTUAL_FILE_NAME_UTF16_UNITS: usize = 259;

/// Windows 保留设备名列表（不区分大小写，即使带扩展名如 `CON.txt` 也不可直接创建）。
const WINDOWS_RESERVED_DEVICE_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// 虚拟文件按需拉流与本地承诺落盘的强类型错误枚举。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VirtualFileError {
    /// 文件名非法、为空或包含路径穿越成分。
    #[error("虚拟文件名无效（{raw}）：{reason}")]
    InvalidFileName { raw: String, reason: String },
    /// 请求的文件索引超出当前批次范围。
    #[error("虚拟文件索引越界：{file_index}（总数 {total_files}）")]
    InvalidFileIndex {
        file_index: usize,
        total_files: usize,
    },
    /// 顺序流不支持非当前位置的随机定位或乱序偏移。
    #[error(
        "虚拟文件不支持该定位请求（文件 #{file_index}，当前位置 {current_offset}，请求位置 {requested_offset}）"
    )]
    UnsupportedSeek {
        file_index: usize,
        current_offset: u64,
        requested_offset: i64,
    },
    /// 传输已被本地用户（资源管理器/访达取消）或远端主动中止。
    #[error("虚拟文件传输已取消（文件 #{file_index}）")]
    Cancelled { file_index: usize },
    /// 等待远端数据分块超时。
    #[error("虚拟文件拉流超时（文件 #{file_index}）：{reason}")]
    TimedOut { file_index: usize, reason: String },
    /// 底层拉流通道已断开，无法继续拉取后续分块。
    #[error("虚拟文件拉流通道断开（文件 #{file_index}）：{reason}")]
    Disconnected { file_index: usize, reason: String },
    /// 远端文件读取失败或校验异常。
    #[error("虚拟文件远端读取失败（文件 #{file_index}）：{reason}")]
    RemoteIo { file_index: usize, reason: String },
    /// 上游返回字节总量超过元数据声明的文件大小，拒绝无限写入。
    #[error(
        "虚拟文件数据长度超出声明大小（文件 #{file_index}，声明 {declared} 字节，已达 {actual} 字节）"
    )]
    SizeOverflow {
        file_index: usize,
        declared: u64,
        actual: u64,
    },
    /// 上游在未达到声明大小前提前返回空分块，防止静默产出截断损坏文件。
    #[error("虚拟文件提前结束（文件 #{file_index}，声明 {declared} 字节，仅收到 {actual} 字节）")]
    UnexpectedEof {
        file_index: usize,
        declared: u64,
        actual: u64,
    },
    /// 本地目录校验、`.part` 写入或原子重命名失败。
    #[error("虚拟文件本地 I/O 失败（{context}）：{reason}")]
    LocalIo {
        context: &'static str,
        reason: String,
    },
}

impl From<VirtualFileError> for InfraError {
    /// 将虚拟文件错误统一转换为基础设施层 `InfraError`，保持参数错误与运行期剪贴板/拖放错误清晰分离。
    fn from(error: VirtualFileError) -> Self {
        match error {
            VirtualFileError::InvalidFileName { .. }
            | VirtualFileError::InvalidFileIndex { .. } => {
                InfraError::invalid_input("virtual_file", error.to_string())
            }
            VirtualFileError::LocalIo { context, reason } => {
                InfraError::storage_io(context, std::io::Error::other(reason))
            }
            other => InfraError::Clipboard {
                reason: other.to_string(),
            },
        }
    }
}

/// 单个待投放虚拟文件的元数据描述符（零本地路径，仅携带安全文件名与长度等元信息）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualFileDescriptor {
    /// 已经过防路径穿越净化的单级文件名。
    pub name: String,
    /// 文件声明的精确字节长度，用于资源管理器进度条显示与 EOF 完整性校验。
    pub size: u64,
    /// 可选的最近修改时间（Unix 纪元秒），Windows 下用于填充 `FILEDESCRIPTORW::ftLastWriteTime`。
    pub modified_unix_secs: Option<u64>,
    /// 可选的 MIME 类型提示（如 `image/png`、`application/pdf`），用于 macOS UTI 推导。
    pub mime_type: Option<String>,
}

impl VirtualFileDescriptor {
    /// 构造虚拟文件描述符并立即执行防路径穿越与跨平台文件名净化校验。
    pub fn new(raw_name: impl AsRef<str>, size: u64) -> Result<Self, VirtualFileError> {
        Ok(Self {
            name: sanitize_virtual_file_name(raw_name.as_ref())?,
            size,
            modified_unix_secs: None,
            mime_type: None,
        })
    }

    /// 附加可选的最近修改时间戳（Unix 秒）。
    pub fn with_modified_unix_secs(mut self, unix_secs: u64) -> Self {
        self.modified_unix_secs = Some(unix_secs);
        self
    }

    /// 附加可选的 MIME 类型提示。
    pub fn with_mime_type(mut self, mime_type: impl Into<String>) -> Self {
        let trimmed = mime_type.into().trim().to_string();
        if !trimmed.is_empty() {
            self.mime_type = Some(trimmed);
        }
        self
    }
}

/// 虚拟文件按需拉流数据源 Trait：由上层组合根实现并通过通道桥接至 Plane 3 远端文件拉取。
///
/// 约束：实现须满足 `Send + Sync`，供 Windows OLE 消费线程或 macOS `NSOperationQueue` 顺序拉流与取消。
pub trait VirtualFileChunkSource: Send + Sync {
    /// 按需同步拉取 `file_index` 对应文件在 `offset` 处至多 `max_len` 字节数据；空切片表示 EOF。
    fn read_chunk(
        &self,
        file_index: usize,
        offset: u64,
        max_len: usize,
    ) -> Result<Vec<u8>, VirtualFileError>;

    /// 幂等通知上游中止指定虚拟文件的远端拉流并释放对应带宽/句柄。
    fn cancel(&self, file_index: usize);
}

/// 顺序只读流定位基准（对应 COM `STREAM_SEEK` 语义，供平台无关纯逻辑测试）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualSeekOrigin {
    /// 从流起始位置（字节 0）起算。
    Start,
    /// 从当前已读位置起算。
    Current,
    /// 从流声明末尾位置起算。
    End,
}

/// 顺序只读虚拟文件流的显式生命周期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualStreamState {
    /// 尚未读取完声明字节，允许继续顺序读取。
    Open,
    /// 已读取完声明的全部字节，正常到达 EOF。
    Eof,
    /// 已被调用方或宿主显式取消，后续读取恒返回 `Cancelled`。
    Cancelled,
    /// 因远端错误、通道断开或长度校验失败进入终态。
    Failed,
}

/// 平台无关的顺序只读虚拟文件流状态机。
///
/// 设计取舍：将 64 KiB 拉流上限、小缓冲预取暂存（stash）、EOF/溢流校验、只读当前位置查询
/// 与 `Drop` 自动取消收口在纯 Rust 状态机中，避免将复杂状态维护留在 `unsafe` COM 回调层。
pub struct SequentialVirtualFileStream {
    file_index: usize,
    descriptor: VirtualFileDescriptor,
    source: Arc<dyn VirtualFileChunkSource>,
    chunk_size: usize,
    delivered_offset: u64,
    upstream_offset: u64,
    stash: Vec<u8>,
    stash_pos: usize,
    state: VirtualStreamState,
    cancel_notified: bool,
}

impl fmt::Debug for SequentialVirtualFileStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SequentialVirtualFileStream")
            .field("file_index", &self.file_index)
            .field("name", &self.descriptor.name)
            .field("declared_size", &self.descriptor.size)
            .field("delivered_offset", &self.delivered_offset)
            .field("upstream_offset", &self.upstream_offset)
            .field("state", &self.state)
            .finish()
    }
}

impl SequentialVirtualFileStream {
    /// 使用默认 64 KiB 拉流分块上限构造顺序只读流状态机。
    pub fn new(
        file_index: usize,
        descriptor: VirtualFileDescriptor,
        source: Arc<dyn VirtualFileChunkSource>,
    ) -> Self {
        Self::with_chunk_size(
            file_index,
            descriptor,
            source,
            DEFAULT_VIRTUAL_FILE_CHUNK_BYTES,
        )
    }

    /// 使用自定义分块上限（至少 1 字节）构造顺序只读流；0 字节文件直接进入 `Eof` 避免释放误报取消。
    pub fn with_chunk_size(
        file_index: usize,
        descriptor: VirtualFileDescriptor,
        source: Arc<dyn VirtualFileChunkSource>,
        chunk_size: usize,
    ) -> Self {
        let initial_state = if descriptor.size == 0 {
            VirtualStreamState::Eof
        } else {
            VirtualStreamState::Open
        };
        Self {
            file_index,
            descriptor,
            source,
            chunk_size: chunk_size.max(1),
            delivered_offset: 0,
            upstream_offset: 0,
            stash: Vec::new(),
            stash_pos: 0,
            state: initial_state,
            cancel_notified: false,
        }
    }

    /// 返回当前流对应的文件索引。
    pub fn file_index(&self) -> usize {
        self.file_index
    }

    /// 返回虚拟文件元数据引用。
    pub fn descriptor(&self) -> &VirtualFileDescriptor {
        &self.descriptor
    }

    /// 返回元数据声明的文件总字节数。
    pub fn declared_size(&self) -> u64 {
        self.descriptor.size
    }

    /// 返回已交付给消费端的逻辑字节偏移（供 `IStream::Seek(0, CUR)` 查询）。
    pub fn position(&self) -> u64 {
        self.delivered_offset
    }

    /// 返回流当前所处生命周期状态。
    pub fn state(&self) -> VirtualStreamState {
        self.state
    }

    /// 顺序读取数据填充 `dst`，返回实际写入字节数（`0` 表示正常 EOF）。
    ///
    /// 约束：单次向上游 `read_chunk` 请求严格不超过 `min(chunk_size, remaining)`，并校验截断与溢流。
    pub fn read_into(&mut self, dst: &mut [u8]) -> Result<usize, VirtualFileError> {
        match self.state {
            VirtualStreamState::Cancelled => {
                return Err(VirtualFileError::Cancelled {
                    file_index: self.file_index,
                });
            }
            VirtualStreamState::Failed => {
                return Err(VirtualFileError::RemoteIo {
                    file_index: self.file_index,
                    reason: "虚拟文件流已因前置错误进入失败终态".to_string(),
                });
            }
            VirtualStreamState::Eof => return Ok(0),
            VirtualStreamState::Open => {}
        }

        if dst.is_empty() {
            return Ok(0);
        }

        let mut written = 0usize;
        while written < dst.len() {
            if self.stash_pos < self.stash.len() {
                let to_copy = (self.stash.len() - self.stash_pos).min(dst.len() - written);
                dst[written..written + to_copy]
                    .copy_from_slice(&self.stash[self.stash_pos..self.stash_pos + to_copy]);
                self.stash_pos += to_copy;
                written += to_copy;
                self.delivered_offset = self.delivered_offset.saturating_add(to_copy as u64);
                if self.stash_pos == self.stash.len() {
                    self.stash.clear();
                    self.stash_pos = 0;
                }
                if self.delivered_offset >= self.descriptor.size {
                    self.state = VirtualStreamState::Eof;
                    break;
                }
                continue;
            }

            if self.upstream_offset >= self.descriptor.size {
                self.state = VirtualStreamState::Eof;
                break;
            }

            let request_len =
                (self.descriptor.size - self.upstream_offset).min(self.chunk_size as u64) as usize;
            let chunk =
                match self
                    .source
                    .read_chunk(self.file_index, self.upstream_offset, request_len)
                {
                    Ok(bytes) => bytes,
                    Err(err @ VirtualFileError::Cancelled { .. }) => {
                        self.state = VirtualStreamState::Cancelled;
                        self.notify_cancel_once();
                        return Err(err);
                    }
                    Err(err) => {
                        self.state = VirtualStreamState::Failed;
                        return Err(err);
                    }
                };

            if chunk.is_empty() {
                self.state = VirtualStreamState::Failed;
                return Err(VirtualFileError::UnexpectedEof {
                    file_index: self.file_index,
                    declared: self.descriptor.size,
                    actual: self.upstream_offset,
                });
            }

            let next_upstream = self.upstream_offset.saturating_add(chunk.len() as u64);
            if next_upstream > self.descriptor.size {
                self.state = VirtualStreamState::Failed;
                return Err(VirtualFileError::SizeOverflow {
                    file_index: self.file_index,
                    declared: self.descriptor.size,
                    actual: next_upstream,
                });
            }

            self.upstream_offset = next_upstream;
            self.stash = chunk;
            self.stash_pos = 0;
        }

        if self.delivered_offset >= self.descriptor.size {
            self.state = VirtualStreamState::Eof;
        }
        Ok(written)
    }

    /// 校验顺序流定位请求：仅允许查询当前位置（`Current + 0`、无位移 `Start` 或 EOF 处 `End + 0`）。
    pub fn seek_query(
        &self,
        origin: VirtualSeekOrigin,
        offset: i64,
    ) -> Result<u64, VirtualFileError> {
        let allowed = match origin {
            VirtualSeekOrigin::Current => offset == 0,
            VirtualSeekOrigin::Start => offset >= 0 && (offset as u64) == self.delivered_offset,
            VirtualSeekOrigin::End => offset == 0 && self.delivered_offset == self.descriptor.size,
        };
        if allowed {
            Ok(self.delivered_offset)
        } else {
            Err(VirtualFileError::UnsupportedSeek {
                file_index: self.file_index,
                current_offset: self.delivered_offset,
                requested_offset: offset,
            })
        }
    }

    /// 显式取消当前虚拟文件流并幂等通知上游数据源停止传输。
    pub fn cancel(&mut self) {
        if self.state == VirtualStreamState::Eof {
            return;
        }
        self.state = VirtualStreamState::Cancelled;
        self.stash.clear();
        self.stash_pos = 0;
        self.notify_cancel_once();
    }

    /// 确保 `source.cancel(file_index)` 对同一流实例最多触发一次。
    fn notify_cancel_once(&mut self) {
        if !self.cancel_notified {
            self.cancel_notified = true;
            self.source.cancel(self.file_index);
        }
    }
}

impl Drop for SequentialVirtualFileStream {
    /// 流尚未到达 EOF 即释放时（例如 Explorer 取消复制释放 `IStream`），自动触发一次 `cancel`。
    fn drop(&mut self) {
        if self.state == VirtualStreamState::Open {
            self.notify_cancel_once();
        }
    }
}

/// 净化远端虚拟文件名并防路径穿越：拒绝 NUL、`/`、`\`、`.`/`..` 与空名，替换跨平台非法字符、
/// 中性化 Windows 保留设备名并按 259 UTF-16 码元上限保留扩展名截断。
pub fn sanitize_virtual_file_name(raw: &str) -> Result<String, VirtualFileError> {
    if raw.contains('\0') || raw.contains('/') || raw.contains('\\') {
        return Err(VirtualFileError::InvalidFileName {
            raw: raw.to_string(),
            reason: "文件名不得包含 NUL 或路径分隔符（防路径穿越）".to_string(),
        });
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err(VirtualFileError::InvalidFileName {
            raw: raw.to_string(),
            reason: "文件名不得为空或相对目录引用（. / ..）".to_string(),
        });
    }

    let replaced: String = trimmed
        .chars()
        .map(|ch| {
            let illegal = (ch as u32) < 0x20
                || ch == '\x7f'
                || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*');
            if illegal { '_' } else { ch }
        })
        .collect();

    let stripped = replaced.trim_end_matches([' ', '.']).trim_start();
    if stripped.is_empty() || stripped == "." || stripped == ".." {
        return Err(VirtualFileError::InvalidFileName {
            raw: raw.to_string(),
            reason: "净化后文件名为空或仅剩句点".to_string(),
        });
    }

    let neutralized = if is_windows_reserved_device_name(stripped) {
        format!("_{stripped}")
    } else {
        stripped.to_string()
    };

    let truncated =
        truncate_utf16_preserving_extension(&neutralized, MAX_VIRTUAL_FILE_NAME_UTF16_UNITS);
    let candidate = truncated.trim_end_matches([' ', '.']).to_string();
    if candidate.is_empty() || candidate == "." || candidate == ".." {
        return Err(VirtualFileError::InvalidFileName {
            raw: raw.to_string(),
            reason: "截断后文件名为空或非法".to_string(),
        });
    }
    Ok(candidate)
}

/// 校验并统一净化一批虚拟文件描述符，确保批次非空且每个文件名都满足防穿越约束。
pub fn validate_virtual_file_descriptors(
    descriptors: &[VirtualFileDescriptor],
) -> Result<Vec<VirtualFileDescriptor>, VirtualFileError> {
    if descriptors.is_empty() {
        return Err(VirtualFileError::InvalidFileName {
            raw: String::new(),
            reason: "虚拟文件列表不能为空".to_string(),
        });
    }

    descriptors
        .iter()
        .map(|desc| {
            Ok(VirtualFileDescriptor {
                name: sanitize_virtual_file_name(&desc.name)?,
                size: desc.size,
                modified_unix_secs: desc.modified_unix_secs,
                mime_type: desc.mime_type.clone(),
            })
        })
        .collect()
}

/// 判断给定单级文件名（含或不含扩展名）是否命中 Windows 保留设备名。
fn is_windows_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    WINDOWS_RESERVED_DEVICE_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
}

/// 按 UTF-16 码元上限截断文件名，优先保留原始扩展名且不破坏字符边界。
fn truncate_utf16_preserving_extension(name: &str, max_units: usize) -> String {
    if name.encode_utf16().count() <= max_units {
        return name.to_string();
    }
    if let Some(dot_idx) = name.rfind('.')
        && dot_idx > 0
        && dot_idx < name.len() - 1
    {
        let ext = &name[dot_idx..];
        let ext_units = ext.encode_utf16().count();
        if ext_units < max_units {
            let stem = truncate_utf16_prefix(&name[..dot_idx], max_units - ext_units);
            if !stem.is_empty() {
                return format!("{stem}{ext}");
            }
        }
    }
    truncate_utf16_prefix(name, max_units)
}

/// 返回不超过 `max_units` 个 UTF-16 码元的最长合法字符前缀。
fn truncate_utf16_prefix(input: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in input.chars() {
        let len = ch.len_utf16();
        if used + len > max_units {
            break;
        }
        out.push(ch);
        used += len;
    }
    out
}
