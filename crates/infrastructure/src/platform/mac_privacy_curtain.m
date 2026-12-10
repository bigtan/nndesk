// macOS 两阶段零泄密防窥保护幕（`CGShieldingWindowLevel`）、`SetsCursorInBackground` 隐藏物理光标、
// `⌃⌥P` 本地紧急退出与 `CGSetDisplayTransferByTable` 全黑 Gamma LUT 真熄屏（1s 压制定时器）桥接实现。
//
// 核心防黑屏自锁顺序：
// 1. `nndesk_mac_privacy_prepare_hidden` 在 AppKit 主线程创建 `alphaValue = 0.0` 全透明屏蔽窗并返回 `CGWindowID` 数组；
// 2. 组合根将 `CGWindowID` 同步给 `ScreenCapturer::set_excluded_windows` 并确认新一代过滤器 `filter_epoch` 生效；
// 3. `nndesk_mac_privacy_reveal` 将窗口置为 `alphaValue = 1.0`、隐藏本地光标并按需开启全黑 Gamma LUT。
//
// @author kongweiguang

#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#include <dlfcn.h>
#include <stdbool.h>
#include <stdint.h>
#include <unistd.h>

typedef void (*NNDeskMacEmergencyHotkeyFn)(void);
typedef void (*NNDeskMacLayoutChangedFn)(const uint32_t *window_ids, size_t count);
typedef int32_t (*CGSDefaultConnectionFn)(void);
typedef int32_t (*CGSSetConnectionPropertyFn)(int32_t, int32_t, CFStringRef, CFTypeRef);

static NSMutableArray<NSWindow *> *g_privacy_windows = nil;
static id g_screen_observer = nil;
static dispatch_source_t g_gamma_timer = nil;
static CFMachPortRef g_key_tap = NULL;
static CFRunLoopSourceRef g_key_tap_source = NULL;
static bool g_pointer_hidden = false;
static bool g_gamma_dark = false;
static bool g_eaten_p = false;
static bool g_show_notice = true;
static uint32_t g_our_virtual_vendor = 0x4E4E;
static NNDeskMacEmergencyHotkeyFn g_on_hotkey_cb = NULL;
static NNDeskMacLayoutChangedFn g_on_layout_cb = NULL;

static const uint32_t kPlaceholderVendor = 0x756E6B6E;
static const uint32_t kPlaceholderModel = 0x76697274;
static const int64_t kVK_ANSI_P = 0x23;

// 在 AppKit 主线程同步执行闭包；若当前无 GUI 主循环且非主线程则返回 false。
static bool run_on_appkit_main_sync(void (^block)(void)) {
    if ([NSThread isMainThread]) {
        block();
        return true;
    }
    if (NSApp == nil) {
        return false;
    }
    dispatch_sync(dispatch_get_main_queue(), block);
    return true;
}

// 探测当前进程是否具备可用的 AppKit 主线程/NSApp 环境。
bool nndesk_mac_privacy_is_supported(void) {
    @autoreleasepool {
        return NSApp != nil || [NSThread isMainThread];
    }
}

// 注册物理紧急退出热键回调与显示器插拔透明窗口重建回调。
void nndesk_mac_privacy_set_callbacks(
    NNDeskMacEmergencyHotkeyFn on_hotkey,
    NNDeskMacLayoutChangedFn on_layout
) {
    g_on_hotkey_cb = on_hotkey;
    g_on_layout_cb = on_layout;
}

// 动态开启后台进程连接级光标显隐权限（`SetsCursorInBackground`）。
static bool enable_background_cursor_control(void) {
    static bool s_checked = false;
    static bool s_ok = false;
    if (s_checked) {
        return s_ok;
    }
    s_checked = true;
    void *conn_sym = dlsym(RTLD_DEFAULT, "_CGSDefaultConnection");
    void *set_sym = dlsym(RTLD_DEFAULT, "CGSSetConnectionProperty");
    if (!conn_sym || !set_sym) {
        return false;
    }
    int32_t cid = ((CGSDefaultConnectionFn)conn_sym)();
    int32_t rc = ((CGSSetConnectionPropertyFn)set_sym)(
        cid, cid, CFSTR("SetsCursorInBackground"), kCFBooleanTrue
    );
    s_ok = (rc == 0);
    return s_ok;
}

