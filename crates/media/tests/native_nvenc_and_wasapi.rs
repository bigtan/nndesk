//! Wave 5 真机验证与回归测试：
//! 1. D3D11 HLSL GPU BGRA8 → AYUV (4:4:4) 着色器 1px 红蓝细线锐度精度与 300 帧 P50/P95 性能；
//! 2. RTX 5080 原生 NVENC DirectX 11 真 4:4:4（含 H.264 SPS `profile_idc=244 / chroma_format_idc=3` 码流实测验证）
//!    与 10-bit HDR (P010) 显存零拷贝编码、热改码率；
//! 3. Windows WASAPI 默认设备变更监听器 (`IMMNotificationClient`) 与设备失效热重绑状态机及有界退出回归。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::AtomicU64},
    time::{Duration, Instant},
};

use nndesk_media::{AudioHotRebindTracker, build_pcm_audio_frame};

/// 验证音频热重绑状态机在设备失效、默认设备切换、无设备退避与恢复后的全状态转换。
#[test]
fn audio_hot_rebind_state_machine_handles_invalidation_backoff_and_recovery() {
    let epoch = Arc::new(AtomicU64::new(0));
    let backoff = Duration::from_millis(200);
    let mut tracker = AudioHotRebindTracker::new(Arc::clone(&epoch), backoff);
    let t0 = Instant::now();

    assert!(
        !tracker.should_attempt_rebind(false, t0),
        "初始稳态无变更且流正常时不应触发重绑"
    );

    // 1. 模拟底层 WASAPI 报告设备失效（AUDCLNT_E_DEVICE_INVALIDATED）。
    tracker.mark_invalidated();
    assert!(tracker.should_attempt_rebind(false, t0));
    tracker.record_rebind_success(t0);
    assert_eq!(tracker.rebind_count(), 1);
    assert_eq!(tracker.consecutive_failures(), 0);
    assert!(!tracker.should_attempt_rebind(false, t0));

    // 2. 模拟用户插拔耳机导致默认输出设备切换（代数递增），退避期内应防抖抑制。
    tracker.bump_epoch();
    assert!(
        !tracker.should_attempt_rebind(false, t0 + Duration::from_millis(50)),
        "退避窗口内不得高频忙等重建"
    );
    let t1 = t0 + Duration::from_millis(250);
    assert!(tracker.should_attempt_rebind(false, t1));

    // 3. 模拟全部扬声器拔出导致一次重绑失败，退避窗口后重新接入恢复成功。
    tracker.record_rebind_failure(t1);
    assert_eq!(tracker.consecutive_failures(), 1);
    assert!(!tracker.should_attempt_rebind(true, t1 + Duration::from_millis(100)));
    let t2 = t1 + Duration::from_millis(260);
    assert!(tracker.should_attempt_rebind(true, t2));
    tracker.record_rebind_success(t2);
    assert_eq!(tracker.rebind_count(), 2);
    assert_eq!(tracker.consecutive_failures(), 0);
    assert!(!tracker.should_attempt_rebind(false, t2 + Duration::from_millis(10)));
}

#[cfg(windows)]
mod win_wave5_tests {
    use super::*;

    use nndesk_application::ports::media::{
        AudioCapturer, AudioPlayer, CapturedFrame, EncoderConfig, PixelFormat, VideoEncoder,
    };
    use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
    use nndesk_media::{
        CpalAudioCapturer, CpalAudioPlayer, D3d11Yuv444ShaderConverter, NvencNativeEncoder,
        WasapiDefaultDeviceWatcher, is_native_nvenc_dll_available,
        is_wasapi_device_invalidated_error, probe_local_codecs, probe_native_nvenc_capabilities,
    };
    use windows::{
        Win32::{
            Graphics::{
                Direct3D::{
                    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
                },
                Direct3D11::{
                    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
                    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
                    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11Resource,
                    ID3D11Texture2D,
                },
                Dxgi::Common::{
                    DXGI_FORMAT_AYUV, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_P010,
                    DXGI_SAMPLE_DESC,
                },
            },
            System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
        },
        core::Interface,
    };

    /// 计算微秒样本切片的第 `pct` 百分位。
    fn percentile_us(samples: &mut [u64], pct: usize) -> u64 {
        if samples.is_empty() {
            return 0;
        }
        samples.sort_unstable();
        samples[((samples.len() - 1) * pct) / 100]
    }

