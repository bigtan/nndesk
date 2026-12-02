//! 浅色、深色与跟随系统主题令牌 WCAG 2.1 对比度与度量一致性测试。
//!
//! @author kongweiguang

use nndesk_application::ports::storage::ThemePreference;
use nndesk_ui::{
    ThemeTokens, UI_TRANSITION_DURATION, contrast_ratio, gpui_kit::WindowAppearance,
    motion_allowed, resolve_is_dark,
};

#[test]
fn light_and_dark_palettes_meet_wcag_aa_contrast_targets() {
    for dark in [false, true] {
        let tokens = ThemeTokens::from_dark(dark, nndesk_ui::gpui_kit::px(16.0));
        let mode_label = if dark { "dark" } else { "light" };

        // 正文文字在主背景、侧栏、表面与选中态上必须达到 WCAG AA (>= 4.5)
        let body_on_bg = contrast_ratio(tokens.foreground, tokens.background);
        assert!(
            body_on_bg >= 10.0,
            "{mode_label}: foreground/background 对比度不足 ({body_on_bg:.2})"
        );

        let body_on_sidebar = contrast_ratio(tokens.foreground, tokens.sidebar);
        assert!(
            body_on_sidebar >= 10.0,
            "{mode_label}: foreground/sidebar 对比度不足 ({body_on_sidebar:.2})"
        );

        let body_on_surface = contrast_ratio(tokens.foreground, tokens.surface);
        assert!(
            body_on_surface >= 10.0,
            "{mode_label}: foreground/surface 对比度不足 ({body_on_surface:.2})"
        );

        let body_on_selected = contrast_ratio(tokens.foreground, tokens.selected);
        assert!(
            body_on_selected >= 7.0,
            "{mode_label}: foreground/selected 对比度不足 ({body_on_selected:.2})"
        );

        // 次级文字在主背景与侧栏上满足 WCAG AA (>= 4.5)
        let muted_on_bg = contrast_ratio(tokens.muted, tokens.background);
        assert!(
            muted_on_bg >= 4.5,
            "{mode_label}: muted/background 对比度不足 ({muted_on_bg:.2})"
        );

        let muted_on_sidebar = contrast_ratio(tokens.muted, tokens.sidebar);
        assert!(
            muted_on_sidebar >= 4.5,
            "{mode_label}: muted/sidebar 对比度不足 ({muted_on_sidebar:.2})"
        );

        // 主强调按钮前景白字与强调色对比度 >= 3.5（大号按钮/UI 控件标准 >= 3.0）
        let primary_btn = contrast_ratio(tokens.primary_foreground, tokens.accent);
        assert!(
            primary_btn >= 3.5,
            "{mode_label}: primary_foreground/accent 对比度不足 ({primary_btn:.2})"
        );

        // 在线状态胶囊文字在胶囊底色上高对比可读
        let (pill_bg, pill_fg) = tokens.status_pill_colors(true);
        let pill_ratio = contrast_ratio(pill_fg, pill_bg);
        assert!(
            pill_ratio >= 10.0,
            "{mode_label}: status_pill 对比度不足 ({pill_ratio:.2})"
        );

        // 危险色在浮层表面上清晰可辨 (>= 4.0)
        let danger_on_popup = contrast_ratio(tokens.danger, tokens.popup_surface);
        assert!(
            danger_on_popup >= 4.0,
            "{mode_label}: danger/popup_surface 对比度不足 ({danger_on_popup:.2})"
        );

        // 性能监控 HUD 文本在半透明暗底上清晰可读 (>= 10.0)
        let hud_ratio = contrast_ratio(tokens.hud_foreground, tokens.hud_surface);
        assert!(
            hud_ratio >= 10.0,
            "{mode_label}: hud_foreground/hud_surface 对比度不足 ({hud_ratio:.2})"
        );
    }
}

#[test]
fn theme_preference_resolves_system_appearance_and_motion_gate() {
    assert!(!resolve_is_dark(
        ThemePreference::Light,
        WindowAppearance::Dark
    ));
    assert!(resolve_is_dark(
        ThemePreference::Dark,
        WindowAppearance::Light
    ));
    assert!(resolve_is_dark(
        ThemePreference::System,
        WindowAppearance::Dark
    ));
    assert!(resolve_is_dark(
        ThemePreference::System,
        WindowAppearance::VibrantDark
    ));
    assert!(!resolve_is_dark(
        ThemePreference::System,
        WindowAppearance::Light
    ));

    // 统一短过渡时长必须锁定 140ms，系统或用户任一开启减动效即禁播
    assert_eq!(UI_TRANSITION_DURATION.as_millis(), 140);
    assert!(motion_allowed(false, false));
    assert!(!motion_allowed(true, false));
    assert!(!motion_allowed(false, true));
    assert!(!motion_allowed(true, true));
}