static uint32_t apply_zero_gamma_on_real_displays(void) {
    const CGGammaValue zero[2] = {0.0f, 0.0f};
    CGDirectDisplayID ids[32];
    uint32_t count = 0;
    if (CGGetActiveDisplayList(32, ids, &count) != kCGErrorSuccess) {
        return 0;
    }
    uint32_t applied = 0;
    for (uint32_t i = 0; i < count; i++) {
        uint32_t vendor = CGDisplayVendorNumber(ids[i]);
        uint32_t model = CGDisplayModelNumber(ids[i]);
        if (vendor == g_our_virtual_vendor ||
            (vendor == kPlaceholderVendor && model == kPlaceholderModel)) {
            continue;
        }
        if (CGSetDisplayTransferByTable(ids[i], 2, zero, zero, zero) == kCGErrorSuccess) {
            applied++;
        }
    }
    return applied;
}

static void stop_gamma_timer_and_restore_colorsync(void) {
    if (g_gamma_timer) {
        dispatch_source_cancel(g_gamma_timer);
        g_gamma_timer = nil;
    }
    if (g_gamma_dark) {
        CGDisplayRestoreColorSyncSettings();
        g_gamma_dark = false;
    }
}

// 供看门狗与冷启动在任意线程无锁幂等恢复系统鼠标光标与物理屏 ColorSync Gamma LUT。
void nndesk_mac_restore_gamma_and_cursor(void) {
    CGDisplayRestoreColorSyncSettings();
    CGDisplayShowCursor(CGMainDisplayID());
}

static NSTextField *make_centered_label(NSString *text, CGFloat font_size, CGFloat white) {
    NSTextField *lbl = [NSTextField labelWithString:text];
    lbl.font = [NSFont systemFontOfSize:font_size weight:NSFontWeightMedium];
    lbl.textColor = [NSColor colorWithWhite:white alpha:1.0];
    [lbl sizeToFit];
    return lbl;
}

static NSView *build_curtain_view(NSSize size, bool show_notice) {
    NSView *view = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, size.width, size.height)];
    if (show_notice) {
        NSTextField *title = make_centered_label(
            @"隐私防窥模式已开启 · 此 Mac 屏幕已被远程安全保护", 22.0, 0.36
        );
        NSTextField *hint = make_centered_label(
            @"在这台 Mac 物理键盘按 ⌃⌥P（Control + Option + P）可紧急退出隐私防窥", 13.0, 0.25
        );
        CGFloat mid_y = (size.height - title.frame.size.height) * 0.5;
        title.frame = NSMakeRect(
            (size.width - title.frame.size.width) * 0.5,
            mid_y,
            title.frame.size.width,
            title.frame.size.height
        );
        hint.frame = NSMakeRect(
            (size.width - hint.frame.size.width) * 0.5,
            mid_y - 34.0,
            hint.frame.size.width,
            hint.frame.size.height
        );
        [view addSubview:title];
        [view addSubview:hint];
    }
    return view;
}

static void rebuild_transparent_windows_on_main(void) {
    if (!g_privacy_windows) {
        g_privacy_windows = [[NSMutableArray alloc] init];
    }
    for (NSWindow *old in g_privacy_windows) {
        [old orderOut:nil];
    }
    [g_privacy_windows removeAllObjects];

    NSInteger shield_level = (NSInteger)CGShieldingWindowLevel();
    for (NSScreen *screen in [NSScreen screens]) {
        NSWindow *w = [[NSWindow alloc] initWithContentRect:screen.frame
                                                  styleMask:NSWindowStyleMaskBorderless
                                                    backing:NSBackingStoreBuffered
                                                      defer:NO];
        [w setReleasedWhenClosed:NO];
        w.backgroundColor = [NSColor blackColor];
        w.opaque = YES;
        w.hasShadow = NO;
        w.ignoresMouseEvents = YES;
        w.level = shield_level;
        w.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces |
                               NSWindowCollectionBehaviorFullScreenAuxiliary |
                               NSWindowCollectionBehaviorStationary |
                               NSWindowCollectionBehaviorIgnoresCycle;
        w.sharingType = NSWindowSharingNone;
        w.alphaValue = 0.0;
        w.contentView = build_curtain_view(screen.frame.size, g_show_notice);
        [w setFrame:screen.frame display:NO];
        [w orderFrontRegardless];
        [g_privacy_windows addObject:w];
    }
}

