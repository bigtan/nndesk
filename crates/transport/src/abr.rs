//! AIMD / GCC-Lite 自适应码率（ABR）与拥塞反馈控制器。
//!
//! 基于 Iroh QUIC 连接实时统计（路径类型、RTT、丢包率）与视频队列丢帧反馈，
//! 平滑输出目标码率与推荐帧率，避免弱网抖动或 Relay 回落时产生剧烈震荡。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::ports::transport::PeerConnectionStats;
use nndesk_domain::{StreamProfile, TransportPathKind};

/// ABR 控制器调优参数，严格约束码率、帧率区间与升降速滞回节奏。
#[derive(Clone, Debug, PartialEq)]
pub struct AbrConfig {
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub initial_bitrate_kbps: u32,
    pub min_fps: u16,
    pub max_fps: u16,
    pub lan_cap_bitrate_kbps: u32,
    pub wan_cap_bitrate_kbps: u32,
    pub relay_cap_bitrate_kbps: u32,
    pub mild_queue_delay_ms: f32,
    pub severe_queue_delay_ms: f32,
    pub mild_loss_pct: f32,
    pub severe_loss_pct: f32,
    pub additive_increase_ratio: f32,
    pub mild_decrease_factor: f32,
    pub severe_decrease_factor: f32,
    pub max_step_change_ratio: f32,
    pub ema_alpha: f32,
    pub min_update_interval: Duration,
    pub fps_recovery_ticks: u8,
}

impl Default for AbrConfig {
    /// 返回适配 1080p/4K 实时远控的默认 ABR 配置。
    fn default() -> Self {
        Self {
            min_bitrate_kbps: 1_500,
            max_bitrate_kbps: 150_000,
            initial_bitrate_kbps: 12_000,
            min_fps: 30,
            max_fps: 120,
            lan_cap_bitrate_kbps: 150_000,
            wan_cap_bitrate_kbps: 50_000,
            relay_cap_bitrate_kbps: 12_000,
            mild_queue_delay_ms: 35.0,
            severe_queue_delay_ms: 80.0,
            mild_loss_pct: 2.0,
            severe_loss_pct: 5.0,
            additive_increase_ratio: 0.08,
            mild_decrease_factor: 0.88,
            severe_decrease_factor: 0.70,
            max_step_change_ratio: 0.30,
            ema_alpha: 0.30,
            min_update_interval: Duration::from_millis(250),
            fps_recovery_ticks: 4,
        }
    }
}

impl AbrConfig {
    /// 根据领域层 `StreamProfile` 生成受其上下限严格钳位的 ABR 配置。
    pub fn from_profile(profile: &StreamProfile) -> Self {
        let mut config = Self::default();
        let min_kbps = profile.min_bitrate_kbps.max(256);
        let max_kbps = profile.max_bitrate_kbps.max(min_kbps);
        config.min_bitrate_kbps = min_kbps;
        config.max_bitrate_kbps = max_kbps;
        config.initial_bitrate_kbps = ((min_kbps + max_kbps) / 2).clamp(min_kbps, max_kbps);
        config.max_fps = profile.target_fps.clamp(15, 240);
        config.min_fps = config.max_fps.clamp(15, 30);
        config
    }

    /// 计算给定传输路径下允许的码率上限，避免 Relay 链路盲目探测导致队列膨胀。
    pub fn path_bitrate_cap(&self, path: TransportPathKind) -> u32 {
        let raw_cap = match path {
            TransportPathKind::DirectLan => self.lan_cap_bitrate_kbps,
            TransportPathKind::DirectWan => self.wan_cap_bitrate_kbps,
            TransportPathKind::Relay => self.relay_cap_bitrate_kbps,
            TransportPathKind::Connecting => self.relay_cap_bitrate_kbps.min(6_000),
        };
        raw_cap.clamp(self.min_bitrate_kbps, self.max_bitrate_kbps)
    }
}

/// 采样到的实时链路拥塞等级。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CongestionLevel {
    Healthy,
    Mild,
    Severe,
}

/// 单次 ABR 决策的主要原因，便于遥测日志与性能面板归因。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AbrAdjustmentReason {
    Initial,
    Throttled,
    PathChanged,
    SevereCongestion,
    MildCongestion,
    QueueBackpressure,
    AdditiveRecovery,
    Steady,
}

