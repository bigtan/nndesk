//! 操作系统外围交互端口 Trait：双向剪贴板同步与局域网 Wake-on-LAN 唤醒。
//!
//! @author kongweiguang

use nndesk_domain::WakeOnLanConfig;
pub use nndesk_protocol::ClipboardPayload;

use crate::error::AppError;

/// 系统剪贴板读写端口（由 `nndesk-infrastructure` 通过 `arboard` 实现）。
#[async_trait::async_trait]
pub trait ClipboardPort: Send + Sync {
    /// 读取本机当前剪贴板文本或 PNG 图像，无支持内容时返回 `Ok(None)`。
    async fn read(&self) -> Result<Option<ClipboardPayload>, AppError>;

    /// 将远端同步的剪贴板内容写入本机剪贴板。
    async fn write(&self, payload: &ClipboardPayload) -> Result<(), AppError>;
}

/// 局域网魔术包（Wake-on-LAN）发送端口。
#[async_trait::async_trait]
pub trait WakeOnLanPort: Send + Sync {
    /// 校验配置并向目标广播地址发送 102 字节 WoL 魔术包。
    async fn send_magic_packet(&self, config: &WakeOnLanConfig) -> Result<(), AppError>;
}
