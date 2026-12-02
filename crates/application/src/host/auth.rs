//! 被控端鉴权核验器与能力协商降级算法（4:4:4 / HDR10 硬件能力求交集）。
//!
//! @author kongweiguang

use chrono::{DateTime, Utc};
use nndesk_domain::{
    ChromaSubsampling, ColorDepth, EndpointIdentity, StreamProfile, TemporaryPin, VideoCodecKind,
};
use nndesk_protocol::{
    AuthMethod, AuthProof, CodecCapabilities, DisplayDescriptor, StreamNegotiation,
};
use uuid::Uuid;

use crate::{ports::media::H264ProfileHint, viewer::handshake::compute_auth_proof_digest};

/// 被控端鉴权核验器抽象，允许按需注入 Argon2 无人值守密码核验或系统密钥库核验。
pub trait HostAuthVerifier: Send + Sync {
    /// 核验客户端提交的挑战响应证明，返回是否通过。
    fn verify_proof(
        &self,
        peer: &EndpointIdentity,
        nonce: &[u8; 32],
        proof: &AuthProof,
        active_pin: Option<&TemporaryPin>,
        unattended_secret: Option<&[u8]>,
        now: DateTime<Utc>,
    ) -> bool;
}

/// 默认挑战响应核验器：支持临时 PIN、无人值守共享密钥与受信任节点公钥直通。
#[derive(Clone, Debug, Default)]
pub struct DefaultHostAuthVerifier;

impl HostAuthVerifier for DefaultHostAuthVerifier {
    fn verify_proof(
        &self,
        _peer: &EndpointIdentity,
        nonce: &[u8; 32],
        proof: &AuthProof,
        active_pin: Option<&TemporaryPin>,
        unattended_secret: Option<&[u8]>,
        now: DateTime<Utc>,
    ) -> bool {
        match proof.method {
            AuthMethod::TemporaryPin => {
                let Some(pin) = active_pin else {
                    return false;
                };
                if !pin.is_active(now) {
                    return false;
                }
                let expected =
                    compute_auth_proof_digest(nonce, &proof.client_nonce, pin.code().as_bytes());
                constant_time_eq(&expected, &proof.proof_bytes)
            }
            AuthMethod::UnattendedPassword => {
                let Some(secret) = unattended_secret else {
                    return false;
                };
                let expected = compute_auth_proof_digest(nonce, &proof.client_nonce, secret);
                constant_time_eq(&expected, &proof.proof_bytes)
            }
            AuthMethod::TrustedPeerKey => {
                // 受信任对端已完成 Iroh TLS 1.3 Ed25519 公钥强认证，额外核验 nonce 绑定防重放。
                let expected =
                    compute_auth_proof_digest(nonce, &proof.client_nonce, b"trusted-peer");
                constant_time_eq(&expected, &proof.proof_bytes)
            }
        }
    }
}

/// 双方编解码能力求交集：在任一端不支持 4:4:4 或 HDR10 时自动优雅降级，绝不硬编码失败；
/// 对 `H264` 强制钳制为 `Yuv420` + `Bit8`，防止 Windows MFT / OpenH264 解码器因不支持 H.264 10-bit/4:4:4 导致黑屏。
pub fn negotiate_stream_parameters(
    requested: &StreamProfile,
    client_caps: &CodecCapabilities,
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> StreamNegotiation {
    let selected_codec = select_common_codec(
        requested.preferred_codec,
        &client_caps.supported_codecs,
        &host_caps.supported_codecs,
    );
    let codec_supports_extended_format = selected_codec != VideoCodecKind::H264;
    let chroma = if codec_supports_extended_format
        && requested.chroma == ChromaSubsampling::Yuv444
        && client_caps.supports_yuv444
        && host_caps.supports_yuv444
    {
        ChromaSubsampling::Yuv444
    } else {
        ChromaSubsampling::Yuv420
    };
    let color_depth = if codec_supports_extended_format
        && requested.color_depth == ColorDepth::Bit10
        && client_caps.supports_hdr10
        && host_caps.supports_hdr10
    {
        ColorDepth::Bit10
    } else {
        ColorDepth::Bit8
    };

    let primary = displays
        .iter()
        .find(|item| item.is_primary)
        .or_else(|| displays.first());
    let (display_id, disp_w, disp_h, disp_hz) = primary.map_or((0, 1920, 1080, 60), |item| {
        (item.id, item.width, item.height, item.refresh_hz)
    });

    let width = disp_w.min(client_caps.max_width).min(host_caps.max_width);
    let height = disp_h.min(client_caps.max_height).min(host_caps.max_height);
    let target_fps = requested
        .target_fps
        .min(client_caps.max_fps)
        .min(host_caps.max_fps)
        .min(disp_hz.max(60))
        .max(1);
    let initial_bitrate_kbps = requested
        .min_bitrate_kbps
        .saturating_add(requested.max_bitrate_kbps)
        / 2;
    let audio_enabled =
        requested.audio_enabled && client_caps.supports_opus_audio && host_caps.supports_opus_audio;

    StreamNegotiation {
        selected_codec,
        chroma,
        color_depth,
        width,
        height,
        target_fps,
        initial_bitrate_kbps,
        display_id,
        audio_enabled,
    }
}

/// 根据对端解码能力推导 H.264 编码档次提示：当对端声明 `prefers_constrained_baseline` 时
/// 自动降级为 `ConstrainedBaseline`，防止 OpenH264 软解遇到 High Profile 8x8 DCT 花屏或解不出帧。
pub const fn resolve_h264_profile_hint(peer_caps: &CodecCapabilities) -> H264ProfileHint {
    if peer_caps.prefers_constrained_baseline {
        H264ProfileHint::ConstrainedBaseline
    } else {
        H264ProfileHint::High
    }
}

/// 生成 32 字节一次性挑战 `nonce`，防止跨连接重放攻击。
pub fn generate_challenge_nonce() -> [u8; 32] {
    let mut nonce = [0u8; 32];
    nonce[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    nonce[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    nonce
}

/// 按首选编解码器优先、其次 HEVC → H.264 → AV1 的稳定顺序选择共同支持的视频编码格式。
fn select_common_codec(
    preferred: VideoCodecKind,
    client: &[VideoCodecKind],
    host: &[VideoCodecKind],
) -> VideoCodecKind {
    let candidates = [
        preferred,
        VideoCodecKind::Hevc,
        VideoCodecKind::H264,
        VideoCodecKind::Av1,
    ];
    for candidate in candidates {
        if client.contains(&candidate) && host.contains(&candidate) {
            return candidate;
        }
    }
    VideoCodecKind::H264
}

/// 恒定时间字节比较，避免认证校验暴露时序侧信道。
fn constant_time_eq(lhs: &[u8], rhs: &[u8]) -> bool {
    if lhs.len() != rhs.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in lhs.iter().zip(rhs.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}