/// 喂给 ABR 控制器的单次实时网络与队列观测样本。
#[derive(Clone, Debug, PartialEq)]
pub struct AbrSample {
    pub stats: PeerConnectionStats,
    pub dropped_video_frames: u64,
    pub sampled_at: Instant,
}

/// ABR 控制器输出的平滑码率与帧率建议。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AbrDecision {
    pub recommended_bitrate_kbps: u32,
    pub recommended_fps: u16,
    pub congestion_level: CongestionLevel,
    pub should_request_idr: bool,
    pub reason: AbrAdjustmentReason,
}

/// 基于延迟梯度（GCC-Lite）与丢包反馈（AIMD）的自适应码率控制器。
#[derive(Clone, Debug)]
pub struct AbrController {
    config: AbrConfig,
    current_bitrate_kbps: f32,
    current_fps: u16,
    last_path: TransportPathKind,
    baseline_rtt_ms: Option<f32>,
    smoothed_rtt_ms: Option<f32>,
    smoothed_loss_pct: f32,
    last_dropped_frames: u64,
    healthy_streak: u8,
    last_update_at: Option<Instant>,
}

impl AbrController {
    /// 使用指定调优参数创建 ABR 控制器，并钳位初始码率与帧率。
    pub fn new(config: AbrConfig) -> Self {
        let initial_bitrate = config
            .initial_bitrate_kbps
            .clamp(config.min_bitrate_kbps, config.max_bitrate_kbps);
        let initial_fps = config.max_fps.max(config.min_fps);
        Self {
            config,
            current_bitrate_kbps: initial_bitrate as f32,
            current_fps: initial_fps,
            last_path: TransportPathKind::Connecting,
            baseline_rtt_ms: None,
            smoothed_rtt_ms: None,
            smoothed_loss_pct: 0.0,
            last_dropped_frames: 0,
            healthy_streak: 0,
            last_update_at: None,
        }
    }

    /// 基于领域 `StreamProfile` 快速构造 ABR 控制器。
    pub fn from_profile(profile: &StreamProfile) -> Self {
        Self::new(AbrConfig::from_profile(profile))
    }

    /// 热更新目标 `StreamProfile` 上下限（如控制中心切换画质档位），不断开连接即刻收敛。
    pub fn reconfigure_from_profile(&mut self, profile: &StreamProfile) {
        let new_config = AbrConfig::from_profile(profile);
        self.current_bitrate_kbps = self.current_bitrate_kbps.clamp(
            new_config.min_bitrate_kbps as f32,
            new_config.max_bitrate_kbps as f32,
        );
        self.current_fps = self
            .current_fps
            .clamp(new_config.min_fps, new_config.max_fps);
        self.config = new_config;
    }

    /// 返回当前生效的平滑推荐码率（kbps）。
    pub fn current_bitrate_kbps(&self) -> u32 {
        self.current_bitrate_kbps.round() as u32
    }

    /// 返回当前生效的推荐帧率（fps）。
    pub fn current_fps(&self) -> u16 {
        self.current_fps
    }

    /// 返回当前内部追踪的基线最小 RTT（毫秒）。
    pub fn baseline_rtt_ms(&self) -> Option<f32> {
        self.baseline_rtt_ms
    }

