//! NNDesk 纯 GPUI + `gpui-kit` 界面层（Wave 1 由 ui-eng 依据 `design.md` 填充视图与主题令牌）。
//!
//! @author kongweiguang

pub use gpui_kit;
pub use gpui_pre;

/// 返回界面层对齐的默认窗口基础标题，供桌面端组合根校验依赖接线。
pub fn application_title() -> &'static str {
    "NNDesk"
}