static void hide_all_on_main(void);

static CGEventRef privacy_event_tap_cb(
    CGEventTapProxy proxy,
    CGEventType type,
    CGEventRef event,
    void *refcon
) {
    (void)proxy;
    (void)refcon;
    if (type == kCGEventTapDisabledByTimeout || type == kCGEventTapDisabledByUserInput) {
        if (g_key_tap) {
            CGEventTapEnable(g_key_tap, true);
        }
        return event;
    }
    if (CGEventGetIntegerValueField(event, kCGEventSourceUnixProcessID) == (int64_t)getpid() ||
        CGEventGetIntegerValueField(event, kCGEventSourceUserData) != 0) {
        return event;
    }
    if (CGEventGetIntegerValueField(event, kCGKeyboardEventKeycode) != kVK_ANSI_P) {
        return event;
    }
    if (type == kCGEventKeyUp && g_eaten_p) {
        g_eaten_p = false;
        return NULL;
    }
    CGEventFlags flags = CGEventGetFlags(event);
    bool ctrl = (flags & kCGEventFlagMaskControl) != 0;
    bool alt = (flags & kCGEventFlagMaskAlternate) != 0;
    bool cmd = (flags & kCGEventFlagMaskCommand) != 0;
    if (type == kCGEventKeyDown && ctrl && alt && !cmd) {
        if (!g_eaten_p && CGEventGetIntegerValueField(event, kCGKeyboardEventAutorepeat) == 0) {
            dispatch_async(dispatch_get_main_queue(), ^{
                hide_all_on_main();
                if (g_on_hotkey_cb) {
                    g_on_hotkey_cb();
                }
            });
        }
        g_eaten_p = true;
        return NULL;
    }
    return event;
}

static void install_hotkey_and_screen_observer_on_main(void) {
    if (!g_screen_observer) {
        g_screen_observer = [[NSNotificationCenter defaultCenter]
            addObserverForName:NSApplicationDidChangeScreenParametersNotification
                        object:nil
                         queue:[NSOperationQueue mainQueue]
                    usingBlock:^(NSNotification *note) {
                        (void)note;
                        if (g_privacy_windows.count == 0) {
                            return;
                        }
                        rebuild_transparent_windows_on_main();
                        if (g_gamma_dark) {
                            apply_zero_gamma_on_real_displays();
                        }
                        if (g_on_layout_cb && g_privacy_windows.count > 0) {
                            size_t n = g_privacy_windows.count > 32 ? 32 : g_privacy_windows.count;
                            NSMutableData *buf = [NSMutableData dataWithLength:n * sizeof(uint32_t)];
                            uint32_t *ids = (uint32_t *)buf.mutableBytes;
                            for (size_t i = 0; i < n; i++) {
                                ids[i] = (uint32_t)g_privacy_windows[i].windowNumber;
                            }
                            NNDeskMacLayoutChangedFn cb = g_on_layout_cb;
                            // 异步派发到交互优先级后台队列：避免阻塞 AppKit 主线程导致 SCShareableContent 与 reveal dispatch_sync 互锁。
                            dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INTERACTIVE, 0), ^{
                                cb((const uint32_t *)buf.bytes, n);
                            });
                        }
                    }];
    }
    if (!g_key_tap) {
        CGEventMask mask = ((CGEventMask)1 << kCGEventKeyDown) | ((CGEventMask)1 << kCGEventKeyUp);
        g_key_tap = CGEventTapCreate(
            kCGHIDEventTap, kCGHeadInsertEventTap, kCGEventTapOptionDefault, mask, privacy_event_tap_cb, NULL
        );
        if (g_key_tap) {
            g_key_tap_source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, g_key_tap, 0);
            if (g_key_tap_source) {
                CFRunLoopAddSource(CFRunLoopGetMain(), g_key_tap_source, kCFRunLoopCommonModes);
            }
            CGEventTapEnable(g_key_tap, true);
        }
    }
}

