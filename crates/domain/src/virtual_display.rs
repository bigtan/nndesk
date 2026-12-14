//! 虚拟显示器生命周期策略、驱动控制模型与常驻虚拟屏配置领域模型。
//!
//! 设计目的：将虚拟显示器从早期「按会话分配槽位并由远控会话独自持有」重构为
//! 「宿主机单一权威生命周期 + 控制模型能力协商」，消除多会话/重连/无头环境下的状态分裂。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::{error::DomainError, stream::MAX_EXTEND_VIRTUAL_DISPLAYS};

/// 常驻虚拟屏最小宽度（像素）。
pub const MIN_RESIDENT_DISPLAY_WIDTH: u32 = 640;
/// 常驻虚拟屏最大宽度（像素，8K UHD）。
pub const MAX_RESIDENT_DISPLAY_WIDTH: u32 = 7680;
/// 常驻虚拟屏最小高度（像素）。
pub const MIN_RESIDENT_DISPLAY_HEIGHT: u32 = 480;
/// 常驻虚拟屏最大高度（像素，8K UHD）。
pub const MAX_RESIDENT_DISPLAY_HEIGHT: u32 = 4320;
/// 常驻虚拟屏最小刷新率（Hz）。
pub const MIN_RESIDENT_REFRESH_HZ: u16 = 30;
/// 常驻虚拟屏最大刷新率（Hz）。
pub const MAX_RESIDENT_REFRESH_HZ: u16 = 240;

/// 虚拟显示器在宿主机侧的生命周期归属分类。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayLifetime {
    /// 宿主机常驻虚拟屏：常规会话断开或优雅关闭时保留，仅在显式强制清理或配置关闭时回收。
    Resident,
    /// 会话期临时虚拟屏：最后一个桌面控制会话退出时回收（或按策略晋升为 `Resident`）。
    #[default]
    SessionEphemeral,
    /// 隐私遮蔽/独占超级屏专用虚拟屏：任何断开、撤销或关闭时均无条件回收以恢复物理桌面。
    PrivacyOverlay,
    /// 外部自建虚拟屏：由用户或其他软件创建，NNDesk 仅识别展示而绝不主动销毁。
    External,
}

/// 宿主机虚拟显示器驱动的控制语义模型。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayControlModel {
    /// 按独立显示器句柄逐块创建、定位与拔除（如 macOS CGVirtualDisplay、ParsecVDA、SudoVDA）。
    IndexedPerMonitor,
    /// 按驱动级全局虚拟屏数量池协调增减（如 MttVDD / IddSampleDriver 等计数型后端）。
    #[default]
    CountBasedPool,
}

/// 宿主机常驻虚拟显示器配置，支持独立于远控会话预创建并持久维持多块虚拟桌面。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct ResidentDisplayConfig {
    pub enabled: bool,
    pub count: u8,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
}

impl Default for ResidentDisplayConfig {
    /// 返回默认常驻虚拟屏配置（默认关闭，预设 1 块 1920×1080@60Hz）。
    fn default() -> Self {
        Self {
            enabled: false,
            count: 1,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
        }
    }
}

impl ResidentDisplayConfig {
    /// 校验常驻虚拟屏数量、分辨率与刷新率是否全部落在安全区间内。
    ///
    /// 设计约束：即使 `enabled == false` 仍校验参数合法性，防止非法配置持久化后在启用时才报错。
    pub fn validate(&self) -> Result<(), DomainError> {
        let max_count = MAX_EXTEND_VIRTUAL_DISPLAYS as u8;
        if self.count == 0 || self.count > max_count {
            return Err(DomainError::invalid_argument(
                "count",
                format!("常驻虚拟屏数量必须在 1 到 {max_count} 之间"),
            ));
        }
        if !(MIN_RESIDENT_DISPLAY_WIDTH..=MAX_RESIDENT_DISPLAY_WIDTH).contains(&self.width) {
            return Err(DomainError::invalid_argument(
                "width",
                format!(
                    "常驻虚拟屏宽度必须在 {MIN_RESIDENT_DISPLAY_WIDTH} 到 {MAX_RESIDENT_DISPLAY_WIDTH} 像素之间"
                ),
            ));
        }
        if !(MIN_RESIDENT_DISPLAY_HEIGHT..=MAX_RESIDENT_DISPLAY_HEIGHT).contains(&self.height) {
            return Err(DomainError::invalid_argument(
                "height",
                format!(
                    "常驻虚拟屏高度必须在 {MIN_RESIDENT_DISPLAY_HEIGHT} 到 {MAX_RESIDENT_DISPLAY_HEIGHT} 像素之间"
                ),
            ));
        }
        if !(MIN_RESIDENT_REFRESH_HZ..=MAX_RESIDENT_REFRESH_HZ).contains(&self.refresh_hz) {
            return Err(DomainError::invalid_argument(
                "refresh_hz",
                format!(
                    "常驻虚拟屏刷新率必须在 {MIN_RESIDENT_REFRESH_HZ} 到 {MAX_RESIDENT_REFRESH_HZ} Hz 之间"
                ),
            ));
        }
        Ok(())
    }

    /// 将所有数值字段钳位到领域允许的安全区间内，保证持久化损坏或旧版配置可无错自愈。
    pub fn normalized(self) -> Self {
        Self {
            enabled: self.enabled,
            count: self.count.clamp(1, MAX_EXTEND_VIRTUAL_DISPLAYS as u8),
            width: self
                .width
                .clamp(MIN_RESIDENT_DISPLAY_WIDTH, MAX_RESIDENT_DISPLAY_WIDTH),
            height: self
                .height
                .clamp(MIN_RESIDENT_DISPLAY_HEIGHT, MAX_RESIDENT_DISPLAY_HEIGHT),
            refresh_hz: self
                .refresh_hz
                .clamp(MIN_RESIDENT_REFRESH_HZ, MAX_RESIDENT_REFRESH_HZ),
        }
    }
}

/// 判断给定显示器是否属于仅支持低分辨率（`<= 1024×1024`）的哑显示器或无头兜底输出。
///
/// 设计原因：部分无物理显示器的服务器/虚拟机仅存在 800×600 或 1024×768 的基础显示输出，
/// 需在识别到其当前尺寸及全部可用模式均不超过 1024×1024 时自动补建高清无头虚拟屏。
pub fn is_dummy_low_res_only_display(
    width: u32,
    height: u32,
    supported_modes: &[(u32, u32)],
) -> bool {
    width <= 1024 && height <= 1024 && !supported_modes.iter().any(|&(w, h)| w > 1024 || h > 1024)
}
