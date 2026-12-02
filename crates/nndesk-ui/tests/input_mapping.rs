//! 键鼠输入映射、本地保留快捷键拦截、观看模式静默屏蔽与失焦防卡键测试。
//!
//! @author kongweiguang

use nndesk_application::{
    KeyState, ModifierFlags, MouseButton as ProtocolMouseButton, NormalizedCoord,
    ReliableInputEvent,
};
use nndesk_domain::AccessMode;
use nndesk_ui::{
    InputBridge, KeyDispatchOutcome, LOCAL_CAPTURE_KEY_CONTEXT, LocalShortcutAction,
    gpui_kit::{Keystroke, Modifiers, MouseButton as GpuiMouseButton, NavigationDirection},
    key_name_to_scancode, map_mouse_button, to_modifier_flags,
};

/// 构造仅开启 Ctrl+Alt 的按键事件，用于验证最高优先级本地保留组合键。
fn ctrl_alt_key(key: &str) -> Keystroke {
    Keystroke {
        modifiers: Modifiers {
            control: true,
            alt: true,
            ..Modifiers::none()
        },
        key: key.to_owned(),
        key_char: None,
    }
}

#[test]
fn local_reserved_shortcuts_match_strictly_and_never_leak_to_remote() {
    assert_eq!(LOCAL_CAPTURE_KEY_CONTEXT, "NndeskRemoteCaptured");

    let cases = [
        ("f", LocalShortcutAction::ToggleFullscreen),
        ("F", LocalShortcutAction::ToggleFullscreen),
        ("right", LocalShortcutAction::NextDisplay),
        ("ArrowRight", LocalShortcutAction::NextDisplay),
        ("m", LocalShortcutAction::ToggleControlCenter),
        ("g", LocalShortcutAction::ToggleCursorMode),
        ("h", LocalShortcutAction::ToggleTelemetryHud),
        ("end", LocalShortcutAction::SendCtrlAltDel),
        ("break", LocalShortcutAction::SendCtrlAltDel),
    ];

    for (key, expected) in cases {
        let mut bridge = InputBridge::new();
        // 先按下一个普通键，确保触发本地快捷键时预先释放并发送 ReleaseAllModifiers
        let normal = Keystroke {
            modifiers: Modifiers::none(),
            key: "a".to_owned(),
            key_char: Some("a".to_owned()),
        };
        assert!(matches!(
            bridge.on_key_down(&normal, AccessMode::FullControl, true, false),
            KeyDispatchOutcome::RemoteEvents(_)
        ));

        let outcome = bridge.on_key_down(&ctrl_alt_key(key), AccessMode::FullControl, true, false);
        match outcome {
            KeyDispatchOutcome::LocalShortcut { action, pre_events } => {
                assert_eq!(action, expected);
                assert!(
                    pre_events.contains(&ReliableInputEvent::ReleaseAllModifiers),
                    "触发本地保留组合键前必须释放所有远端修饰键"
                );
            }
            other => panic!("期望拦截本地保留快捷键 {key}，却得到 {other:?}"),
        }
    }

    // 附加 Shift 或 Platform 修饰键的组合不应被误拦为本地快捷键
    let ctrl_alt_shift_f = Keystroke {
        modifiers: Modifiers {
            control: true,
            alt: true,
            shift: true,
            ..Modifiers::none()
        },
        key: "f".to_owned(),
        key_char: None,
    };
    assert_eq!(InputBridge::match_local_shortcut(&ctrl_alt_shift_f), None);
}

