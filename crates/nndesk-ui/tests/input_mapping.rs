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
        ("left", LocalShortcutAction::PrevDisplay),
        ("ArrowLeft", LocalShortcutAction::PrevDisplay),
        ("right", LocalShortcutAction::NextDisplay),
        ("ArrowRight", LocalShortcutAction::NextDisplay),
        ("m", LocalShortcutAction::ToggleControlCenter),
        ("enter", LocalShortcutAction::ToggleCursorMode),
        ("g", LocalShortcutAction::ToggleHideFullscreenStrip),
        ("h", LocalShortcutAction::ToggleTelemetryHud),
        ("u", LocalShortcutAction::ToggleMiniWindow),
        ("t", LocalShortcutAction::OpenRemoteTerminal),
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

    // Alt+Shift+V 精准命中观看模式切换，带额外 Ctrl 时不误拦
    let alt_shift_v = Keystroke {
        modifiers: Modifiers {
            alt: true,
            shift: true,
            ..Modifiers::none()
        },
        key: "v".to_owned(),
        key_char: None,
    };
    assert_eq!(
        InputBridge::match_local_shortcut(&alt_shift_v),
        Some(LocalShortcutAction::ToggleViewOnly)
    );
    let ctrl_alt_shift_v = Keystroke {
        modifiers: Modifiers {
            control: true,
            alt: true,
            shift: true,
            ..Modifiers::none()
        },
        key: "v".to_owned(),
        key_char: None,
    };
    assert_eq!(InputBridge::match_local_shortcut(&ctrl_alt_shift_v), None);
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

#[test]
fn game_relative_mouse_computes_deltas_blocks_view_only_and_resets_on_focus_loss() {
    let mut bridge = InputBridge::new();

    // 首个采样建立锚点不跳变
    assert_eq!(
        bridge.on_relative_mouse_move(100.0, 200.0, AccessMode::FullControl),
        None
    );
    // 后续位移准确计算相对 (dx, dy)
    assert_eq!(
        bridge.on_relative_mouse_move(118.4, 187.2, AccessMode::FullControl),
        Some((18, -13))
    );
    // 零位移不产生无效包
    assert_eq!(
        bridge.on_relative_mouse_move(118.4, 187.2, AccessMode::FullControl),
        None
    );
    // 观看模式严格屏蔽相对位移
    assert_eq!(
        bridge.on_relative_mouse_move(160.0, 240.0, AccessMode::ViewOnly),
        None
    );
    // 失焦后重置相对锚点，重新获焦的首帧绝不产生大跨度跳变
    let _ = bridge.on_focus_lost(AccessMode::FullControl);
    assert_eq!(
        bridge.on_relative_mouse_move(500.0, 400.0, AccessMode::FullControl),
        None
    );
    assert_eq!(
        bridge.on_relative_mouse_move(505.0, 392.0, AccessMode::FullControl),
        Some((5, -8))
    );
    // 极端大位移安全钳制在 i16 范围内且拒绝 NaN
    assert_eq!(
        bridge.on_relative_mouse_move(f32::NAN, 10.0, AccessMode::FullControl),
        None
    );
    assert_eq!(
        bridge.on_relative_mouse_move(100_000.0, -100_000.0, AccessMode::FullControl),
        Some((i16::MAX, i16::MIN))
    );

    // 未在画布内按下的鼠标按钮在画布外（如顶栏按钮）抬起时绝不产生幽灵释放事件
    let coord = nndesk_application::NormalizedCoord::from_unit_f32(0.25, 0.5);
    assert_eq!(
        bridge.on_mouse_move(coord, AccessMode::FullControl),
        Some(coord)
    );
    assert_eq!(
        bridge.on_mouse_button(
            GpuiMouseButton::Left,
            KeyState::Released,
            0,
            None,
            AccessMode::FullControl,
        ),
        None
    );
    // 画布内按下后拖出画布外抬起仍正常成对释放，避免远端拖拽卡死
    assert!(
        bridge
            .on_mouse_button(
                GpuiMouseButton::Left,
                KeyState::Pressed,
                0,
                Some(coord),
                AccessMode::FullControl,
            )
            .is_some()
    );
    assert!(
        bridge
            .on_mouse_button(
                GpuiMouseButton::Left,
                KeyState::Released,
                0,
                None,
                AccessMode::FullControl,
            )
            .is_some()
    );
    assert_eq!(
        bridge.on_mouse_button(
            GpuiMouseButton::Left,
            KeyState::Released,
            0,
            None,
            AccessMode::FullControl,
        ),
        None
    );
}