    /// 构造 1px 交替红蓝竖线高锐度测试图（偶数像素纯红 R=240,G=20,B=20，奇数像素纯蓝 R=20,G=20,B=240），
    /// 4:2:0 色度抽样会将其糊成灰紫，仅真 4:4:4 可逐像素无损保留红蓝边界。
    fn make_1px_red_blue_stripes_bgra(width: u32, height: u32) -> Vec<u8> {
        let w = width as usize;
        let h = height as usize;
        let mut bgra = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let off = (y * w + x) * 4;
                if x % 2 == 0 {
                    // 纯红 BGRA=(20, 20, 240, 255)
                    bgra[off] = 20;
                    bgra[off + 1] = 20;
                    bgra[off + 2] = 240;
                    bgra[off + 3] = 255;
                } else {
                    // 纯蓝 BGRA=(240, 20, 20, 255)
                    bgra[off] = 240;
                    bgra[off + 1] = 20;
                    bgra[off + 2] = 20;
                    bgra[off + 3] = 255;
                }
            }
        }
        bgra
    }

    /// 在给定 D3D11 设备上创建带初始像素的 BGRA8 GPU 纹理。
    fn create_bgra_gpu_texture(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) -> ID3D11Texture2D {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: bgra.as_ptr().cast(),
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        // SAFETY: `bgra` 长度满足 `width * height * 4`。
        unsafe {
            device
                .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
                .expect("创建 BGRA GPU 纹理成功");
        }
        tex.expect("BGRA 纹理非空")
    }

    /// 从 H.264 Annex-B 比特流中定位首个 SPS NAL 单元（type 7），解析 `profile_idc` 与 `chroma_format_idc`。
    fn parse_h264_sps_profile_and_chroma(annex_b: &[u8]) -> Option<(u8, u32)> {
        let mut i = 0usize;
        while i + 4 < annex_b.len() {
            let start_len = if annex_b[i..].starts_with(&[0, 0, 0, 1]) {
                4
            } else if annex_b[i..].starts_with(&[0, 0, 1]) {
                3
            } else {
                i += 1;
                continue;
            };
            let nal_start = i + start_len;
            if nal_start >= annex_b.len() {
                break;
            }
            let nal_type = annex_b[nal_start] & 0x1F;
            let mut nal_end = annex_b.len();
            let mut j = nal_start + 1;
            while j + 3 <= annex_b.len() {
                if annex_b[j..].starts_with(&[0, 0, 1]) || annex_b[j..].starts_with(&[0, 0, 0, 1]) {
                    nal_end = j;
                    break;
                }
                j += 1;
            }
            if nal_type == 7 && nal_end > nal_start + 4 {
                // 去除防竞争字节 0x03 得到 RBSP，SPS 头部依次为 profile_idc(8), constraint(8), level_idc(8), seq_param_set_id(ue), chroma_format_idc(ue)
                let raw = &annex_b[nal_start + 1..nal_end];
                let mut rbsp = Vec::with_capacity(raw.len());
                let mut k = 0usize;
                while k < raw.len() {
                    if k + 2 < raw.len() && raw[k] == 0 && raw[k + 1] == 0 && raw[k + 2] == 3 {
                        rbsp.push(0);
                        rbsp.push(0);
                        k += 3;
                    } else {
                        rbsp.push(raw[k]);
                        k += 1;
                    }
                }
                if rbsp.len() < 4 {
                    return None;
                }
                let profile_idc = rbsp[0];
                let mut bit_pos = 24usize; // 跳过 profile_idc + constraint_flags + level_idc
                let _sps_id = read_ue_golomb(&rbsp, &mut bit_pos)?;
                let chroma_format_idc = if matches!(
                    profile_idc,
                    100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
                ) {
                    read_ue_golomb(&rbsp, &mut bit_pos)?
                } else {
                    1
                };
                return Some((profile_idc, chroma_format_idc));
            }
            i = nal_end;
        }
        None
    }

    /// 读取指数哥伦布无符号编码 `ue(v)`。
    fn read_ue_golomb(rbsp: &[u8], bit_pos: &mut usize) -> Option<u32> {
        let mut leading_zeros = 0u32;
        while read_bit(rbsp, bit_pos)? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        let mut suffix = 0u32;
        for _ in 0..leading_zeros {
            suffix = (suffix << 1) | u32::from(read_bit(rbsp, bit_pos)?);
        }
        Some(((1u32 << leading_zeros) - 1) + suffix)
    }

    /// 从字节切片按大端位序读取 1 bit。
    fn read_bit(bytes: &[u8], bit_pos: &mut usize) -> Option<u8> {
        let byte_idx = *bit_pos / 8;
        let bit_idx = 7 - (*bit_pos % 8);
        let b = *bytes.get(byte_idx)?;
        *bit_pos += 1;
        Some((b >> bit_idx) & 1)
    }

    /// 300 帧 1080p D3D11 HLSL BGRA8 → AYUV (4:4:4) 着色器性能与 1px 红蓝竖线逐像素精度验证。
    #[test]
    fn d3d11_hlsl_bgra_to_ayuv_shader_1px_crisp_accuracy_and_perf() {
        let width = 1920u32;
        let height = 1080u32;
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut dev = None;
        let mut ctx = None;
        // SAFETY: 创建硬件 D3D11 设备验证 HLSL 着色器。
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )
            .expect("创建硬件 D3D11 设备成功");
        }
        let device = dev.expect("D3D11Device 非空");
        let context = ctx.expect("D3D11DeviceContext 非空");

        let stripes = make_1px_red_blue_stripes_bgra(width, height);
        let src_tex = create_bgra_gpu_texture(&device, width, height, &stripes);
        let mut shader = D3d11Yuv444ShaderConverter::new(device.clone(), &context, width, height)
            .expect("编译并初始化 D3D11 HLSL AYUV 着色器成功");

        let mut times_us = Vec::with_capacity(300);
        let mut last_tex = None;
        for _ in 0..300 {
            let t0 = Instant::now();
            let out_tex = shader
                .convert_bgra_to_ayuv(&src_tex)
                .expect("HLSL BGRA->AYUV 显存转换成功");
            times_us.push(t0.elapsed().as_micros() as u64);
            last_tex = Some(out_tex);
        }

        let p50 = percentile_us(&mut times_us, 50);
        let p95 = percentile_us(&mut times_us, 95);
        println!("[PERF] 1080p D3D11 HLSL BGRA->AYUV 4:4:4 (300 frames): P50={p50}us P95={p95}us");

        // 回读 AYUV 纹理并逐像素校验第 540 行连续 16 个 1px 红/蓝交替像素无色度发糊。
        let ayuv_tex = last_tex.expect("存在末帧 AYUV 纹理");
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: 回读 AYUV staging 纹理校验 `[V, U, Y, 255]` 逐像素值。
        unsafe {
            ayuv_tex.GetDesc(&mut desc);
            assert_eq!(desc.Format, DXGI_FORMAT_AYUV);
            let mut stg_desc = desc;
            stg_desc.Usage = D3D11_USAGE_STAGING;
            stg_desc.BindFlags = 0;
            stg_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut stg = None;
            device
                .CreateTexture2D(&stg_desc, None, Some(&mut stg))
                .expect("创建 AYUV staging 成功");
            let stg = stg.expect("staging 非空");
            let dst: ID3D11Resource = stg.cast().expect("stg -> res");
            let src: ID3D11Resource = ayuv_tex.cast().expect("ayuv -> res");
            context.CopyResource(&dst, &src);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("映射 AYUV staging 成功");
            let base = mapped.pData.cast::<u8>();
            let pitch = mapped.RowPitch as usize;
            let row = base.add(540 * pitch);
            for x in 100..116usize {
                let v = *row.add(x * 4);
                let u = *row.add(x * 4 + 1);
                let y = *row.add(x * 4 + 2);
                let a = *row.add(x * 4 + 3);
                assert_eq!(a, 255, "AYUV alpha 通道应恒为 255");
                if x % 2 == 0 {
                    // 红像素：BT.709 期望 Y≈72, U≈100, V≈222
                    assert!(
                        v >= 200 && u <= 115 && (60..=90).contains(&y),
                        "偶数 1px 红线像素 x={x} 发生色度发糊或偏色：Y={y}, U={u}, V={v}"
                    );
                } else {
                    // 蓝像素：BT.709 期望 Y≈46, U≈222, V≈114
                    assert!(
                        u >= 200 && v <= 125 && (32..=62).contains(&y),
                        "奇数 1px 蓝线像素 x={x} 发生色度发糊或偏色：Y={y}, U={u}, V={v}"
                    );
                }
            }
            context.Unmap(&dst, 0);
        }
    }

    /// 验证 RTX 5080 原生 NVENC 真 4:4:4（H.264 SPS 码流级校验 + HEVC FREXT）、10-bit HDR (P010)
    /// 纯 VRAM 零拷贝编码性能与热改码率。
    #[test]
    fn native_nvenc_true_444_h264_hevc_and_10bit_hdr_vram_benchmark() {
        assert!(
            is_native_nvenc_dll_available(),
            "本机 RTX 5080 必须能够动态加载 nvEncodeAPI64.dll"
        );
        let caps = probe_native_nvenc_capabilities().expect("RTX 5080 原生 NVENC 能力探测成功");
        println!("[NVENC-NATIVE] Capabilities: {caps:?}");
        assert!(caps.supports_h264 && caps.supports_hevc);
        assert!(
            caps.h264_yuv444 && caps.hevc_yuv444,
            "RTX 5080 应支持真 4:4:4 编码"
        );
        assert!(caps.hevc_10bit, "RTX 5080 应支持 HEVC 10-bit HDR 编码");

        // 回归校验：probe_local_codecs().host_capabilities() 必须如实对外宣告 4:4:4 与 10-bit 编码能力，
        // 同时 viewer_capabilities() 与双向 capabilities 不虚报。
        let report = probe_local_codecs();
        let host_caps = report.host_capabilities();
        assert!(
            host_caps.supports_yuv444 && host_caps.supports_hdr10,
            "RTX 5080 被控端能力声明应如实开启 supports_yuv444 & supports_hdr10，实际 {host_caps:?}"
        );
        assert!(
            !report.viewer_capabilities().supports_yuv444
                && !report.viewer_capabilities().supports_hdr10
        );

        let width = 1920u32;
        let height = 1080u32;
        let stripes = make_1px_red_blue_stripes_bgra(width, height);

        // 1. 原生 NVENC H.264 真 4:4:4（纯 VRAM HLSL AYUV → NVENC）
        let cfg_h264_444 = EncoderConfig {
            width,
            height,
            target_fps: 60,
            bitrate_kbps: 30_000,
            chroma: ChromaSubsampling::Yuv444,
            color_depth: ColorDepth::Bit8,
            intra_refresh: false,
        };
        let mut h264_444 = NvencNativeEncoder::new(VideoCodecKind::H264, cfg_h264_444.clone())
            .expect("初始化原生 NVENC H.264 4:4:4 成功");
        assert_eq!(h264_444.negotiated_format().dxgi_format, DXGI_FORMAT_AYUV);
        assert!(h264_444.negotiated_format().is_chroma_444());

        let gpu_stripes_h264 =
            create_bgra_gpu_texture(h264_444.d3d11_device(), width, height, &stripes);
        let mut out = Vec::with_capacity(512 * 1024);
        let mut h264_times = Vec::with_capacity(120);
        for i in 0..120u64 {
            let t0 = Instant::now();
            let meta = h264_444
                .encode_d3d11_texture(&gpu_stripes_h264, i * 16_666, &mut out)
                .expect("原生 NVENC H.264 4:4:4 编码成功");
            h264_times.push(t0.elapsed().as_micros() as u64);
            assert!(meta.is_chroma_444, "必须如实上报 is_chroma_444 = true");
            assert!(!out.is_empty());
            if i == 0 {
                assert!(meta.is_keyframe, "首帧必须为 IDR");
                let (profile_idc, chroma_idc) = parse_h264_sps_profile_and_chroma(&out)
                    .expect("首帧 Annex-B 必须携带合法 H.264 SPS");
                assert_eq!(
                    profile_idc, 244,
                    "H.264 4:4:4 真实码流 SPS profile_idc 必须为 244 (High 4:4:4 Predictive)"
                );
                assert_eq!(
                    chroma_idc, 3,
                    "H.264 4:4:4 真实码流 SPS chroma_format_idc 必须为 3 (YUV 4:4:4)"
                );
            }
        }
        // 热改码率回归验证：不更换 D3D11 设备指针且立即编码成功。
        let dev_before = h264_444.d3d11_device().as_raw() as usize;
        let mut lower_bitrate = cfg_h264_444;
        lower_bitrate.bitrate_kbps = 18_000;
        h264_444
            .reconfigure(&lower_bitrate)
            .expect("原生 NVENC 热改码率成功");
        assert_eq!(dev_before, h264_444.d3d11_device().as_raw() as usize);
        let reconf_meta = h264_444
            .encode_d3d11_texture(&gpu_stripes_h264, 2_000_000, &mut out)
            .expect("热改码率后编码成功");
        assert!(reconf_meta.is_chroma_444 && !out.is_empty());

        let h264_p50 = percentile_us(&mut h264_times, 50);
        let h264_p95 = percentile_us(&mut h264_times, 95);

        // 2. 原生 NVENC HEVC 真 4:4:4（纯 VRAM HLSL AYUV → NVENC FREXT）
        let cfg_hevc_444 = EncoderConfig {
            width,
            height,
            target_fps: 60,
            bitrate_kbps: 30_000,
            chroma: ChromaSubsampling::Yuv444,
            color_depth: ColorDepth::Bit8,
            intra_refresh: false,
        };
        let mut hevc_444 = NvencNativeEncoder::new(VideoCodecKind::Hevc, cfg_hevc_444)
            .expect("初始化原生 NVENC HEVC 4:4:4 成功");
        assert_eq!(hevc_444.negotiated_format().dxgi_format, DXGI_FORMAT_AYUV);
        let gpu_stripes_hevc =
            create_bgra_gpu_texture(hevc_444.d3d11_device(), width, height, &stripes);
        let mut hevc_444_times = Vec::with_capacity(120);
        for i in 0..120u64 {
            let t0 = Instant::now();
            let meta = hevc_444
                .encode_d3d11_texture(&gpu_stripes_hevc, i * 16_666, &mut out)
                .expect("原生 NVENC HEVC 4:4:4 编码成功");
            hevc_444_times.push(t0.elapsed().as_micros() as u64);
            assert!(meta.is_chroma_444 && !out.is_empty());
        }
        let hevc_444_p50 = percentile_us(&mut hevc_444_times, 50);
        let hevc_444_p95 = percentile_us(&mut hevc_444_times, 95);

        // 3. 原生 NVENC HEVC 10-bit HDR（纯 VRAM VideoProcessor P010 → NVENC Main10）
        let cfg_hevc_10bit = EncoderConfig {
            width,
            height,
            target_fps: 60,
            bitrate_kbps: 25_000,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit10,
            intra_refresh: false,
        };
        let mut hevc_10bit = NvencNativeEncoder::new(VideoCodecKind::Hevc, cfg_hevc_10bit)
            .expect("初始化原生 NVENC HEVC 10-bit 成功");
        assert_eq!(hevc_10bit.negotiated_format().dxgi_format, DXGI_FORMAT_P010);
        assert!(hevc_10bit.negotiated_format().is_hdr10());
        let gpu_stripes_10 =
            create_bgra_gpu_texture(hevc_10bit.d3d11_device(), width, height, &stripes);
        let mut hevc_10_times = Vec::with_capacity(120);
        for i in 0..120u64 {
            let t0 = Instant::now();
            let meta = hevc_10bit
                .encode_d3d11_texture(&gpu_stripes_10, i * 16_666, &mut out)
                .expect("原生 NVENC HEVC 10-bit 编码成功");
            hevc_10_times.push(t0.elapsed().as_micros() as u64);
            assert!(meta.is_hdr10 && !out.is_empty());
        }
        let hevc_10_p50 = percentile_us(&mut hevc_10_times, 50);
        let hevc_10_p95 = percentile_us(&mut hevc_10_times, 95);

        println!(
            "[PERF] 1080p Native NVENC VRAM Zero-Copy (120 frames): H264-444 P50={h264_p50}us P95={h264_p95}us | HEVC-444 P50={hevc_444_p50}us P95={hevc_444_p95}us | HEVC-10bit P50={hevc_10_p50}us P95={hevc_10_p95}us"
        );
    }

    /// 回归测试：`NvencNativeEncoder::encode` 对非法 BGRA8 `stride` 与截断短缓冲必须返回错误而非越界读。
    #[test]
    fn native_nvenc_rejects_invalid_bgra_stride_and_truncated_buffer() {
        let cfg = EncoderConfig {
            width: 320,
            height: 180,
            target_fps: 60,
            bitrate_kbps: 2_000,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit8,
            intra_refresh: false,
        };
        let mut encoder = NvencNativeEncoder::new(VideoCodecKind::H264, cfg)
            .expect("初始化原生 NVENC H.264 成功");
        let mut out = Vec::new();

        // 1. 非法 stride（小于 width * 4 = 1280）
        let bad_stride_frame = CapturedFrame {
            display_id: 0,
            width: 320,
            height: 180,
            stride: 640,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1,
            dirty_rects: Vec::new(),
            data: vec![0u8; 320 * 180 * 4],
            cursor: None,
        };
        assert!(
            encoder.encode(&bad_stride_frame, &mut out).is_err(),
            "stride < width * 4 必须被明确拒绝"
        );

        // 2. 截断短缓冲（总字节数不足 (height - 1) * stride + width * 4）
        let truncated_frame = CapturedFrame {
            display_id: 0,
            width: 320,
            height: 180,
            stride: 320 * 4,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 2,
            dirty_rects: Vec::new(),
            data: vec![0u8; 320 * 100 * 4],
            cursor: None,
        };
        assert!(
            encoder.encode(&truncated_frame, &mut out).is_err(),
            "截断的 BGRA8 缓冲必须被明确拒绝"
        );
    }

    /// 验证 Windows WASAPI `IMMNotificationClient` 在独立受管 MTA 线程中的生命周期安全：
    /// 不污染调用方 STA 套间、支持跨线程创建→移交另一线程安全析构反注册，及音频热重绑有界退出。
    #[test]
    fn wasapi_notification_watcher_lifecycle_and_audio_hot_rebind_smoke() {
        assert!(is_wasapi_device_invalidated_error("HRESULT 0x88890004"));
        assert!(is_wasapi_device_invalidated_error(
            "AUDCLNT_E_DEVICE_INVALIDATED"
        ));
        assert!(!is_wasapi_device_invalidated_error(
            "temporary buffer underrun"
        ));

        // 回归测试：在 STA 线程中创建监听器（不污染 STA），再移交至另一独立线程析构反注册。
        let sta_handle = std::thread::spawn(|| {
            // SAFETY: 独立测试线程显式初始化为 STA，模拟 GPUI UI 主线程套间环境。
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            assert!(hr.is_ok(), "测试线程初始化 STA 成功：{hr:?}");
            let watcher = WasapiDefaultDeviceWatcher::new_render_watcher()
                .expect("在 STA 线程上创建独立 MTA WASAPI 监听器应成功且不冲突");
            assert_eq!(watcher.epoch(), 0);
            // SAFETY: 与上方 STA 初始化配对释放。
            unsafe { CoUninitialize() };
            watcher
        });
        let moved_watcher = sta_handle.join().expect("STA 创建线程正常返回");
        let drop_handle = std::thread::spawn(move || {
            drop(moved_watcher);
        });
        drop_handle
            .join()
            .expect("跨线程析构 WASAPI 监听器正常完成");

        // 连续 8 轮注册与析构反注册，验证零 COM 引用计数异常或线程泄漏。
        for _ in 0..8 {
            let watcher = WasapiDefaultDeviceWatcher::new_render_watcher()
                .expect("注册 Windows WASAPI 默认设备监听器成功");
            assert_eq!(watcher.epoch(), 0);
            drop(watcher);
        }

        // 若当前主机存在活跃音频端点，实测采集器与播放器的热重绑触发与有界析构回收。
        if let Ok(mut capturer) = CpalAudioCapturer::new_system_loopback() {
            capturer.trigger_device_rebind();
            let _ = capturer.capture_next(20);
            assert!(
                capturer.rebind_count() >= 1,
                "触发默认设备变更后音频采集器应完成一次热重绑"
            );
            drop(capturer);
        }

        if let Ok(mut player) = CpalAudioPlayer::new() {
            player.set_muted(true);
            player.set_volume(0.42);
            player.trigger_device_rebind();
            let silent = vec![0.0f32; 480];
            let frame = build_pcm_audio_frame(1, 0, 2, 5, &silent);
            player.play(&frame).expect("热重绑后播放静音帧成功");
            assert!(
                player.rebind_count() >= 1,
                "触发默认设备变更后音频播放器应完成一次热重绑"
            );
            drop(player);
        }
    }
}
