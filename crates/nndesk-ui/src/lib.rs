//! NNDesk 纯 GPUI + `gpui-kit` 界面层：提供主题令牌单一定义源、主控制台窗口与独立远程桌面会话窗口。
//!
//! 本层严禁依赖 `tokio`、`iroh`、`rusqlite`、`windows` 或直接调用文件系统/子进程/原始套接字；
//! 所有业务操作均经由 `UiAppBridge` 与 `SessionCommandBridge` 解耦接入 `nndesk-application`。
//!
//! @author kongweiguang

pub use gpui_kit;
pub use gpui_pre;

pub mod bridge;
pub mod console;
pub mod session;
pub mod theme;

pub use bridge::{
    AccountSessionSnapshot, AssistAuthMode, InMemoryUiBridge, LocalNodeStatus, MacKeyMapping,
    MacModifierTarget, PortForwardRuleView, ServerProbeResult, SessionCommandBridge,
    SessionLaunchRequest, TransferProgressItem, UiAppBridge, UiExtraPreferences,
};
pub use console::{ConsoleNav, MainConsoleView, settings_view::SettingsTab};
pub use session::{
    RemoteSessionView,
    fullscreen_hud::{FULLSCREEN_INITIAL_REVEAL_DURATION, FullscreenHudState},
    input_bridge::{
        InputBridge, KeyDispatchOutcome, LOCAL_CAPTURE_KEY_CONTEXT, LocalShortcutAction,
        key_name_to_scancode, map_mouse_button, to_modifier_flags,
    },
    video_canvas::{ScaleMode, VideoFrameStore, ViewportGeometry},
};
pub use theme::{
    ActiveThemePreferences, ThemePalette, ThemeTokens, UI_TRANSITION_DURATION, UiMetrics,
    apply_theme_preference, contrast_ratio, contrasting_foreground, is_dark_appearance,
    is_motion_allowed, motion_allowed, resolve_is_dark, resolve_palette,
};

/// 返回界面层对齐的默认窗口基础标题，供桌面端组合根校验依赖接线与窗口标题。
pub fn application_title() -> &'static str {
    "nnDesk"
}
