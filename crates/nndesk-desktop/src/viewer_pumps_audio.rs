//! 主控端带 WebRTC AEC3 参考旁路的独立音频播放工作线程子模块（`viewer_pumps_control` 拆分子模块）。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_application::ports::media::{AudioFrame, AudioPlayer};
use nndesk_media::{CpalAudioPlayer, audio::AudioRenderReferenceTap};
use tracing::warn;

/// 投递至独立音频播放线程的控制与音频帧指令。
pub enum ViewerAudioCommand {
    /// 播放一帧远端真 Opus / PCM 系统音频并同步最新音量。
    Frame(AudioFrame, f32),
    /// 热切换本地播放输出声卡（`None` 表示恢复跟随系统默认输出设备）。
    SelectOutputDevice(Option<String>),
}

/// 启动独立的非 Tokio 有界音频播放线程：绑定会话专属 WebRTC AEC3 参考音频句柄（`AudioRenderReferenceTap`）
/// 与 `AdaptiveJitterBuffer`，支持设备打开失败 2s 退避及运行期输出声卡热切换。
pub(crate) fn spawn_viewer_audio_worker(
    initial_device: Option<String>,
    aec_tap: Arc<AudioRenderReferenceTap>,
) -> crossbeam_channel::Sender<ViewerAudioCommand> {
    const AUDIO_REOPEN_BACKOFF: Duration = Duration::from_secs(2);
    let (tx, rx) = crossbeam_channel::bounded::<ViewerAudioCommand>(32);
    let _ = std::thread::Builder::new()
        .name("nndesk-viewer-audio".to_owned())
        .spawn(move || {
            let mut selected_device = initial_device;
            let mut player: Option<CpalAudioPlayer> = None;
            let mut last_open_attempt: Option<Instant> = None;
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    ViewerAudioCommand::SelectOutputDevice(next_dev) => {
                        selected_device = next_dev;
                        if let Some(p) = player.as_mut() {
                            if let Err(err) = p.select_device(selected_device.as_deref()) {
                                warn!("热切换本地播放输出声卡失败，将在下包重建：{err}");
                                player = None;
                                last_open_attempt = None;
                            }
                        } else {
                            last_open_attempt = None;
                        }
                    }
                    ViewerAudioCommand::Frame(frame, volume) => {
                        // 本地静音或音量为 0 时直接跳过 Opus 解码与播放管线，节省空转 CPU。
                        if !volume.is_finite() || volume <= f32::EPSILON {
                            continue;
                        }
                        if player.is_none()
                            && last_open_attempt
                                .is_none_or(|prev| prev.elapsed() >= AUDIO_REOPEN_BACKOFF)
                        {
                            last_open_attempt = Some(Instant::now());
                            player = CpalAudioPlayer::new_with_reference_tap(
                                selected_device.as_deref(),
                                Some(Arc::clone(&aec_tap)),
                            )
                            .ok();
                        }
                        if let Some(p) = player.as_mut() {
                            p.set_volume(volume);
                            if p.play(&frame).is_err() {
                                player = None;
                                last_open_attempt = Some(Instant::now());
                            }
                        }
                    }
                }
            }
        });
    tx
}
