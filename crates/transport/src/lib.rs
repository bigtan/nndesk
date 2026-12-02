//! NNDesk 传输层适配 crate（Wave 1 由 transport-eng 填充 Iroh 1.x、mDNS 与 ABR 实现）。
//!
//! @author kongweiguang

pub use nndesk_application::ports::transport::{
    BulkStream, DiscoveredLanPeer, IncomingVideoFrame, LanDiscovery, PeerAddress,
    PeerConnectionStats, PeerTransport, RelayPolicy, TransportEndpoint,
};

/// 返回传输层冻结的协议 ALPN 标识，供组合根与测试确认线缆契约版本。
pub fn protocol_alpn() -> &'static [u8] {
    nndesk_protocol::PROTOCOL_ALPN
}
