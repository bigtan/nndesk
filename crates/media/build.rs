//! `nndesk-media` 构建脚本：在 macOS 上编译 Objective-C ScreenCaptureKit 与 Metal 面积平均缩小桥接层并链接系统框架。
//!
//! @author kongweiguang

/// 构建入口：注册桥接源码变更追踪，仅在 macOS 目标下编译 `.m` 桥接源码并输出 Framework 链接指令。
fn main() {
    println!("cargo:rerun-if-changed=src/capture/mac_sck_bridge_common.h");
    println!("cargo:rerun-if-changed=src/capture/mac_sck_display.m");
    println!("cargo:rerun-if-changed=src/capture/mac_sck_bridge.m");
    println!("cargo:rerun-if-changed=src/capture/mac_sck_metal_scale.m");
    compile_macos_bridge_if_needed();
}

/// 在启用 `desktop` 特性且以 macOS 为目标构建时，通过 `cc` 以 ARC 模式编译 Objective-C + Metal 桥接并声明系统框架链接。
#[cfg(target_os = "macos")]
fn compile_macos_bridge_if_needed() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos")
        || std::env::var_os("CARGO_FEATURE_DESKTOP").is_none()
    {
        return;
    }
    cc::Build::new()
        .include("src/capture")
        .file("src/capture/mac_sck_display.m")
        .file("src/capture/mac_sck_bridge.m")
        .file("src/capture/mac_sck_metal_scale.m")
        .flag("-fobjc-arc")
        .compile("nndesk_mac_sck_bridge");

    for framework in [
        "AppKit",
        "ScreenCaptureKit",
        "CoreGraphics",
        "CoreMedia",
        "CoreVideo",
        "CoreFoundation",
        "Foundation",
        "Metal",
        "VideoToolbox",
        "CoreAudio",
        "AudioToolbox",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}

/// 非 macOS 宿主无需编译 Objective-C 桥接，保持 Windows / Linux 构建零副作用。
#[cfg(not(target_os = "macos"))]
fn compile_macos_bridge_if_needed() {}
