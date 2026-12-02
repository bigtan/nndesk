//! 应用层统一错误类型，桥接领域错误、协议错误与各出站端口适配器故障。
//!
//! @author kongweiguang

use nndesk_domain::DomainError;
use nndesk_protocol::ProtocolError;
use thiserror::Error;

/// NNDesk 应用层用例执行与端口调用错误。
#[derive(Debug, Error)]
pub enum AppError {
    /// 透传领域层状态机与不变量错误。
    #[error(transparent)]
    Domain(#[from] DomainError),

    /// 透传线缆协议编解码与边界错误。
    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    /// 对端认证失败或凭据被拒绝。
    #[error("鉴权失败：{0}")]
    AuthFailed(String),

    /// 传输层建链、收发或关闭故障。
    #[error("传输层错误：{0}")]
    Transport(String),

    /// 采集、编解码、音频、输入注入或虚拟显示器故障。
    #[error("媒体管线错误：{0}")]
    Media(String),

    /// 设备簿、设置文件或密钥保险库读写故障。
    #[error("存储层错误：{0}")]
    Storage(String),

    /// 目标设备、会话或规则不存在。
    #[error("未找到目标资源：{0}")]
    NotFound(String),

    /// 乐观并发版本（revision）冲突或唯一键冲突。
    #[error("资源冲突：{0}")]
    Conflict(String),

    /// 权限不足（如观看模式下禁止输入，或非服务模式无法穿透 UAC 安全桌面）。
    #[error("权限受限：{0}")]
    PermissionDenied(String),

    /// 操作超过有界截止时间。
    #[error("操作超时：{0}")]
    Timeout(String),

    /// 操作被用户或更高代次会话主动取消。
    #[error("操作已取消：{0}")]
    Cancelled(String),

    /// 非法用例调用状态。
    #[error("当前状态不允许该操作：{0}")]
    InvalidState(String),

    /// 内部未预期故障。
    #[error("内部错误：{0}")]
    Internal(String),
}