static void hide_all_on_main(void) {
    stop_gamma_timer_and_restore_colorsync();
    g_eaten_p = false;
    if (g_pointer_hidden) {
        CGDisplayShowCursor(CGMainDisplayID());
        g_pointer_hidden = false;
    }
    if (g_key_tap) {
        CGEventTapEnable(g_key_tap, false);
        CFMachPortInvalidate(g_key_tap);
        CFRelease(g_key_tap);
        g_key_tap = NULL;
    }
    if (g_key_tap_source) {
        CFRunLoopRemoveSource(CFRunLoopGetMain(), g_key_tap_source, kCFRunLoopCommonModes);
        CFRelease(g_key_tap_source);
        g_key_tap_source = NULL;
    }
    if (g_screen_observer) {
        [[NSNotificationCenter defaultCenter] removeObserver:g_screen_observer];
        g_screen_observer = nil;
    }
    for (NSWindow *w in g_privacy_windows) {
        [w orderOut:nil];
    }
    [g_privacy_windows removeAllObjects];
}

// 第一阶段：创建 `alphaValue = 0.0` 的 `CGShieldingWindowLevel` 遮罩窗并写出 `CGWindowID` 列表。
int32_t nndesk_mac_privacy_prepare_hidden(
    bool show_notice,
    uint32_t our_virtual_vendor,
    uint32_t *out_window_ids,
    size_t max_window_ids,
    size_t *out_count
) {
    if (!out_window_ids || !out_count || max_window_ids == 0) {
        return -1;
    }
    __block size_t written = 0;
    bool ran = run_on_appkit_main_sync(^{
        g_show_notice = show_notice;
        g_our_virtual_vendor = our_virtual_vendor;
        if (g_privacy_windows.count == 0) {
            rebuild_transparent_windows_on_main();
        } else {
            for (NSWindow *w in g_privacy_windows) {
                w.contentView = build_curtain_view(w.frame.size, g_show_notice);
            }
        }
        install_hotkey_and_screen_observer_on_main();
        size_t n = g_privacy_windows.count;
        if (n > max_window_ids) {
            n = max_window_ids;
        }
        for (size_t i = 0; i < n; i++) {
            out_window_ids[i] = (uint32_t)g_privacy_windows[i].windowNumber;
        }
        written = n;
    });
    if (!ran) {
        return -2;
    }
    *out_count = written;
    return 0;
}

// 第二阶段：确认采集器已排除上述 `CGWindowID` 后，将遮罩窗显影为 `alpha = 1.0`、隐藏本地光标并按需开启全黑 Gamma LUT。
int32_t nndesk_mac_privacy_reveal(bool hide_cursor, bool enable_black_gamma) {
    __block int32_t status = 0;
    bool ran = run_on_appkit_main_sync(^{
        if (g_privacy_windows.count == 0) {
            status = -3;
            return;
        }
        for (NSWindow *w in g_privacy_windows) {
            w.alphaValue = 1.0;
        }
        if (hide_cursor && !g_pointer_hidden) {
            if (enable_background_cursor_control() &&
                CGDisplayHideCursor(CGMainDisplayID()) == kCGErrorSuccess) {
                g_pointer_hidden = true;
            }
        } else if (!hide_cursor && g_pointer_hidden) {
            CGDisplayShowCursor(CGMainDisplayID());
            g_pointer_hidden = false;
        }

        if (enable_black_gamma) {
            uint32_t darkened = apply_zero_gamma_on_real_displays();
            g_gamma_dark = (darkened > 0);
            if (!g_gamma_timer && g_gamma_dark) {
                g_gamma_timer = dispatch_source_create(
                    DISPATCH_SOURCE_TYPE_TIMER, 0, 0, dispatch_get_main_queue()
                );
                dispatch_source_set_timer(
                    g_gamma_timer,
                    dispatch_time(DISPATCH_TIME_NOW, (int64_t)NSEC_PER_SEC),
                    NSEC_PER_SEC,
                    100 * NSEC_PER_MSEC
                );
                dispatch_source_set_event_handler(g_gamma_timer, ^{
                    if (g_gamma_dark) {
                        apply_zero_gamma_on_real_displays();
                    }
                });
                dispatch_resume(g_gamma_timer);
            }
        } else {
            stop_gamma_timer_and_restore_colorsync();
        }
    });
    return ran ? status : -2;
}

// 关闭 macOS 防窥保护幕并同步还原全黑 Gamma LUT 与系统光标。
void nndesk_mac_privacy_hide(void) {
    if (!run_on_appkit_main_sync(^{
            hide_all_on_main();
        })) {
        nndesk_mac_restore_gamma_and_cursor();
    }
}