#[test]
fn touchpad_pinch_zoom_accumulates_synthesizes_ctrl_and_releases_cleanly() {
    use nndesk_application::hid;
    use nndesk_ui::gpui_kit::TouchPhase;

    let mut bridge = InputBridge::new();

    // 1. 观看模式与非推流态必须静默忽略捏合缩放且绝不激活合成 Ctrl
    assert!(
        bridge
            .on_pinch(0.25, TouchPhase::Moved, AccessMode::ViewOnly, true)
            .is_empty()
    );
    assert!(
        bridge
            .on_pinch(0.25, TouchPhase::Moved, AccessMode::FullControl, false)
            .is_empty()
    );
    assert!(!bridge.is_pinch_zoom_modifier_active());

    // 2. 正常放大流程：Started 清零 -> 微小 Move 累积不丢步 -> 首次非零步合成 LCtrl Down + 高精度滚轮 -> Ended 释放 LCtrl
    assert!(
        bridge
            .on_pinch(0.0, TouchPhase::Started, AccessMode::FullControl, true)
            .is_empty()
    );
    // 0.001 * 600 = 0.6（不足 1 微步），暂存到累积器
    assert!(
        bridge
            .on_pinch(0.001, TouchPhase::Moved, AccessMode::FullControl, true)
            .is_empty()
    );
    assert!(!bridge.is_pinch_zoom_modifier_active());

    // 再叠加 0.001（合计 1.2 微步 -> 产出 +1 微步，余 0.2），首次按下合成 LCtrl
    let first_move = bridge.on_pinch(0.001, TouchPhase::Moved, AccessMode::FullControl, true);
    assert_eq!(first_move.len(), 2);
    assert!(matches!(
        first_move[0],
        ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::CONTROL_LEFT),
            state: KeyState::Pressed,
            ..
        }
    ));
    assert_eq!(
        first_move[1],
        ReliableInputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 1,
            high_resolution: true,
        }
    );
    assert!(bridge.is_pinch_zoom_modifier_active());

    // 后续缩小移动不再重复按下 LCtrl，仅发送负向高精度滚轮
    let second_move = bridge.on_pinch(-0.20, TouchPhase::Moved, AccessMode::FullControl, true);
    assert_eq!(second_move.len(), 1);
    assert_eq!(
        second_move[0],
        ReliableInputEvent::MouseWheel {
            delta_x: 0,
            delta_y: -119,
            high_resolution: true,
        }
    );

    // 手势结束精准成对释放合成 LCtrl，绝不卡键
    let ended = bridge.on_pinch(0.0, TouchPhase::Ended, AccessMode::FullControl, true);
    assert_eq!(ended.len(), 1);
    assert!(matches!(
        ended[0],
        ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::CONTROL_LEFT),
            state: KeyState::Released,
            ..
        }
    ));
    assert!(!bridge.is_pinch_zoom_modifier_active());
}

