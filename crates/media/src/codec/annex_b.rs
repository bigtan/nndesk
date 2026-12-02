//! H.264 / HEVC Annex-B 比特流解析与参数集缓存：准确识别 IDR 关键帧，
//! 并在硬件编码器未随 IDR 重复输出 SPS/PPS/VPS 时自动前置补齐，确保解码端首帧即出图。
//!
//! @author kongweiguang

use nndesk_domain::VideoCodecKind;

/// 单个 Annex-B NAL 单元切片视图（`with_start_code` 包含起始码，`body` 紧随起始码之后）。
#[derive(Clone, Copy, Debug)]
pub struct AnnexBNal<'a> {
    pub with_start_code: &'a [u8],
    pub body: &'a [u8],
}

/// 单个编码访问单元的 NAL 语义扫描摘要。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AccessUnitSummary {
    pub has_idr: bool,
    pub has_sps: bool,
    pub has_pps: bool,
    pub has_vps: bool,
}

/// 参数集缓存器：持续捕获最新 VPS/SPS/PPS，在 IDR 缺失参数集时自动前置注入。
#[derive(Clone, Debug, Default)]
pub struct ParameterSetCache {
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl ParameterSetCache {
    /// 创建空参数集缓存。
    pub fn new() -> Self {
        Self::default()
    }

    /// 清空已缓存的参数集（用于重配分辨率或切换编码器时）。
    pub fn clear(&mut self) {
        self.vps = None;
        self.sps = None;
        self.pps = None;
    }

    /// 扫描单帧 Annex-B 比特流，更新最新参数集缓存并返回关键帧与参数集存在标记。
    pub fn inspect_and_update(&mut self, codec: VideoCodecKind, data: &[u8]) -> AccessUnitSummary {
        let mut summary = AccessUnitSummary::default();
        for nal in iter_annex_b_nals(data) {
            if nal.body.is_empty() {
                continue;
            }
            match codec {
                VideoCodecKind::H264 => {
                    let nal_type = nal.body[0] & 0x1F;
                    match nal_type {
                        5 => summary.has_idr = true,
                        7 => {
                            summary.has_sps = true;
                            self.sps = Some(nal.with_start_code.to_vec());
                        }
                        8 => {
                            summary.has_pps = true;
                            self.pps = Some(nal.with_start_code.to_vec());
                        }
                        _ => {}
                    }
                }
                VideoCodecKind::Hevc => {
                    let nal_type = (nal.body[0] >> 1) & 0x3F;
                    match nal_type {
                        19..=21 => summary.has_idr = true,
                        32 => {
                            summary.has_vps = true;
                            self.vps = Some(nal.with_start_code.to_vec());
                        }
                        33 => {
                            summary.has_sps = true;
                            self.sps = Some(nal.with_start_code.to_vec());
                        }
                        34 => {
                            summary.has_pps = true;
                            self.pps = Some(nal.with_start_code.to_vec());
                        }
                        _ => {}
                    }
                }
                VideoCodecKind::Av1 => {}
            }
        }
        summary
    }

    /// 若当前帧为 IDR 且缺少 SPS/PPS（或 HEVC 缺少 VPS），则将缓存的参数集前置到 `out` 顶部。
    pub fn ensure_parameter_sets_on_idr(
        &self,
        codec: VideoCodecKind,
        summary: AccessUnitSummary,
        out: &mut Vec<u8>,
    ) {
        if !summary.has_idr {
            return;
        }
        let mut prefix = Vec::new();
        match codec {
            VideoCodecKind::H264 => {
                if !summary.has_sps
                    && let Some(sps) = &self.sps
                {
                    prefix.extend_from_slice(sps);
                }
                if !summary.has_pps
                    && let Some(pps) = &self.pps
                {
                    prefix.extend_from_slice(pps);
                }
            }
            VideoCodecKind::Hevc => {
                if !summary.has_vps
                    && let Some(vps) = &self.vps
                {
                    prefix.extend_from_slice(vps);
                }
                if !summary.has_sps
                    && let Some(sps) = &self.sps
                {
                    prefix.extend_from_slice(sps);
                }
                if !summary.has_pps
                    && let Some(pps) = &self.pps
                {
                    prefix.extend_from_slice(pps);
                }
            }
            VideoCodecKind::Av1 => {}
        }
        if !prefix.is_empty() {
            prefix.extend_from_slice(out);
            *out = prefix;
        }
    }
}

/// 判断给定 Annex-B 比特流中是否包含 IDR 关键帧。
pub fn contains_idr(codec: VideoCodecKind, data: &[u8]) -> bool {
    let mut cache = ParameterSetCache::new();
    cache.inspect_and_update(codec, data).has_idr
}

/// 将 Annex-B 字节流拆分为各个 NAL 单元视图（同时兼容 3 字节 `00 00 01` 与 4 字节 `00 00 00 01` 起始码）。
pub fn iter_annex_b_nals(data: &[u8]) -> Vec<AnnexBNal<'_>> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, 3));
                i += 3;
                continue;
            }
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut nals = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let (start, sc_len) = starts[idx];
        let end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if end > start + sc_len {
            nals.push(AnnexBNal {
                with_start_code: &data[start..end],
                body: &data[start + sc_len..end],
            });
        }
    }
    nals
}
