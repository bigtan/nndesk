//! 远程会话连接失败覆盖层的分层可读文案、排障建议分类与诊断复制文本回归测试。
//!
//! @author kongweiguang

use nndesk_ui::session::{
    build_failed_card_copy_text, build_failed_card_presentation, classify_failed_card_guidance,
};

/// 回归测试：针对 Issue #2 旧版被控端透传的裸 `D3D11CreateDevice (0x887A0004)` 双重前缀报错，
/// 前端必须自动提炼清晰中文主因、给出针对性排查建议，并将干净的技术详情下沉至次级等宽行。
#[test]
fn failed_card_presentation_refines_issue2_d3d11_unsupported_error() {
    let raw = "被控端媒体管线启动失败：媒体管线错误：D3D11CreateDevice 失败：The specified device interface or feature level is not supported on this system. (0x887A0004)";
    let model = build_failed_card_presentation(raw);

    assert!(model.summary.contains("不支持硬件桌面采集"));
    assert!(!model.summary.contains("媒体管线错误："));
    assert!(!model.summary.contains("The specified device"));

    let guidance = model.guidance.expect("必须提供针对 0x887A0004 的排查建议");
    assert!(guidance.contains("0x887A0004"));
    assert!(guidance.contains("自动降级"));

    let detail = model
        .technical_detail
        .expect("应保留精简技术详情供进阶排障");
    assert!(detail.starts_with("D3D11CreateDevice 失败"));
    assert!(!detail.contains("被控端媒体管线启动失败："));
}

/// 验证锁屏安全桌面（`0x80070005`）、无活跃显示器、UIPI 高权限与鉴权失败分类准确且文案清晰。
#[test]
fn failed_card_guidance_covers_lock_screen_headless_uipi_and_auth() {
    let lock = build_failed_card_presentation(
        "被控端媒体管线启动失败：媒体管线错误：DuplicateOutput 失败 (0x80070005)",
    );
    assert!(lock.summary.contains("拒绝访问"));
    assert!(
        lock.guidance
            .is_some_and(|g| g.contains("后台系统服务") && g.contains("0x80070005"))
    );

    assert!(
        classify_failed_card_guidance("被控端当前未检测到可用显示输出")
            .is_some_and(|g| g.contains("虚拟显示器"))
    );
    assert!(
        classify_failed_card_guidance("SendInput 被管理员高权限窗口 UIPI 拦截")
            .is_some_and(|g| g.contains("后台系统服务"))
    );
    assert!(
        classify_failed_card_guidance("鉴权失败：临时 PIN 验证码错误")
            .is_some_and(|g| g.contains("主控台重新发起连接"))
    );
}

/// 验证一键复制诊断文本包含状态、目标主机与剥离冗余前缀后的完整错误详情。
#[test]
fn failed_card_copy_text_is_structured_and_clean() {
    let copied = build_failed_card_copy_text(
        "连接失败",
        "OFFICE-PC",
        "被控端媒体管线启动失败：媒体管线错误：D3D11CreateDevice 失败 (0x887A0004)",
    );
    assert!(copied.contains("状态：连接失败"));
    assert!(copied.contains("目标主机：OFFICE-PC"));
    assert!(copied.contains("详情：D3D11CreateDevice 失败 (0x887A0004)"));
    assert!(!copied.contains("媒体管线错误："));
}