    /// 输入一条新的链路采样，执行 GCC-Lite 排队延迟评估 + AIMD 平滑调速。
    pub fn observe(&mut self, sample: &AbrSample) -> AbrDecision {
        let path_changed =
            self.last_update_at.is_some() && sample.stats.path_kind != self.last_path;

        if let Some(last_at) = self.last_update_at
            && !path_changed
            && sample.sampled_at.saturating_duration_since(last_at)
                < self.config.min_update_interval
        {
            return AbrDecision {
                recommended_bitrate_kbps: self.current_bitrate_kbps(),
                recommended_fps: self.current_fps,
                congestion_level: self.classify_congestion(0.0, 0),
                should_request_idr: false,
                reason: AbrAdjustmentReason::Throttled,
            };
        }

        let delta_dropped = sample
            .dropped_video_frames
            .saturating_sub(self.last_dropped_frames);
        self.last_dropped_frames = sample.dropped_video_frames;
        self.last_update_at = Some(sample.sampled_at);

        if path_changed {
            // 路径发生切换（例如 Direct <-> Relay），重置基线 RTT 避免将新路径物理传播时延误判为排队拥塞。
            self.baseline_rtt_ms = None;
            self.smoothed_rtt_ms = None;
            self.healthy_streak = 0;
        }
        self.last_path = sample.stats.path_kind;

        let queue_delay_ms = self.update_rtt_and_loss(&sample.stats);
        let congestion = self.classify_congestion(queue_delay_ms, delta_dropped);
        let cap_kbps = self.config.path_bitrate_cap(sample.stats.path_kind) as f32;
        let floor_kbps = self.config.min_bitrate_kbps as f32;

        let (raw_target, reason, should_request_idr) =
            self.compute_target_bitrate(congestion, delta_dropped, path_changed, cap_kbps);

        let bounded_target = self.apply_smoothing_and_slew_limit(
            raw_target.clamp(floor_kbps, cap_kbps),
            congestion,
            path_changed,
        );
        self.current_bitrate_kbps = bounded_target.clamp(floor_kbps, cap_kbps);

        self.update_target_fps(congestion, sample.stats.path_kind);

        AbrDecision {
            recommended_bitrate_kbps: self.current_bitrate_kbps(),
            recommended_fps: self.current_fps,
            congestion_level: congestion,
            should_request_idr,
            reason,
        }
    }

    /// 使用指数滑动平均更新 RTT 与丢包率，并缓慢追踪最小基线 RTT 以估算排队延迟。
    fn update_rtt_and_loss(&mut self, stats: &PeerConnectionStats) -> f32 {
        let alpha = self.config.ema_alpha.clamp(0.05, 0.95);
        let raw_loss = stats.packet_loss_pct.clamp(0.0, 100.0);
        self.smoothed_loss_pct = if self.smoothed_rtt_ms.is_none() {
            raw_loss
        } else {
            self.smoothed_loss_pct * (1.0 - alpha) + raw_loss * alpha
        };

        let rtt = stats.rtt_ms as f32;
        let smoothed_rtt = match self.smoothed_rtt_ms {
            Some(prev) => prev * (1.0 - alpha) + rtt * alpha,
            None => rtt,
        };
        self.smoothed_rtt_ms = Some(smoothed_rtt);

        let baseline = match self.baseline_rtt_ms {
            Some(prev) if rtt > 0.0 => {
                // 当真实 RTT 下降时立即收紧基线，上升时极慢漂移防止永久误判。
                if rtt < prev {
                    rtt
                } else {
                    prev * 0.995 + rtt * 0.005
                }
            }
            Some(prev) => prev,
            None => rtt,
        };
        self.baseline_rtt_ms = Some(baseline);

        (smoothed_rtt - baseline).max(0.0)
    }

    /// 结合平滑丢包率、排队延迟梯度与视频队列丢帧数判定当前拥塞等级。
    fn classify_congestion(&self, queue_delay_ms: f32, delta_dropped: u64) -> CongestionLevel {
        if self.smoothed_loss_pct >= self.config.severe_loss_pct
            || queue_delay_ms >= self.config.severe_queue_delay_ms
            || delta_dropped >= 3
        {
            CongestionLevel::Severe
        } else if self.smoothed_loss_pct >= self.config.mild_loss_pct
            || queue_delay_ms >= self.config.mild_queue_delay_ms
            || delta_dropped >= 1
        {
            CongestionLevel::Mild
        } else {
            CongestionLevel::Healthy
        }
    }

