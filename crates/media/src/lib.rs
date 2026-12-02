//! NNDesk 媒体采集、编解码、音频与输入注入 crate（Wave 1 由 media-eng 填充实现）。
//!
//! @author kongweiguang

pub use nndesk_application::ports::media::{
    AudioCapturer, AudioFrame, AudioPlayer, CaptureOutcome, CapturedFrame, CursorInfo,
    DecodedFrame, DirtyRect, DisplayInfo, EncodedFrame, EncodedPacketMeta, EncoderConfig,
    InputInjector, PixelFormat, ScreenCapturer, VideoDecoder, VideoEncoder, VirtualDisplayHandle,
    VirtualDisplayPort, VirtualDisplaySpec,
};

/// 返回媒体层默认的推荐配置（办公真彩或均衡模式），便于组合根初始化探针。
pub fn default_stream_profile() -> nndesk_domain::StreamProfile {
    nndesk_domain::StreamProfile::balanced()
}