#[test]
fn touchpad_pinch_coexists_with_physical_ctrl_and_clears_on_focus_loss() {
    use nndesk_application::hid;
    use nndesk_ui::gpui_kit::TouchPhase;

    // 1. 物理 Ctrl 已按住时：不重复按合成 Ctrl，手势结束也不误释放物理 Ctrl
    let mut bridge = InputBridge::new();
    let _ = bridge.on_modifiers_changed(
        Modifiers {
            control: true,
            ..Modifiers::none()
        },
        AccessMode::FullControl,
    );
    let moved = bridge.on_pinch(0.20, TouchPhase::Moved, AccessMode::FullControl, true);
    assert_eq!(
        moved,
        vec![ReliableInputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 120,
            high_resolution: true,
        }]
    );
    assert!(!bridge.is_pinch_zoom_modifier_active());
    assert!(
        bridge
            .on_pinch(0.0, TouchPhase::Ended, AccessMode::FullControl, true)
            .is_empty()
    );

    // 2. 缩放中途失焦：on_focus_lost 必须清理合成状态并下发 ReleaseAllModifiers
    let mut bridge2 = InputBridge::new();
    let _ = bridge2.on_pinch(0.10, TouchPhase::Moved, AccessMode::FullControl, true);
    assert!(bridge2.is_pinch_zoom_modifier_active());
    let guard_events = bridge2.on_focus_lost(AccessMode::FullControl);
    assert!(guard_events.contains(&ReliableInputEvent::ReleaseAllModifiers));
    assert!(!bridge2.is_pinch_zoom_modifier_active());

    // 3. 旧式触摸板直接合成 MK_CONTROL + Scroll（物理 Ctrl 未按）：自动补齐 Ctrl 按下与释放闭环
    let mut bridge3 = InputBridge::new();
    let scroll_events = bridge3.on_scroll(
        nndesk_ui::gpui_kit::ScrollDelta::Lines(nndesk_ui::gpui_kit::point(0.0, 1.0)),
        Modifiers {
            control: true,
            ..Modifiers::none()
        },
        AccessMode::FullControl,
        true,
    );
    assert_eq!(scroll_events.len(), 3);
    assert!(matches!(
        scroll_events[0],
        ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::CONTROL_LEFT),
            state: KeyState::Pressed,
            ..
        }
    ));
    assert_eq!(
        scroll_events[1],
        ReliableInputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 1,
            high_resolution: false,
        }
    );
    assert!(matches!(
        scroll_events[2],
        ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::CONTROL_LEFT),
            state: KeyState::Released,
            ..
        }
    ));

    // 4. Windows DirectManipulation 惯性期尚未收到 Ended 时直接敲键（如 w）：
    //    必须先自动前置释放合成 LCtrl，绝不误触发 Ctrl+W 关闭标签页！
    let mut bridge4 = InputBridge::new();
    let _ = bridge4.on_pinch(0.10, TouchPhase::Moved, AccessMode::FullControl, true);
    assert!(bridge4.is_pinch_zoom_modifier_active());
    let key_w = Keystroke {
        modifiers: Modifiers::none(),
        key: "w".to_owned(),
        key_char: Some("w".to_owned()),
    };
    match bridge4.on_key_down(&key_w, AccessMode::FullControl, true, false) {
        KeyDispatchOutcome::RemoteEvents(events) => {
            assert_eq!(events.len(), 2);
            assert!(matches!(
                events[0],
                ReliableInputEvent::Key {
                    hid_usage: Some(hid::usage::CONTROL_LEFT),
                    state: KeyState::Released,
                    ..
                }
            ));
            assert!(matches!(
                events[1],
                ReliableInputEvent::Key {
                    hid_usage: Some(0x1A), // HID 'W'
                    state: KeyState::Pressed,
                    ..
                }
            ));
        }
        other => panic!("期望先释放合成 Ctrl 再发按键 W，实际得到 {other:?}"),
    }
    assert!(!bridge4.is_pinch_zoom_modifier_active());

    // 5. TouchPhase::Cancelled 同样必须清理合成 Ctrl
    let mut bridge5 = InputBridge::new();
    let _ = bridge5.on_pinch(0.10, TouchPhase::Moved, AccessMode::FullControl, true);
    let cancelled = bridge5.on_pinch(0.0, TouchPhase::Cancelled, AccessMode::FullControl, true);
    assert_eq!(cancelled.len(), 1);
    assert!(!bridge5.is_pinch_zoom_modifier_active());
}

#[test]
fn input_elevation_required_ack_is_silent_in_tracker() {
    use nndesk_ui::{SystemControlAck, SystemControlAckTracker, SystemControlKind};

    let mut tracker = SystemControlAckTracker::default();
    let blocked = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::InputElevationRequired,
        accepted: false,
        detail: Some("SendInput 被系统 UIPI 拦截".to_owned()),
    });
    assert!(blocked.message.is_empty());
    let recovered = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::InputElevationRequired,
        accepted: true,
        detail: None,
    });
    assert!(recovered.message.is_empty());
}