    /// 按 AIMD 原则计算本次采样的未平滑目标码率、原因及是否建议请求 IDR。
    fn compute_target_bitrate(
        &mut self,
        congestion: CongestionLevel,
        delta_dropped: u64,
        path_changed: bool,
        cap_kbps: f32,
    ) -> (f32, AbrAdjustmentReason, bool) {
        match congestion {
            CongestionLevel::Severe => {
                self.healthy_streak = 0;
                let reason = if delta_dropped >= 3 {
                    AbrAdjustmentReason::QueueBackpressure
                } else {
                    AbrAdjustmentReason::SevereCongestion
                };
                let target = self.current_bitrate_kbps * self.config.severe_decrease_factor;
                (target, reason, true)
            }
            CongestionLevel::Mild => {
                self.healthy_streak = 0;
                let reason = if delta_dropped >= 1 {
                    AbrAdjustmentReason::QueueBackpressure
                } else {
                    AbrAdjustmentReason::MildCongestion
                };
                let target = self.current_bitrate_kbps * self.config.mild_decrease_factor;
                (target, reason, false)
            }
            CongestionLevel::Healthy => {
                self.healthy_streak = self.healthy_streak.saturating_add(1);
                if path_changed {
                    let target = self.current_bitrate_kbps.min(cap_kbps);
                    return (target, AbrAdjustmentReason::PathChanged, true);
                }
                if self.current_bitrate_kbps >= cap_kbps - 1.0 {
                    return (cap_kbps, AbrAdjustmentReason::Steady, false);
                }
                // 加性增长（AI）：在低码率区间保留最小步进，保证恢复速度而不出现锯齿震荡。
                let additive_step =
                    (self.current_bitrate_kbps * self.config.additive_increase_ratio).max(500.0);
                let target = (self.current_bitrate_kbps + additive_step).min(cap_kbps);
                (target, AbrAdjustmentReason::AdditiveRecovery, false)
            }
        }
    }

    /// 对目标码率施加单步最大变化比例限制，彻底消除剧烈锯齿抖动。
    fn apply_smoothing_and_slew_limit(
        &self,
        target: f32,
        congestion: CongestionLevel,
        path_changed: bool,
    ) -> f32 {
        let current = self.current_bitrate_kbps;
        if current <= 0.0 {
            return target;
        }
        // 发生严重拥塞或路径跌落（例如 Direct -> Relay）允许稍大的收敛步幅，健康回升严格限速。
        let max_ratio = if matches!(congestion, CongestionLevel::Severe) || path_changed {
            self.config.max_step_change_ratio.max(0.35)
        } else {
            self.config.max_step_change_ratio
        };
        let max_delta = (current * max_ratio).max(500.0);
        if target > current {
            (current + max_delta).min(target)
        } else {
            (current - max_delta).max(target)
        }
    }

    /// 带滞回门禁地调整目标帧率：拥塞时阶梯回退，连续多个健康周期后才阶梯恢复。
    fn update_target_fps(&mut self, congestion: CongestionLevel, path: TransportPathKind) {
        let path_max_fps = match path {
            TransportPathKind::Relay => self.config.max_fps.min(60),
            TransportPathKind::Connecting => self.config.max_fps.min(60),
            TransportPathKind::DirectLan | TransportPathKind::DirectWan => self.config.max_fps,
        }
        .max(self.config.min_fps);

        match congestion {
            CongestionLevel::Severe => {
                self.current_fps = step_down_fps(self.current_fps, self.config.min_fps);
            }
            CongestionLevel::Mild => {
                if self.current_fps > 60 {
                    self.current_fps = step_down_fps(self.current_fps, self.config.min_fps);
                }
            }
            CongestionLevel::Healthy => {
                if self.current_fps > path_max_fps {
                    self.current_fps = path_max_fps;
                } else if self.current_fps < path_max_fps
                    && self.healthy_streak >= self.config.fps_recovery_ticks
                {
                    self.current_fps = step_up_fps(self.current_fps, path_max_fps);
                    self.healthy_streak = 0;
                }
            }
        }
    }
}

/// 将帧率按标准刷新档位平滑下调一级，避免细碎帧率导致编码器频繁重建 GOP。
fn step_down_fps(current: u16, min_fps: u16) -> u16 {
    let next = if current > 120 {
        120
    } else if current > 90 {
        90
    } else if current > 60 {
        60
    } else if current > 45 {
        45
    } else {
        30
    };
    next.max(min_fps)
}

/// 将帧率按标准刷新档位平滑上调一级，确保恢复过程肉眼无突兀跳变。
fn step_up_fps(current: u16, max_fps: u16) -> u16 {
    let next = if current < 45 {
        45
    } else if current < 60 {
        60
    } else if current < 90 {
        90
    } else if current < 120 {
        120
    } else {
        max_fps
    };
    next.min(max_fps)
}
