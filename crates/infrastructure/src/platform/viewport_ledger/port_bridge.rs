//! `HostPowerControlPort::apply_mobile_viewport_fit` 到 `ViewportLedger` 的线程安全组合桥接。
//!
//! 设计约束：
//! - 惰性初始化：仅在首次收到移动端视口自适应请求时启动 `ViewportLedger::start`（自动完成崩溃残留自愈），
//!   未启用移动端自适应的常规会话零磁盘与窗口 API 触碰；
//! - 支持依赖注入自定义 `WindowFitBackend` 与账本路径，供外置集成测试无副作用覆盖全链路。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use nndesk_application::{
    AppError,
    ports::system::{MobileViewportFitOutcome, MobileViewportFitParams},
};

use super::{
    FitOutcome, FitRequest, LedgerConfig, LedgerOwner, OwnerKind, RestoreOutcome, ViewportLedger,
    WindowFitBackend, WindowRect, ZOOM_STEP_MAX, ZOOM_STEP_MIN, create_window_fit_backend,
};
use crate::{error::InfraError, paths::DataDirLayout};

/// 默认活动窗口就地自适应账本文件名（位于配置数据目录下）。
pub const VIEWPORT_LEDGER_FILENAME: &str = "viewport_ledger.json";

const MIN_FIT_WIDTH: i32 = 360;
const MIN_FIT_HEIGHT: i32 = 480;
const MAX_FIT_WIDTH: i32 = 3840;
const MAX_FIT_HEIGHT: i32 = 2160;

/// 返回配置根目录下活动窗口就地自适应账本文件的完整路径。
pub fn viewport_ledger_path(config_root: &Path) -> PathBuf {
    config_root.join(VIEWPORT_LEDGER_FILENAME)
}

/// 根据移动端画布参数与当前窗口起点计算目标落位矩形（macOS 保持逻辑 pt，Windows 按设备像素比换算物理 px）。
pub fn compute_mobile_target_rect(
    origin_x: i32,
    origin_y: i32,
    params: &MobileViewportFitParams,
    scale_by_dpr: bool,
) -> WindowRect {
    let dpr_x100 = u64::from(params.device_pixel_ratio_x100.clamp(100, 400));
    let scale = |pt: u32| -> i32 {
        let raw = if scale_by_dpr {
            (u64::from(pt).saturating_mul(dpr_x100) + 50) / 100
        } else {
            u64::from(pt)
        };
        raw.min(i32::MAX as u64) as i32
    };
    let width = scale(params.canvas_width_pt).clamp(MIN_FIT_WIDTH, MAX_FIT_WIDTH);
    let height = scale(params.canvas_height_pt).clamp(MIN_FIT_HEIGHT, MAX_FIT_HEIGHT);
    WindowRect {
        x: origin_x,
        y: origin_y,
        width,
        height,
    }
}

/// 面向 `HostPowerControlPort` 的线程安全活动窗口自适应控制器。
pub struct HostViewportFitController {
    backend: Arc<dyn WindowFitBackend>,
    ledger_path: Option<PathBuf>,
    ledger: Mutex<Option<ViewportLedger>>,
}

impl Default for HostViewportFitController {
    fn default() -> Self {
        Self::new()
    }
}

impl HostViewportFitController {
    /// 构造默认宿主机视口自适应控制器（惰性解析数据目录与账本）。
    pub fn new() -> Self {
        Self {
            backend: create_window_fit_backend(),
            ledger_path: None,
            ledger: Mutex::new(None),
        }
    }

    /// 使用注入的窗口后端与账本路径构造，供纯内存隔离测试使用。
    pub fn with_backend_and_path(backend: Arc<dyn WindowFitBackend>, ledger_path: PathBuf) -> Self {
        Self {
            backend,
            ledger_path: Some(ledger_path),
            ledger: Mutex::new(None),
        }
    }

