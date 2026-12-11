//! 复用主连接时在新 GoP 前携带代次，迟到旧流仍保留原编号。@author kongweiguang

use nndesk_protocol::VIDEO_FRAME_HEADER_SIZE;

const MAGIC: &[u8; 12] = b"NNDeskEpoch1";
pub(crate) const STREAM_MASK: u64 = 0x0000_ffff_ffff_ffff;

/// 非法 codec 位置上的哨兵保证前导块与合法业务帧头互斥。
pub(crate) fn prefix(epoch: u64) -> [u8; VIDEO_FRAME_HEADER_SIZE] {
    let mut bytes = [0xff; VIDEO_FRAME_HEADER_SIZE];
    bytes[..12].copy_from_slice(MAGIC);
    bytes[12..14].copy_from_slice(&(epoch as u16).to_be_bytes());
    bytes
}

/// 只接受对齐的完整前导块，不能将半帧误判为路径切换。
pub(crate) fn decode(bytes: &[u8; VIDEO_FRAME_HEADER_SIZE]) -> Option<u64> {
    let epoch = u16::from_be_bytes([bytes[12], bytes[13]]) as u64;
    (epoch > 0 && *bytes == prefix(epoch)).then_some(epoch)
}
