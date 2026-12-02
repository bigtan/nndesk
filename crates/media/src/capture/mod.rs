//! 屏幕采集策略抽象、多显示器枚举工厂与优雅降级入口。
//!
//! @author kongweiguang

pub mod cursor;
pub mod stub;
#[cfg(windows)]
pub mod win_dxgi;
#[cfg(windows)]
pub mod win_dxgi_enum;
#[cfg(windows)]
pub mod win_dxgi_gpu;

use nndesk_application::{
    AppError,
    ports::media::{DisplayInfo, ScreenCapturer},
};

use crate::frame_pool::FrameBufferPool;

/// 屏幕采集后端策略枚举。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CaptureBackendKind {
    DxgiDesktopDuplication,
    Stub,
}

/// 屏幕采集工厂：按平台优先实例化原生零拷贝/硬件桌面复制策略，失败时返回清晰诊断。
pub struct CaptureFactory;

impl CaptureFactory {
    /// 枚举当前主机所有可采集的物理与虚拟显示器。
    pub fn enumerate_displays() -> Result<Vec<DisplayInfo>, AppError> {
        #[cfg(windows)]
        {
            win_dxgi::enumerate_dxgi_displays()
        }
        #[cfg(not(windows))]
        {
            Ok(Vec::new())
        }
    }

    /// 创建指定显示器（`None` 表示主屏）的屏幕采集器，共享外部帧缓冲池以实现稳态零堆分配。
    pub fn create(
        display_id: Option<u16>,
        pool: FrameBufferPool,
    ) -> Result<(CaptureBackendKind, Box<dyn ScreenCapturer>), AppError> {
        #[cfg(windows)]
        {
            let capturer = win_dxgi::DxgiScreenCapturer::new(display_id, pool)?;
            Ok((
                CaptureBackendKind::DxgiDesktopDuplication,
                Box::new(capturer),
            ))
        }
        #[cfg(not(windows))]
        {
            let _ = (display_id, pool);
            Ok((
                CaptureBackendKind::Stub,
                Box::new(stub::StubScreenCapturer::new(
                    "当前平台尚未实现原生屏幕采集器",
                )),
            ))
        }
    }
}