    /// 执行移动端活动窗口就地自适应或全量还原，返回协议回执值对象。
    pub fn apply(
        &self,
        params: MobileViewportFitParams,
    ) -> Result<MobileViewportFitOutcome, AppError> {
        let now_ms = current_unix_ms();
        let mut guard = self.ledger.lock().map_err(|_| {
            AppError::from(InfraError::SystemControl {
                action: "mobile_viewport_fit",
                reason: "视口自适应账本锁已中毒".to_owned(),
            })
        })?;
        if guard.is_none() {
            let path = self.resolve_ledger_path().map_err(AppError::from)?;
            let owner = LedgerOwner::new(
                OwnerKind::UserWorker,
                format!("host-{}", std::process::id()),
            );
            let config = LedgerConfig::for_current_platform();
            let started =
                ViewportLedger::start(&path, owner, config, self.backend.as_ref(), now_ms)
                    .map_err(AppError::from)?;
            *guard = Some(started.ledger);
        }
        let ledger = guard.as_mut().ok_or_else(|| {
            AppError::from(InfraError::SystemControl {
                action: "mobile_viewport_fit",
                reason: "视口自适应账本未初始化".to_owned(),
            })
        })?;

        if params.force_restore_all || !params.enabled {
            let report = ledger
                .restore_all(self.backend.as_ref(), now_ms)
                .map_err(AppError::from)?;
            let restored = report.count(|outcome| matches!(outcome, RestoreOutcome::Restored));
            let failed = report.count(|outcome| matches!(outcome, RestoreOutcome::Failed(_)));
            let detail = if failed == 0 {
                Some(format!("已还原 {restored} 个自适应窗口"))
            } else {
                Some(format!("部分窗口还原失败（{failed} 个）"))
            };
            return Ok(MobileViewportFitOutcome {
                active: false,
                user_overridden: false,
                detail,
            });
        }

        let Some(window_id) = self.backend.foreground_window().map_err(AppError::from)? else {
            return Ok(MobileViewportFitOutcome {
                active: false,
                user_overridden: false,
                detail: Some("当前无活动前景窗口可供自适应".to_owned()),
            });
        };
        let (origin_x, origin_y) = self
            .backend
            .window_state(window_id)
            .map_err(AppError::from)?
            .map_or((0, 0), |s| (s.rect.x, s.rect.y));
        let target =
            compute_mobile_target_rect(origin_x, origin_y, &params, !cfg!(target_os = "macos"));
        let zoom_steps = if params.font_zoom_delta != 0 {
            let current = ledger
                .record(window_id)
                .map_or(0, |rec| rec.applied_zoom_steps);
            Some(
                current
                    .saturating_add(i32::from(params.font_zoom_delta))
                    .clamp(ZOOM_STEP_MIN, ZOOM_STEP_MAX),
            )
        } else {
            None
        };
        let outcome = ledger
            .fit_window(
                self.backend.as_ref(),
                &FitRequest {
                    window_id,
                    target,
                    zoom_steps,
                },
                now_ms,
            )
            .map_err(AppError::from)?;

        Ok(match outcome {
            FitOutcome::Fitted { settled } => MobileViewportFitOutcome {
                active: true,
                user_overridden: false,
                detail: Some(format!(
                    "已就地适配前台窗口至 {}x{}",
                    settled.width, settled.height
                )),
            },
            FitOutcome::YieldedToUser => MobileViewportFitOutcome {
                active: false,
                user_overridden: true,
                detail: Some("检测到宿主机手动调整窗口尺寸，已自动让出几何控制权".to_owned()),
            },
            FitOutcome::WindowGone => MobileViewportFitOutcome {
                active: false,
                user_overridden: false,
                detail: Some("目标前景窗口已关闭".to_owned()),
            },
        })
    }

    /// 解析账本落盘路径（显式注入优先，否则落入数据根目录）。
    fn resolve_ledger_path(&self) -> Result<PathBuf, InfraError> {
        if let Some(path) = &self.ledger_path {
            return Ok(path.clone());
        }
        let layout = DataDirLayout::resolve_default()
            .or_else(|_| DataDirLayout::resolve_windows_service_default())?;
        Ok(layout.viewport_ledger_path())
    }
}

/// 获取当前 Unix 毫秒时间戳。
fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}
