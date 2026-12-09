//! macOS 默认音频输出静音控制（CoreAudio）与 Process Tap 运行时能力探测。
//!
//! 设计取舍：`MacHostMute` 记住连接前的原始静音态并在 `Drop` 时还原，绝不造成宿主机永久静音；
//! 非 macOS 平台编译为诚实的 `Unsupported` 占位，保证跨平台可编译与可测。
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
use std::sync::Mutex;

use nndesk_application::AppError;

use crate::error::InfraError;

/// 追踪 macOS 宿主机扬声器静音接管前的原始状态，供 `Drop` 时自动还原。
#[cfg(target_os = "macos")]
#[derive(Default)]
struct MacMuteState {
    original_muted: Option<bool>,
    active: bool,
}

/// macOS 宿主机默认输出静音控制器（含接管前原始状态记忆）。
#[derive(Default)]
pub(super) struct MacHostMute {
    #[cfg(target_os = "macos")]
    state: Mutex<MacMuteState>,
}

impl MacHostMute {
    /// 通过 CoreAudio 开关默认输出设备静音，并记录首次静音前的原始状态以便 `Drop` 自动恢复。
    pub(super) fn set_muted(&self, muted: bool) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            let mut state = self.state.lock().map_err(|_| poisoned_error())?;
            if muted && state.active {
                return Ok(());
            }
            if !muted && !state.active {
                return Ok(());
            }
            let previous = core_audio::set_default_output_muted(muted).map_err(AppError::from)?;
            if muted {
                if state.original_muted.is_none() {
                    state.original_muted = Some(previous);
                }
                state.active = true;
            } else {
                state.active = false;
                if state.original_muted == Some(false) {
                    state.original_muted = None;
                }
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = muted;
            Err(AppError::from(InfraError::Unsupported {
                feature: "host_audio_mute",
                reason: "当前非 macOS 平台，无法调用 CoreAudio 默认输出静音".to_owned(),
            }))
        }
    }

    /// 断开会话时恢复连接前的默认音频输出静音态（未接管时幂等成功）。
    pub(super) fn restore(&self) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            let original = {
                let state = self.state.lock().map_err(|_| poisoned_error())?;
                state.original_muted
            };
            let Some(original_muted) = original else {
                return Ok(());
            };
            core_audio::set_default_output_muted(original_muted).map_err(AppError::from)?;
            let mut state = self.state.lock().map_err(|_| poisoned_error())?;
            state.original_muted = None;
            state.active = false;
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(())
        }
    }
}

impl Drop for MacHostMute {
    /// 销毁时自动将默认音频输出恢复至连接前的原始静音态，防止宿主机永久静音。
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        {
            if let Ok(mut state) = self.state.lock()
                && let Some(original) = state.original_muted.take()
            {
                let _ = core_audio::set_default_output_muted(original);
                state.active = false;
            }
        }
    }
}

/// 构造静音状态锁中毒错误。
#[cfg(target_os = "macos")]
fn poisoned_error() -> AppError {
    AppError::from(InfraError::SystemControl {
        action: "host_audio_mute",
        reason: "macOS 静音状态锁已中毒".to_owned(),
    })
}

/// 检测当前运行 macOS 系统版本是否支持 CoreAudio Process Tap（macOS 14.2+）。
#[cfg(target_os = "macos")]
pub(super) fn supports_process_tap_runtime() -> bool {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: `sysctlbyname("kern.osproductversion")` 为只读系统版本查询。
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return false;
    }
    let end = buf[..len.min(buf.len())]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(len.min(buf.len()));
    let Ok(text) = std::str::from_utf8(&buf[..end]) else {
        return false;
    };
    let mut parts = text.trim().split('.');
    let major = parts.next().and_then(|s| s.parse::<u32>().ok());
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    matches!(major, Some(m) if m > 14 || (m == 14 && minor >= 2))
}

#[cfg(target_os = "macos")]
mod core_audio {
    use std::{ffi::c_void, mem::size_of, ptr};

    use crate::error::InfraError;

