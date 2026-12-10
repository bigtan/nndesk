//! Windows DXGI HDR / WCG（scRGB FP16）→ SDR（sRGB BGRA8）归一化数学、色彩空间区分、
//! 动态状态迁移及降级故障分类回归测试（移植自 RustDesk PR #16033）。
//!
//! @author kongweiguang

use nndesk_media::{
    DISPLAYCONFIG_SDR_WHITE_LEVEL_DEFAULT, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020_RAW,
    HDR_OUTPUT_STATE_REFRESH_INTERVAL, HdrOutputState, HdrTonemapFailureKind,
    SRGB_LINEAR_THRESHOLD, evaluate_hdr_output_state_transition, hdr_tonemap_cbuffer_params,
    is_hdr10_dxgi_color_space, linear_scrgb_to_srgb_channel, sdr_white_level_to_inv_scale,
    should_mark_hdr_tonemap_unavailable, tonemap_scrgb_pixel_to_bgra8,
};

/// 验证 `DISPLAYCONFIG_SDR_WHITE_LEVEL`（1000 == 80 nits）到 `inv_sdr_white` 常量缓冲参数的换算精度与零值防呆。
#[test]
fn sdr_white_level_scaling_matches_displayconfig_units() {
    assert_eq!(DISPLAYCONFIG_SDR_WHITE_LEVEL_DEFAULT, 1000);
    assert_eq!(HDR_OUTPUT_STATE_REFRESH_INTERVAL.as_secs(), 1);

    // WCG（None）、异常零值（Some(0)）及 80 nits 基准（Some(1000)）均应保持 1.0。
    assert!((sdr_white_level_to_inv_scale(None) - 1.0).abs() < 1e-6);
    assert!((sdr_white_level_to_inv_scale(Some(0)) - 1.0).abs() < 1e-6);
    assert!((sdr_white_level_to_inv_scale(Some(1000)) - 1.0).abs() < 1e-6);

    // 200 nits = 2500 -> inv_sdr_white = 0.4；400 nits = 5000 -> inv_sdr_white = 0.2。
    assert!((sdr_white_level_to_inv_scale(Some(2500)) - 0.4).abs() < 1e-6);
    assert!((sdr_white_level_to_inv_scale(Some(5000)) - 0.2).abs() < 1e-6);

    let cbuf = hdr_tonemap_cbuffer_params(Some(2500));
    assert!((cbuf[0] - 0.4).abs() < 1e-6);
    assert_eq!([cbuf[1], cbuf[2], cbuf[3]], [0.0, 0.0, 0.0]);
}

/// 验证 scRGB → sRGB 传递函数、负值/超白钳位及 HDR 200 nits 桌面 SDR 中灰/白点 1:1 还原（消除泛白根因）。
#[test]
fn scrgb_to_srgb_normalization_restores_sdr_midgray_and_prevents_washout() {
    // 1. 负值 scRGB（广色域越界）必须安全钳位至 0.0，绝不能在 pow(_, 1/2.4) 产生 NaN。
    assert_eq!(linear_scrgb_to_srgb_channel(-0.25, 0.4), 0.0);
    assert_eq!(linear_scrgb_to_srgb_channel(0.0, 0.4), 0.0);

    // 2. 低亮度线性段（<= 0.0031308）严格遵循 12.92 * lin，且在分段阈值处连续。
    let lo = linear_scrgb_to_srgb_channel(0.001, 1.0);
    assert!((lo - 0.012_92).abs() < 1e-6);
    let at_thresh = linear_scrgb_to_srgb_channel(SRGB_LINEAR_THRESHOLD, 1.0);
    let above_thresh = linear_scrgb_to_srgb_channel(SRGB_LINEAR_THRESHOLD + 1e-6, 1.0);
    assert!((at_thresh - above_thresh).abs() < 1e-4);

    // 3. 典型 Windows HDR（SDR 亮度 200 nits => DISPLAYCONFIG_SDR_WHITE_LEVEL = 2500，scRGB 白点 = 2.5）：
    //    sRGB 0.5 中灰对应的线性亮度约为 0.214041，在 200 nits HDR 桌面上存储为 0.214041 * 2.5 = 0.535103。
    let sdr_midgray_linear = 0.214_041_f32;
    let hdr_200nit_midgray_scrgb = sdr_midgray_linear * 2.5;
    let bgra_fixed = tonemap_scrgb_pixel_to_bgra8(
        [
            hdr_200nit_midgray_scrgb,
            hdr_200nit_midgray_scrgb,
            hdr_200nit_midgray_scrgb,
        ],
        Some(2500),
    );
    assert!(
        bgra_fixed[0].abs_diff(128) <= 1
            && bgra_fixed[1].abs_diff(128) <= 1
            && bgra_fixed[2].abs_diff(128) <= 1
            && bgra_fixed[3] == 0xFF,
        "200 nits HDR 桌面 SDR 中灰归一化后应还原为 ~128，实际 {bgra_fixed:?}"
    );

    // 对比未除以 SDR 白电平（模拟旧版直接裁切）时，同一像素会过曝至 ~193（画面泛白）。
    let bgra_unscaled = tonemap_scrgb_pixel_to_bgra8(
        [
            hdr_200nit_midgray_scrgb,
            hdr_200nit_midgray_scrgb,
            hdr_200nit_midgray_scrgb,
        ],
        None,
    );
    assert!(
        bgra_unscaled[0] >= 190,
        "未归一化时 200 nits 中灰应明显过曝（>=190），实际 {bgra_unscaled:?}"
    );

    // 4. SDR 白点（2.5）与 HDR 超白高光（6.0）均安全映射为 255，且验证 BGRA 通道顺序 [B, G, R, 255]。
    let bgra_primary = tonemap_scrgb_pixel_to_bgra8([2.5, 0.0, 6.0], Some(2500));
    assert_eq!(bgra_primary, [255, 0, 255, 255]);

    // 5. WCG（Advanced Color SDR，sdr_white_level = None）下 1.0 即参考白点，仅做 scRGB → sRGB 传递。
    let bgra_wcg = tonemap_scrgb_pixel_to_bgra8([1.0, sdr_midgray_linear, 0.0], None);
    assert_eq!(bgra_wcg[0], 0);
    assert!(bgra_wcg[1].abs_diff(128) <= 1);
    assert_eq!(bgra_wcg[2], 255);
    assert_eq!(bgra_wcg[3], 0xFF);
}

