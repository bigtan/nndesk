//! 操作系统与局域网外围适配模块：双向防回环剪贴板、Wake-on-LAN 魔术包与虚拟显示器探测骨架。
//!
//! @author kongweiguang

pub mod clipboard;
pub mod virtual_display;
pub mod wol;

pub use clipboard::{
    ArboardClipboardBackend, ClipboardBackend, MemoryClipboardBackend, SystemClipboardPort,
    canonical_clipboard_digest, decode_png_to_rgba, encode_rgba_to_png,
};
pub use virtual_display::{
    DisplayAdapterInfo, SystemVirtualDisplayPort, VirtualDisplayDriverBackend,
    VirtualDisplayDriverKind, VirtualDisplayProbeReport, classify_virtual_driver,
    probe_from_adapters,
};
pub use wol::{MAGIC_PACKET_LEN, UdpWakeOnLanPort, build_magic_packet};