/// 回归测试：设置页功能快捷键一览必须完整补齐控制中心 (`Ctrl+Alt+M` / `⌃⌥M`) 与 `Ctrl+Alt+Del`，
/// 并统一更正为「隐藏全屏顶部提示条」而非过期「悬浮球」文案。
#[test]
fn settings_shortcut_labels_cover_control_center_ctrl_alt_del_and_top_strip_copy() {
    use nndesk_domain::DeviceOs;
    use nndesk_ui::settings_shortcut_labels_for_os;

    let win = settings_shortcut_labels_for_os(DeviceOs::Windows);
    assert_eq!(win.len(), 10);
    assert!(
        win.iter()
            .any(|(l, k)| l.contains("控制中心") && *k == "Ctrl + Alt + M")
    );
    assert!(
        win.iter()
            .any(|(l, k)| l.contains("Ctrl+Alt+Del") && *k == "Ctrl + Alt + End")
    );
    assert!(win.iter().any(|(l, _)| *l == "隐藏全屏顶部提示条"));
    assert!(win.iter().all(|(l, _)| !l.contains("悬浮球")));

    let mac = settings_shortcut_labels_for_os(DeviceOs::MacOs);
    assert!(
        mac.iter()
            .any(|(l, k)| l.contains("控制中心") && *k == "⌃⌥M")
    );
    assert!(
        mac.iter()
            .any(|(l, k)| l.contains("Ctrl+Alt+Del") && *k == "⌃⌥⌫")
    );
    assert!(mac.iter().any(|(l, _)| *l == "隐藏全屏顶部提示条"));

    let linux = settings_shortcut_labels_for_os(DeviceOs::Linux);
    assert!(
        linux
            .iter()
            .any(|(l, k)| l.contains("控制中心") && *k == "Ctrl + Alt + M")
    );
    assert!(
        linux
            .iter()
            .any(|(l, k)| l.contains("Ctrl+Alt+Del") && *k == "Ctrl + Alt + End")
    );
}

/// 回归测试（Wave 7 P0-2）：拖拽期间发生窗口失焦或触发本地快捷键时，`on_focus_lost` 必须为所有已按下鼠标键
/// 对称补发 `MouseButton { state: Released }` 并附加 `ReleaseAllModifiers`，杜绝远端永久卡左键/卡拖拽。
#[test]
fn focus_lost_releases_held_mouse_buttons_symmetrically_before_release_all_modifiers() {
    let mut bridge = InputBridge::new();
    let coord = NormalizedCoord::from_unit_f32(0.4, 0.5);
    assert!(
        bridge
            .on_mouse_button(
                GpuiMouseButton::Left,
                KeyState::Pressed,
                2,
                Some(coord),
                AccessMode::FullControl,
            )
            .is_some()
    );
    let released = bridge.on_focus_lost(AccessMode::FullControl);
    assert!(
        released.iter().any(|ev| matches!(
            ev,
            ReliableInputEvent::MouseButton {
                button: nndesk_application::MouseButton::Left,
                state: KeyState::Released,
                display_id: 2,
                ..
            }
        )),
        "expected MouseButton::Left Released on focus loss, got: {released:?}"
    );
    assert_eq!(
        released.last(),
        Some(&ReliableInputEvent::ReleaseAllModifiers)
    );
    // 失焦已释放后，后续物理抬起不得重复发送幽灵 Released。
    assert_eq!(
        bridge.on_mouse_button(
            GpuiMouseButton::Left,
            KeyState::Released,
            2,
            Some(coord),
            AccessMode::FullControl,
        ),
        None
    );
}