/// 验证 `IDXGIOutput6::GetDesc1().ColorSpace` 对 HDR10（G2084/P2020）与 WCG/SDR（G22/P709）的精确区分。
#[test]
fn hdr_vs_wcg_dxgi_color_space_classification() {
    assert!(is_hdr10_dxgi_color_space(
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020_RAW
    ));
    assert!(!is_hdr10_dxgi_color_space(0)); // DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709 (SDR/WCG)
    assert!(!is_hdr10_dxgi_color_space(1)); // DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
}

/// 验证动态刷新 HDR 状态与 SDR 亮度滑块时的状态机迁移及瞬态查询失败容错（不闪烁回退 80 nits）。
#[test]
fn hdr_output_state_transitions_track_slider_and_tolerate_transient_reads() {
    let hdr_200 = HdrOutputState {
        is_hdr: true,
        sdr_white_level: Some(2500),
    };

    // 状态无变化时不触发常量缓冲更新。
    assert_eq!(
        evaluate_hdr_output_state_transition(hdr_200, Some(true), Some(2500)),
        None
    );

    // 瞬态无法读取白电平或 GetDesc1 失败时保留既有白电平，避免画面闪烁。
    assert_eq!(
        evaluate_hdr_output_state_transition(hdr_200, Some(true), None),
        None
    );
    assert_eq!(
        evaluate_hdr_output_state_transition(hdr_200, None, Some(2500)),
        None
    );

    // 拖动 Windows SDR 亮度滑块（200 nits -> 240 nits）立即产生更新。
    assert_eq!(
        evaluate_hdr_output_state_transition(hdr_200, Some(true), Some(3000)),
        Some(HdrOutputState {
            is_hdr: true,
            sdr_white_level: Some(3000),
        })
    );

    // 从 HDR 动态切换至 WCG（非 HDR FP16）时，强制清空 sdr_white_level 为 None（按 1.0 处理）。
    let wcg_state = evaluate_hdr_output_state_transition(hdr_200, Some(false), Some(2500))
        .expect("HDR -> WCG 切换必须更新状态");
    assert_eq!(
        wcg_state,
        HdrOutputState {
            is_hdr: false,
            sdr_white_level: None,
        }
    );

    // 从 WCG 动态开启 HDR 时恢复应用 SDR 白电平。
    assert_eq!(
        evaluate_hdr_output_state_transition(wcg_state, Some(true), Some(2500)),
        Some(hdr_200)
    );
}

/// 验证永久性故障（缺 `d3dcompiler_47.dll`/编译失败）与设备级故障的隔离策略。
#[test]
fn failure_classification_separates_permanent_from_device_scoped() {
    assert!(should_mark_hdr_tonemap_unavailable(
        HdrTonemapFailureKind::Permanent
    ));
    assert!(!should_mark_hdr_tonemap_unavailable(
        HdrTonemapFailureKind::DeviceScoped
    ));
}
