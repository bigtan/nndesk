//! 基于 `openh264 0.9.10` 的低延迟 H.264 软件编码器与解码器兜底实现，
//! 在硬件加速不可用、初始化失败或无 GPU 环境下提供稳定可靠的无缝回退。
//!
//! @author kongweiguang

use std::time::Instant;

use nndesk_application::{
    AppError,
    ports::media::{
        CapturedFrame, DecodedFrame, EncodedFrame, EncodedPacketMeta, EncoderConfig, PixelFormat,
        VideoDecoder, VideoEncoder,
    },
};
use nndesk_domain::VideoCodecKind;
use openh264::{
    OpenH264API, Timestamp,
    decoder::{Decoder, DecoderConfig, Flush},
    encoder::{
        BitRate, Complexity, Encoder, EncoderConfig as Oh264Config, FrameRate, FrameType,
        IntraFramePeriod, RateControlMode, SpsPpsStrategy, UsageType, VuiConfig,
    },
    formats::{YUVSlices, YUVSource},
};

use crate::{
    codec::annex_b::ParameterSetCache,
    color::{
        ColorSpace, I420Layout, Nv12Layout, bgra_to_i420_into, i420_planes_to_bgra_into,
        nv12_to_i420_into,
    },
};

/// 基于 OpenH264 的低延迟软件 H.264 编码器，复用内部 I420 暂存缓冲以消除稳态每帧堆分配。
pub struct OpenH264Encoder {
    encoder: Encoder,
    config: EncoderConfig,
    color_space: ColorSpace,
    i420_scratch: Vec<u8>,
    force_next_keyframe: bool,
    param_cache: ParameterSetCache,
}

impl OpenH264Encoder {
    /// 以低延迟实时屏幕共享参数创建 OpenH264 软编码器。
    pub fn new(config: EncoderConfig) -> Result<Self, AppError> {
        let encoder = build_openh264_encoder(&config)?;
        Ok(Self {
            encoder,
            config,
            color_space: ColorSpace::Bt709Limited,
            i420_scratch: Vec::new(),
            force_next_keyframe: true,
            param_cache: ParameterSetCache::new(),
        })
    }

    /// 构造复用内部 `i420_scratch` 缓冲的 `YUVSlices` 输入视图。
    fn prepare_i420_input(&mut self, frame: &CapturedFrame) -> Result<I420Layout, AppError> {
        let layout = I420Layout::packed(frame.width, frame.height)?;
        match frame.pixel_format {
            PixelFormat::Bgra8 => {
                bgra_to_i420_into(
                    &frame.data,
                    frame.stride,
                    layout,
                    self.color_space,
                    &mut self.i420_scratch,
                )?;
            }
            PixelFormat::Nv12 => {
                let nv12_layout = Nv12Layout::with_strides(
                    frame.width,
                    frame.height,
                    frame.stride,
                    frame.stride,
                )?;
                nv12_to_i420_into(&frame.data, nv12_layout, layout, &mut self.i420_scratch)?;
            }
            PixelFormat::I420 => {
                if frame.data.len() < layout.total_len {
                    return Err(AppError::Media("输入 I420 帧长度不足".to_owned()));
                }
                self.i420_scratch.clear();
                self.i420_scratch
                    .extend_from_slice(&frame.data[..layout.total_len]);
            }
            other => {
                return Err(AppError::Media(format!(
                    "OpenH264 软编码暂不支持像素格式 {other:?}"
                )));
            }
        }
        Ok(layout)
    }
}