/// 回归测试：macOS 开启中文输入法控制 Windows 时，`，`、`。`、`、`、`【`、`】` 等物理标点键必须映射为
/// 真实物理 USB HID / Windows 扫描码，而非被静默丢弃；且按下与抬起期间切换 Shift 或输入法（如 `>` 按下、`.` 抬起，
/// 或 `。` 按下、`.` 抬起）必须按物理 HID 严格成对释放，杜绝卡键；未知小语种单字符回退 `UnicodeText`。
#[test]
fn macos_cjk_ime_punctuation_and_shifted_release_work_without_stuck_keys() {
    use nndesk_domain::DeviceOs;

    let mut bridge = InputBridge::with_local_os(DeviceOs::MacOs);
    bridge.set_remote_os(Some(DeviceOs::Windows));

    // 1. macOS 中文输入法下按下 `，` (0x36 -> 0x33) 与 `。` (0x37 -> 0x34)，`prefer_character_input = false`
    for (ime_key, ascii_key, expected_hid, expected_sc) in
        [("，", ",", 0x36u16, 0x33u32), ("。", ".", 0x37u16, 0x34u32)]
    {
        let down = Keystroke {
            modifiers: Modifiers::none(),
            key: ime_key.to_owned(),
            key_char: Some(ime_key.to_owned()),
        };
        let outcome = bridge.on_key_down(&down, AccessMode::FullControl, true, false);
        assert_eq!(
            outcome,
            KeyDispatchOutcome::RemoteEvents(vec![ReliableInputEvent::Key {
                scancode: expected_sc,
                hid_usage: Some(expected_hid),
                state: KeyState::Pressed,
                modifiers: ModifierFlags::default(),
            }])
        );
        assert_eq!(bridge.tracked_key_count(), 1);

        // 模拟按下期间切换输入法，抬起时上报 ASCII 键名，仍能按物理 HID 精准配对释放
        let up = Keystroke {
            modifiers: Modifiers::none(),
            key: ascii_key.to_owned(),
            key_char: Some(ascii_key.to_owned()),
        };
        assert_eq!(
            bridge.on_key_up(&up, AccessMode::FullControl),
            Some(ReliableInputEvent::Key {
                scancode: expected_sc,
                hid_usage: Some(expected_hid),
                state: KeyState::Released,
                modifiers: ModifierFlags::default(),
            })
        );
        assert_eq!(bridge.tracked_key_count(), 0);
    }

    // 2. Shift 先松开场景：GPUI 按下 `Shift+.` 上报 `key = ">"`，松开 Shift 后抬起 `.` 上报 `key = "."`，绝不卡键
    let shifted_down = Keystroke {
        modifiers: Modifiers::none(),
        key: ">".to_owned(),
        key_char: Some(">".to_owned()),
    };
    assert!(matches!(
        bridge.on_key_down(&shifted_down, AccessMode::FullControl, true, false),
        KeyDispatchOutcome::RemoteEvents(_)
    ));
    let unshifted_up = Keystroke {
        modifiers: Modifiers::none(),
        key: ".".to_owned(),
        key_char: Some(".".to_owned()),
    };
    assert_eq!(
        bridge.on_key_up(&unshifted_up, AccessMode::FullControl),
        Some(ReliableInputEvent::Key {
            scancode: 0x34,
            hid_usage: Some(0x37),
            state: KeyState::Released,
            modifiers: ModifierFlags::default(),
        })
    );
    assert_eq!(bridge.tracked_key_count(), 0);

    // 3. 未收录到物理 HID 表的非 ASCII 可打印字符（如欧语重音 `é`）在无功能修饰键时回退 UnicodeText；
    //    纯 ASCII 未知标识符仍保持 Ignored。
    let accented = Keystroke {
        modifiers: Modifiers::none(),
        key: "é".to_owned(),
        key_char: Some("é".to_owned()),
    };
    assert_eq!(
        bridge.on_key_down(&accented, AccessMode::FullControl, true, false),
        KeyDispatchOutcome::RemoteEvents(vec![ReliableInputEvent::UnicodeText {
            text: "é".to_owned(),
        }])
    );
    let unknown_ident = Keystroke {
        modifiers: Modifiers::none(),
        key: "UnknownKey".to_owned(),
        key_char: None,
    };
    assert_eq!(
        bridge.on_key_down(&unknown_ident, AccessMode::FullControl, true, false),
        KeyDispatchOutcome::Ignored
    );
    // 未知功能键名即便意外携带 ASCII `key_char`，也不得误发为 `UnicodeText`
    let unknown_with_ascii_char = Keystroke {
        modifiers: Modifiers::none(),
        key: "UnknownSpecialKey".to_owned(),
        key_char: Some("x".to_owned()),
    };
    assert_eq!(
        bridge.on_key_down(
            &unknown_with_ascii_char,
            AccessMode::FullControl,
            true,
            false
        ),
        KeyDispatchOutcome::Ignored
    );

    // 4. 中文/全角输入法下 `Ctrl+Alt+【/『/〔`、`Ctrl+Alt+】/』/〕` 及全角 `Ctrl+Alt+Ｆ` 均经 HID 唯一真值源命中本地快捷键
    for prev_key in ["【", "「", "『", "〔", "［"] {
        assert_eq!(
            InputBridge::match_local_shortcut(&ctrl_alt_key(prev_key)),
            Some(LocalShortcutAction::PrevDisplay),
            "键 {prev_key:?} 应命中 PrevDisplay"
        );
    }
    for next_key in ["】", "」", "』", "〕", "］"] {
        assert_eq!(
            InputBridge::match_local_shortcut(&ctrl_alt_key(next_key)),
            Some(LocalShortcutAction::NextDisplay),
            "键 {next_key:?} 应命中 NextDisplay"
        );
    }
    assert_eq!(
        InputBridge::match_local_shortcut(&ctrl_alt_key("Ｆ")),
        Some(LocalShortcutAction::ToggleFullscreen)
    );
}