    const K_AUDIO_OBJECT_SYSTEM_OBJECT: u32 = 1;
    const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE: u32 = u32::from_be_bytes(*b"dOut");
    const K_AUDIO_DEVICE_PROPERTY_MUTE: u32 = u32::from_be_bytes(*b"mute");
    const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
    const K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT: u32 = u32::from_be_bytes(*b"outp");
    const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioObjectPropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectHasProperty(object_id: u32, address: *const AudioObjectPropertyAddress)
        -> u8;
        fn AudioObjectIsPropertySettable(
            object_id: u32,
            address: *const AudioObjectPropertyAddress,
            out_is_settable: *mut u8,
        ) -> i32;
        fn AudioObjectGetPropertyData(
            object_id: u32,
            address: *const AudioObjectPropertyAddress,
            qualifier_data_size: u32,
            qualifier_data: *const c_void,
            io_data_size: *mut u32,
            out_data: *mut c_void,
        ) -> i32;
        fn AudioObjectSetPropertyData(
            object_id: u32,
            address: *const AudioObjectPropertyAddress,
            qualifier_data_size: u32,
            qualifier_data: *const c_void,
            in_data_size: u32,
            in_data: *const c_void,
        ) -> i32;
    }

    /// 通过 CoreAudio 查询并设置默认输出设备的静音开关，返回变更前的原始静音状态。
    pub(super) fn set_default_output_muted(muted: bool) -> Result<bool, InfraError> {
        let device_id = default_output_device_id()?;
        let elements = [K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN, 1, 2];
        let mut applied_any = false;
        let mut previous_muted = false;
        let mut captured_previous = false;

        for element in elements {
            let addr = AudioObjectPropertyAddress {
                selector: K_AUDIO_DEVICE_PROPERTY_MUTE,
                scope: K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT,
                element,
            };
            // SAFETY: `device_id` 为有效音频设备 ID，`addr` 指向合法属性结构。
            if unsafe { AudioObjectHasProperty(device_id, &addr) } == 0 {
                continue;
            }
            let mut settable: u8 = 0;
            // SAFETY: 检查目标静音属性是否可写。
            let settable_rc =
                unsafe { AudioObjectIsPropertySettable(device_id, &addr, &mut settable) };
            if settable_rc != 0 || settable == 0 {
                continue;
            }

            if !captured_previous {
                let mut current: u32 = 0;
                let mut size = size_of::<u32>() as u32;
                // SAFETY: 读取当前 4 字节整型静音标志。
                let get_rc = unsafe {
                    AudioObjectGetPropertyData(
                        device_id,
                        &addr,
                        0,
                        ptr::null(),
                        &mut size,
                        (&mut current as *mut u32).cast::<c_void>(),
                    )
                };
                if get_rc == 0 {
                    previous_muted = current != 0;
                    captured_previous = true;
                }
            }

            let target: u32 = u32::from(muted);
            // SAFETY: 写入 4 字节整型静音标志（0=取消静音，1=静音）。
            let set_rc = unsafe {
                AudioObjectSetPropertyData(
                    device_id,
                    &addr,
                    0,
                    ptr::null(),
                    size_of::<u32>() as u32,
                    (&target as *const u32).cast::<c_void>(),
                )
            };
            if set_rc != 0 {
                return Err(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: format!(
                        "CoreAudio 设置默认输出静音（element={element}, muted={muted}）失败（OSStatus={set_rc}）"
                    ),
                });
            }
            applied_any = true;
            // 若主通道（element 0）设置成功，直接完成，无需再逐声道重复写入。
            if element == K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN {
                break;
            }
        }

        if applied_any {
            Ok(previous_muted)
        } else {
            Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: "当前 macOS 默认音频输出设备未暴露可写的 CoreAudio 静音属性".to_owned(),
            })
        }
    }

    /// 读取 macOS 系统默认音频输出设备 `AudioDeviceID`。
    fn default_output_device_id() -> Result<u32, InfraError> {
        let addr = AudioObjectPropertyAddress {
            selector: K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE,
            scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut device_id: u32 = 0;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: 向系统根音频对象查询默认输出设备 ID。
        let rc = unsafe {
            AudioObjectGetPropertyData(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut device_id as *mut u32).cast::<c_void>(),
            )
        };
        if rc != 0 || device_id == 0 {
            return Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: format!(
                    "获取 macOS 默认音频输出设备失败（OSStatus={rc}, device_id={device_id}）"
                ),
            });
        }
        Ok(device_id)
    }
}