impl VideoEncoder for OpenH264Encoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        self.encoder = build_openh264_encoder(cfg)?;
        self.config = cfg.clone();
        self.force_next_keyframe = true;
        self.param_cache.clear();
        Ok(())
    }

    fn request_keyframe(&mut self) {
        self.force_next_keyframe = true;
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let started = Instant::now();
        let layout = self.prepare_i420_input(frame)?;

        if self.force_next_keyframe {
            self.encoder.force_intra_frame();
            self.force_next_keyframe = false;
        }

        let (y, rest) = self.i420_scratch.split_at(layout.y_len);
        let (u, v) = rest.split_at(layout.u_len);
        let yuv = YUVSlices::new(
            (y, u, &v[..layout.v_len]),
            (layout.width as usize, layout.height as usize),
            (
                layout.y_stride as usize,
                layout.u_stride as usize,
                layout.v_stride as usize,
            ),
        );
        let timestamp = Timestamp::from_millis(frame.capture_timestamp_us / 1000);
        let bitstream = self
            .encoder
            .encode_at(&yuv, timestamp)
            .map_err(|err| AppError::Media(format!("OpenH264 编码失败：{err}")))?;

        out.clear();
        bitstream.write_vec(out);

        let summary = self
            .param_cache
            .inspect_and_update(VideoCodecKind::H264, out);
        self.param_cache
            .ensure_parameter_sets_on_idr(VideoCodecKind::H264, summary, out);
        let is_keyframe =
            matches!(bitstream.frame_type(), FrameType::IDR | FrameType::I) || summary.has_idr;

        Ok(EncodedPacketMeta {
            is_keyframe,
            encode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

/// 基于 OpenH264 的低延迟软件 H.264 解码器，输出标准 BGRA8 画面供渲染层直接消费。
pub struct OpenH264Decoder {
    decoder: Decoder,
    color_space: ColorSpace,
}

impl OpenH264Decoder {
    /// 创建立即冲刷单帧的低延迟 OpenH264 解码器。
    pub fn new() -> Result<Self, AppError> {
        let decoder = build_openh264_decoder()?;
        Ok(Self {
            decoder,
            color_space: ColorSpace::Bt709Limited,
        })
    }
}

impl VideoDecoder for OpenH264Decoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        if packet.payload.is_empty() {
            return Ok(None);
        }
        let started = Instant::now();
        let decoded = self
            .decoder
            .decode(&packet.payload)
            .map_err(|err| AppError::Media(format!("OpenH264 解码失败：{err}")))?;

        let Some(yuv) = decoded else {
            return Ok(None);
        };
        let (width, height) = yuv.dimensions();
        let (y_stride, u_stride, v_stride) = yuv.strides();
        let layout = I420Layout::with_strides(
            width as u32,
            height as u32,
            y_stride as u32,
            u_stride as u32,
            v_stride as u32,
        )?;
        let bgra_stride = (width as u32) * 4;
        let mut bgra = Vec::with_capacity((bgra_stride as usize) * height);
        i420_planes_to_bgra_into(
            yuv.y(),
            yuv.u(),
            yuv.v(),
            layout,
            self.color_space,
            bgra_stride,
            &mut bgra,
        )?;

        Ok(Some(DecodedFrame {
            frame_seq: packet.header.frame_seq,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            width: width as u32,
            height: height as u32,
            stride: bgra_stride,
            pixel_format: PixelFormat::Bgra8,
            data: bgra,
        }))
    }

    fn flush(&mut self) {
        let _ = self.decoder.flush_remaining();
        if let Ok(fresh) = build_openh264_decoder() {
            self.decoder = fresh;
        }
    }
}

/// 按实时远控屏幕共享参数构建底层 OpenH264 编码器实例。
fn build_openh264_encoder(cfg: &EncoderConfig) -> Result<Encoder, AppError> {
    let bps = cfg
        .bitrate_kbps
        .saturating_mul(1000)
        .clamp(256_000, 100_000_000);
    let fps = f32::from(cfg.target_fps.clamp(1, 240));
    let oh_cfg = Oh264Config::new()
        .bitrate(BitRate::from_bps(bps))
        .max_frame_rate(FrameRate::from_hz(fps))
        .rate_control_mode(RateControlMode::Bitrate)
        .usage_type(UsageType::ScreenContentRealTime)
        .complexity(Complexity::Low)
        .adaptive_quantization(false)
        .background_detection(false)
        .skip_frames(false)
        .sps_pps_strategy(SpsPpsStrategy::ConstantId)
        .intra_frame_period(IntraFramePeriod::from_num_frames(
            u32::from(cfg.target_fps.max(1)) * 2,
        ))
        .vui(VuiConfig::bt709())
        .debug(false);

    Encoder::with_api_config(OpenH264API::from_source(), oh_cfg)
        .map_err(|err| AppError::Media(format!("初始化 OpenH264 编码器失败：{err}")))
}

/// 构建带 `Flush::Flush` 低延迟单帧输出模式的底层 OpenH264 解码器。
fn build_openh264_decoder() -> Result<Decoder, AppError> {
    let dec_cfg = DecoderConfig::new()
        .flush_after_decode(Flush::Flush)
        .debug(false);
    Decoder::with_api_config(OpenH264API::from_source(), dec_cfg)
        .map_err(|err| AppError::Media(format!("初始化 OpenH264 解码器失败：{err}")))
}
