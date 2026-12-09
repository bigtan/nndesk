//! 远程会话画布 `Ctrl+V` / `Cmd+V` 粘贴快捷键判定与窗口边缘 Drag-Out 触发几何纯函数。
//!
//! 设计原因：
//! 1. 用户在本机复制后立即切回远控画布按下 `Ctrl+V` / `Cmd+V` 时，350ms 后台剪贴板轮询可能尚未触发；
//!    由 `is_remote_paste_keystroke` 精准识别发往远端的粘贴组合键，先执行 `<= 80ms` 微超时抢同步再入队按键，
//!    利用 Plane 0 严格 FIFO 保序确保远端粘贴到的恒为最新剪贴板内容；
//! 2. 被控端下发 `RemoteFilesOffered` 后，当用户在画布内按住左键拖向窗口四周边缘带（`EDGE_DRAG_OUT_BAND_PX`）时，
//!    由 `should_trigger_edge_drag_out` 判定触发宿主机原生 `DoDragDrop` / File Promise 流式拖出。
//!
//! @author kongweiguang

use gpui_kit::Keystroke;
use nndesk_application::{MacKeyMapping, MacModifierTarget};
use nndesk_domain::DeviceOs;

/// 触发跨机虚拟文件原生 Drag-Out 的画布边缘感应带宽（逻辑像素）。
pub const EDGE_DRAG_OUT_BAND_PX: f32 = 8.0;

/// 触发边缘 Drag-Out 前要求的最小拖拽位移（逻辑像素），防止用户在画布边缘普通单击被误判为拖出文件。
pub const MIN_DRAG_OUT_TRAVEL_PX: f32 = 18.0;

/// 判断当前按下的按键在经过跨平台修饰键映射后是否等价于远端系统的「粘贴」（Windows/Linux `Ctrl+V`，macOS `Cmd+V`）。
pub fn is_remote_paste_keystroke(
    keystroke: &Keystroke,
    remote_os: Option<DeviceOs>,
    local_os: DeviceOs,
    mac_mapping: MacKeyMapping,
) -> bool {
    if !keystroke.key.eq_ignore_ascii_case("v") {
        return false;
    }
    let mods = &keystroke.modifiers;
    if mods.alt || mods.shift || mods.function {
        return false;
    }
    match remote_os.unwrap_or(DeviceOs::Windows) {
        DeviceOs::MacOs => {
            if local_os == DeviceOs::MacOs {
                mods.platform && !mods.control
            } else {
                let win_maps_to_cmd =
                    mods.platform && mac_mapping.win_key == MacModifierTarget::Command;
                let ctrl_maps_to_cmd =
                    mods.control && mac_mapping.ctrl_key == MacModifierTarget::Command;
                (win_maps_to_cmd || ctrl_maps_to_cmd) && !(mods.platform && mods.control)
            }
        }
        DeviceOs::Windows | DeviceOs::Linux | DeviceOs::Unknown => {
            if local_os == DeviceOs::MacOs {
                (mods.control && !mods.platform)
                    || (mods.platform
                        && !mods.control
                        && mac_mapping.win_key == MacModifierTarget::Control)
            } else {
                mods.control && !mods.platform
            }
        }
    }
}

/// 边缘 Drag-Out 触发判定输入（纯几何与状态值，零平台依赖）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EdgeDragOutCheck {
    /// 当前是否持有被控端 `RemoteFilesOffered` 供给文件。
    pub has_offered_files: bool,
    /// 鼠标左键是否正处于按下拖拽中（且未处于相对锁鼠游戏模式）。
    pub left_button_dragging: bool,
    /// 本次按下期间是否已触发过一次 Drag-Out（单次拖拽防重复重入）。
    pub already_triggered_this_drag: bool,
    /// 左键按下起点在画布内的局部坐标 `(x, y)`。
    pub drag_origin: (f32, f32),
    /// 当前指针在画布内的局部坐标 `(x, y)`。
    pub current_pos: (f32, f32),
    /// 画布宽高 `(width, height)`。
    pub canvas_size: (f32, f32),
}

/// 判定指针移动是否应触发原生跨机虚拟文件 Drag-Out：
/// 必须满足存在远端文件供给、左键正从画布内部拖出（总位移 `>= 18px`）且当前坐标进入画布四周 `<= 8px` 边缘带。
pub fn should_trigger_edge_drag_out(check: EdgeDragOutCheck) -> bool {
    if !check.has_offered_files || !check.left_button_dragging || check.already_triggered_this_drag
    {
        return false;
    }
    let (w, h) = check.canvas_size;
    if w <= EDGE_DRAG_OUT_BAND_PX * 3.0 || h <= EDGE_DRAG_OUT_BAND_PX * 3.0 {
        return false;
    }
    let (ox, oy) = check.drag_origin;
    let origin_in_interior = ox > EDGE_DRAG_OUT_BAND_PX
        && ox < (w - EDGE_DRAG_OUT_BAND_PX)
        && oy > EDGE_DRAG_OUT_BAND_PX
        && oy < (h - EDGE_DRAG_OUT_BAND_PX);
    if !origin_in_interior {
        return false;
    }
    let (cx, cy) = check.current_pos;
    let dx = cx - ox;
    let dy = cy - oy;
    let travel_sq = dx * dx + dy * dy;
    if travel_sq < MIN_DRAG_OUT_TRAVEL_PX * MIN_DRAG_OUT_TRAVEL_PX {
        return false;
    }
    cx <= EDGE_DRAG_OUT_BAND_PX
        || cy <= EDGE_DRAG_OUT_BAND_PX
        || cx >= (w - EDGE_DRAG_OUT_BAND_PX)
        || cy >= (h - EDGE_DRAG_OUT_BAND_PX)
}
