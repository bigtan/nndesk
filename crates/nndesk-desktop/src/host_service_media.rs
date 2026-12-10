//! 被控端屏幕采集与硬/软编码运行器后台拉起辅助函数（`host_service` 子模块）。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::{
    AppError,
    ports::media::{EncoderConfig, H264ProfileHint, InputInjector},
};
use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    CaptureFactory, EncoderFactory, FrameBufferPool, HostMediaConfig, HostMediaRunner,
};
#[cfg(any(windows, target_os = "macos"))]
use tracing::info;
#[cfg(any(windows, target_os = "macos"))]
use tracing::warn;

use super::HostRuntimeDeps;
use crate::host_net_diag::{capture_backend_short_label, default_platform_capture_backend_label};

/// 被控端媒体运行器启动结果：同时携带真实生效的硬/软编码状态与屏幕采集后端标签。
pub(crate) struct StartedHostMedia {
    pub runner: HostMediaRunner,
    pub paired_injector: Option<Box<dyn InputInjector>>,
    pub hw_encode: bool,
    pub capture_backend: &'static str,
}

/// 在后台阻塞线程拉起被控端采集与编码运行器，并返回真实硬件编码生效状态与采集后端名称。
pub(crate) async fn start_host_media_runner_with_meta(
    deps: &HostRuntimeDeps,
    codec: VideoCodecKind,
    enc_cfg: EncoderConfig,
    h264_profile_hint: H264ProfileHint,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    pair_injector: bool,
) -> Result<StartedHostMedia, AppError> {
    let prefer_hw = deps.prefer_hardware_encoder;
    #[cfg(any(windows, target_os = "macos"))]
    let prefer_vram = deps.prefer_vram_zero_copy;
    let use_paired = pair_injector && deps.use_paired_capture_and_input;
    let capturer_builder = Arc::clone(&deps.capturer_builder);
    tokio::task::spawn_blocking(move || {
        #[cfg(windows)]
        if prefer_vram && prefer_hw && !nndesk_media::is_windows_remote_session() {
            let mut skip_mf_vram = false;
            if nndesk_media::is_native_nvenc_dll_available() {
                match nndesk_media::NvencNativeEncoder::new_with_profile_hint(
                    codec,
                    enc_cfg.clone(),
                    h264_profile_hint,
                ) {
                    Ok(native_encoder) => {
                        match HostMediaRunner::spawn_native_nvenc_zero_copy(
                            native_encoder,
                            media_config.clone(),
                            pool.clone(),
                        ) {
                            Ok(runner) => {
                                info!(
                                    ?codec,
                                    width = enc_cfg.width,
                                    height = enc_cfg.height,
                                    fps = enc_cfg.target_fps,
                                    "被控端已启用原生 NVIDIA NVENC 显存零拷贝采集硬编管线"
                                );
                                return Ok(StartedHostMedia {
                                    runner,
                                    paired_injector: None,
                                    hw_encode: true,
                                    capture_backend: "DXGI",
                                });
                            }
                            Err(err) => {
                                if nndesk_media::is_dxgi_capture_unsupported_error(&err) {
                                    skip_mf_vram = true;
                                    warn!(
                                        "原生 NVENC 显存零拷贝因 DXGI 采集不支持失败，直接回退标准采集编码路径：{err}"
                                    );
                                } else {
                                    warn!(
                                        "原生 NVENC 显存零拷贝管线启动失败，透明回退 MF 硬件 MFT 零拷贝路径：{err}"
                                    );
                                }
                            }
                        }
                    }
                    Err(err) => {
                        warn!(
                            "原生 NVENC 编码器初始化失败，透明回退 MF 硬件 MFT 零拷贝路径：{err}"
                        );
                    }
                }
            }

            if !skip_mf_vram {
                match nndesk_media::MfHardwareEncoder::new_with_profile_hint(
                    codec,
                    enc_cfg.clone(),
                    h264_profile_hint,
                ) {
                    Ok(hw_encoder) => {
                        match HostMediaRunner::spawn_vram_zero_copy(
                            hw_encoder,
                            media_config.clone(),
                            pool.clone(),
                        ) {
                            Ok(runner) => {
                                info!(
                                    ?codec,
                                    width = enc_cfg.width,
                                    height = enc_cfg.height,
                                    fps = enc_cfg.target_fps,
                                    "被控端已启用 Windows MF 硬件 MFT 显存零拷贝采集硬编管线"
                                );
                                return Ok(StartedHostMedia {
                                    runner,
                                    paired_injector: None,
                                    hw_encode: true,
                                    capture_backend: "DXGI",
                                });
                            }
                            Err(err) => {
                                warn!(
                                    "MF 硬件 MFT 零拷贝管线启动失败，透明回退标准采集编码路径：{err}"
                                );
                            }
                        }
                    }
                    Err(err) => {
                        warn!("Media Foundation 硬件编码器初始化失败，回退标准编码工厂路径：{err}");
                    }
                }
            }
        }

        #[cfg(target_os = "macos")]
        if prefer_vram && prefer_hw {
            let bp_probe: Option<nndesk_media::MacEncodeBackpressureProbe> =
                media_config.backpressure_hook.clone().map(|hook| {
                    Arc::new(move || hook.is_backpressured())
                        as nndesk_media::MacEncodeBackpressureProbe
                });
            match HostMediaRunner::spawn_mac_zero_copy_with_backpressure(
                codec,
                enc_cfg.clone(),
                h264_profile_hint,
                media_config.clone(),
                pool.clone(),
                bp_probe,
            ) {
                Ok(runner) => {
                    info!(
                        ?codec,
                        width = enc_cfg.width,
                        height = enc_cfg.height,
                        fps = enc_cfg.target_fps,
                        "被控端已启用 macOS ScreenCaptureKit + VideoToolbox IOSurface 零拷贝硬编管线"
                    );
                    return Ok(StartedHostMedia {
                        runner,
                        paired_injector: None,
                        hw_encode: true,
                        capture_backend: "SCK",
                    });
                }
                Err(err) => {
                    warn!("macOS IOSurface 零拷贝管线启动失败，透明回退标准采集编码路径：{err}");
                }
            }
        }

        let (codec_backend, mut encoder) = EncoderFactory::create(codec, enc_cfg, prefer_hw)?;
        let hw_encode = codec_backend.is_hardware();
        encoder.set_h264_profile_hint(h264_profile_hint);
        if use_paired && !cfg!(windows) {
            let paired = CaptureFactory::create_host_capture_and_input(
                Some(media_config.initial_display_id),
                pool.clone(),
            )?;
            let capture_backend = capture_backend_short_label(paired.backend);
            let runner =
                HostMediaRunner::spawn(paired.capturer, encoder, media_config, Some(pool))?;
            Ok(StartedHostMedia {
                runner,
                paired_injector: Some(paired.injector),
                hw_encode,
                capture_backend,
            })
        } else {
            let display_id = media_config.initial_display_id;
            let pool_for_cap = pool.clone();
            let runner = HostMediaRunner::spawn_with_capturer_builder(
                move || (capturer_builder)(display_id, pool_for_cap),
                encoder,
                media_config,
                Some(pool),
            )?;
            let capture_backend = runner
                .capture_backend_label()
                .unwrap_or_else(default_platform_capture_backend_label);
            Ok(StartedHostMedia {
                runner,
                paired_injector: None,
                hw_encode,
                capture_backend,
            })
        }
    })
    .await
    .map_err(|err| AppError::Internal(format!("后台启动被控端媒体管线任务异常终止：{err}")))?
}