#[test]
fn view_only_mode_blocks_all_remote_inputs_but_allows_local_shortcuts() {
    let mut bridge = InputBridge::new();
    let key_a = Keystroke {
        modifiers: Modifiers::none(),
        key: "a".to_owned(),
        key_char: Some("a".to_owned()),
    };

    assert_eq!(
        bridge.on_key_down(&key_a, AccessMode::ViewOnly, true, false),
        KeyDispatchOutcome::Ignored
    );
    assert_eq!(bridge.on_key_up(&key_a, AccessMode::ViewOnly), None);
    assert!(
        bridge
            .on_modifiers_changed(
                Modifiers {
                    control: true,
                    ..Modifiers::none()
                },
                AccessMode::ViewOnly
            )
            .is_empty()
    );
    assert_eq!(
        bridge.on_mouse_move(
            NormalizedCoord::from_unit_f32(0.5, 0.5),
            AccessMode::ViewOnly
        ),
        None
    );
    assert_eq!(
        bridge.on_mouse_button(
            GpuiMouseButton::Left,
            KeyState::Pressed,
            0,
            Some(NormalizedCoord::from_unit_f32(0.5, 0.5)),
            AccessMode::ViewOnly
        ),
        None
    );

    // 观看模式下仍允许本地快捷键显隐 HUD 或切全屏，且不发送远端释放包
    assert_eq!(
        bridge.on_key_down(&ctrl_alt_key("h"), AccessMode::ViewOnly, true, false),
        KeyDispatchOutcome::LocalShortcut {
            action: LocalShortcutAction::ToggleTelemetryHud,
            pre_events: Vec::new(),
        }
    );
}

#[test]
fn non_streaming_keys_never_pollute_tracked_keys_and_keep_local_shortcuts() {
    let mut bridge = InputBridge::new();
    let key_a = Keystroke {
        modifiers: Modifiers::none(),
        key: "a".to_owned(),
        key_char: Some("a".to_owned()),
    };

    assert_eq!(
        bridge.on_key_down(&key_a, AccessMode::FullControl, false, false),
        KeyDispatchOutcome::Ignored
    );
    assert_eq!(bridge.tracked_key_count(), 0);
    assert_eq!(bridge.on_key_up(&key_a, AccessMode::FullControl), None);

    // 非推流阶段本地保留组合键仍应生效，且不产生远端预释放包
    assert_eq!(
        bridge.on_key_down(&ctrl_alt_key("f"), AccessMode::FullControl, false, false),
        KeyDispatchOutcome::LocalShortcut {
            action: LocalShortcutAction::ToggleFullscreen,
            pre_events: Vec::new(),
        }
    );
    assert_eq!(bridge.tracked_key_count(), 0);
}

#[test]
fn focus_loss_releases_tracked_keys_and_emits_release_all_modifiers() {
    let mut bridge = InputBridge::new();
    bridge.set_capturing(true);

    let key_w = Keystroke {
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::none()
        },
        key: "w".to_owned(),
        key_char: Some("W".to_owned()),
    };
    assert!(matches!(
        bridge.on_key_down(&key_w, AccessMode::FullControl, true, false),
        KeyDispatchOutcome::RemoteEvents(_)
    ));
    assert_eq!(bridge.tracked_key_count(), 1);

    let released = bridge.on_focus_lost(AccessMode::FullControl);
    assert!(!bridge.is_capturing());
    assert_eq!(bridge.tracked_key_count(), 0);
    assert!(released.iter().any(|ev| matches!(
        ev,
        ReliableInputEvent::Key {
            scancode: 0x0011,
            state: KeyState::Released,
            ..
        }
    )));
    let release_all_count = released
        .iter()
        .filter(|ev| matches!(ev, ReliableInputEvent::ReleaseAllModifiers))
        .count();
    assert_eq!(release_all_count, 1);
    assert_eq!(
        released.last(),
        Some(&ReliableInputEvent::ReleaseAllModifiers)
    );
}

#[test]
fn scancode_modifier_flags_and_mouse_button_mappings_are_accurate() {
    assert_eq!(key_name_to_scancode("escape"), Some(0x0001));
    assert_eq!(key_name_to_scancode("enter"), Some(0x001C));
    assert_eq!(key_name_to_scancode("delete"), Some(0xE053));
    assert_eq!(key_name_to_scancode("ArrowRight"), Some(0xE04D));

    let flags = to_modifier_flags(Modifiers {
        control: true,
        shift: true,
        alt: false,
        platform: true,
        function: false,
    });
    assert!(flags.contains(ModifierFlags::CTRL));
    assert!(flags.contains(ModifierFlags::SHIFT));
    assert!(!flags.contains(ModifierFlags::ALT));
    assert!(flags.contains(ModifierFlags::META));

    assert_eq!(
        map_mouse_button(GpuiMouseButton::Navigate(NavigationDirection::Back)),
        ProtocolMouseButton::Back
    );
    assert_eq!(
        map_mouse_button(GpuiMouseButton::Navigate(NavigationDirection::Forward)),
        ProtocolMouseButton::Forward
    );
}