/// 在后台阻塞线程拉起被控端采集与编码运行器（可选同步配对构造 Linux Wayland Portal 联合输入注入器）。
pub(crate) async fn start_host_media_runner_with_optional_injector(
    deps: &HostRuntimeDeps,
    codec: VideoCodecKind,
    enc_cfg: EncoderConfig,
    h264_profile_hint: H264ProfileHint,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    pair_injector: bool,
) -> Result<(HostMediaRunner, Option<Box<dyn InputInjector>>), AppError> {
    let started = start_host_media_runner_with_meta(
        deps,
        codec,
        enc_cfg,
        h264_profile_hint,
        media_config,
        pool,
        pair_injector,
    )
    .await?;
    Ok((started.runner, started.paired_injector))
}

/// 仅启动采集与编码运行器（用于热切编码标准或启动从属副屏编码器时不重复重建输入注入器）。
pub(crate) async fn start_host_media_runner(
    deps: &HostRuntimeDeps,
    codec: VideoCodecKind,
    enc_cfg: EncoderConfig,
    h264_profile_hint: H264ProfileHint,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
) -> Result<HostMediaRunner, AppError> {
    let (runner, _) = start_host_media_runner_with_optional_injector(
        deps,
        codec,
        enc_cfg,
        h264_profile_hint,
        media_config,
        pool,
        false,
    )
    .await?;
    Ok(runner)
}
