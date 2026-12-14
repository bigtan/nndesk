//! Parsec VDD 与 Amyuni `usbmmidd_v2` 底层 Win32 `cfgmgr32` 设备接口枚举与 `CreateFileW + DeviceIoControl` 实现。
//!
//! @author kongweiguang

use std::{path::PathBuf, sync::Mutex, time::Duration};

#[cfg(windows)]
use crate::platform::win_idd_driver::{
    AMYUNI_USBMMIDD_GUID_U128, PARSEC_VDD_ADAPTER_GUID_U128, PARSEC_VDD_IOCTL_ADD,
    PARSEC_VDD_IOCTL_REMOVE, PARSEC_VDD_IOCTL_UPDATE,
};
use crate::platform::{
    win_idd_driver::{
        AMYUNI_IOCTL_PLUG, IddDriverTransport, VirtualDisplayDiagKind, VirtualDisplayDiagnostic,
    },
    win_idd_mtt::{
        HardwareEncodeGpuBinding, MTT_VDD_DEFAULT_XML_PATH, MttVddOpError,
        probe_primary_hardware_encode_gpu, write_mtt_vdd_settings_xml,
    },
    win_idd_mtt_pnp::{restart_mtt_vdd_pnp_device, set_mtt_vdd_pnp_enabled},
};

/// Amyuni `usbmmidd_v2` IOCTL 插拔后的驱动稳定冷却时间，避免连续调用引发驱动内部竞态。
pub const AMYUNI_IOCTL_COOLDOWN: Duration = Duration::from_millis(150);

/// 构造 Amyuni `usbmmidd_v2` IOCTL `0x00234004` 的 4 字节插拔报文：`[0x10, 0x00, 0x00, 0x00]` 为插屏，`[0x00, 0x00, 0x00, 0x00]` 为拔屏。
pub const fn encode_amyuni_plug_packet(_slot: u8, plug_in: bool) -> [u8; 4] {
    if plug_in {
        [0x10, 0x00, 0x00, 0x00]
    } else {
        [0x00, 0x00, 0x00, 0x00]
    }
}

/// 构造 Parsec VDD `VDD_IOCTL_REMOVE (0x0022a008)` 所需的 32 字节定长输入缓冲（前 2 字节为大端 `u16` 索引）。
pub fn encode_parsec_remove_buffer(driver_index: u16) -> [u8; 32] {
    let mut buf = [0u8; 32];
    let be = driver_index.to_be_bytes();
    buf[0] = be[0];
    buf[1] = be[1];
    buf
}

/// 基于真实 Win32 `cfgmgr32` 设备接口枚举、`CreateFileW` 与 `DeviceIoControl` 的生产传输实现。
///
/// Parsec VDD 驱动按打开的文件句柄绑定虚拟显示器生命周期：必须在互斥锁保护下持久持有同一 `HANDLE`，
/// 并在 `ADD` / `REMOVE` / `UPDATE` 心跳间复用，仅在剩余 Parsec 屏幕归零或传输器析构时关闭。
pub struct WindowsIddDriverTransport {
    mtt_xml_path: PathBuf,
    parsec_state: Mutex<sys_ioctl::ParsecHandleState>,
}

impl Default for WindowsIddDriverTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsIddDriverTransport {
    /// 以标准生产管道与配置路径构造 Windows IddCx 驱动传输器。
    pub fn new() -> Self {
        Self {
            mtt_xml_path: PathBuf::from(MTT_VDD_DEFAULT_XML_PATH),
            parsec_state: Mutex::new(sys_ioctl::ParsecHandleState::new()),
        }
    }
}

impl IddDriverTransport for WindowsIddDriverTransport {
    fn probe_encode_gpu(&self) -> Option<HardwareEncodeGpuBinding> {
        probe_primary_hardware_encode_gpu()
    }

    fn mtt_set_display_count(
        &self,
        count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        requested_mode: Option<(u32, u32, u16)>,
        active_modes: &[(u32, u32, u16)],
    ) -> Result<(), MttVddOpError> {
        if count == 0 {
            let xml_res = if self.mtt_xml_path.parent().is_some_and(|dir| dir.exists()) {
                write_mtt_vdd_settings_xml(&self.mtt_xml_path, 0, gpu, None, &[])
            } else {
                Ok(())
            };
            match set_mtt_vdd_pnp_enabled(false) {
                Ok(()) => Ok(()),
                Err(pnp_err) => match xml_res {
                    Err(MttVddOpError::ElevationRequired(msg))
                        if !matches!(pnp_err, MttVddOpError::ElevationRequired(_)) =>
                    {
                        Err(MttVddOpError::ElevationRequired(msg))
                    }
                    _ => Err(pnp_err),
                },
            }
        } else {
            write_mtt_vdd_settings_xml(
                &self.mtt_xml_path,
                count,
                gpu,
                requested_mode,
                active_modes,
            )?;
            restart_mtt_vdd_pnp_device()
        }
    }

    fn parsec_add_display(&self) -> Result<u16, VirtualDisplayDiagnostic> {
        let mut guard = self
            .parsec_state
            .lock()
            .map_err(|_| VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
                message: "Parsec VDD 句柄状态锁已中毒".to_owned(),
                user_action_hint: "请重启服务后重试".to_owned(),
            })?;
        let in_buf = [0u8; 32];
        let out = guard.add_display(&in_buf)?;
        u16::try_from(out).map_err(|_| VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverNotInstalled,
            message: format!("Parsec VDD 返回异常槽位索引 {out}"),
            user_action_hint: "请检查 Parsec Virtual Display Adapter 驱动状态".to_owned(),
        })
    }

    fn parsec_remove_display(&self, driver_index: u16) -> Result<(), VirtualDisplayDiagnostic> {
        let mut guard = self
            .parsec_state
            .lock()
            .map_err(|_| VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
                message: "Parsec VDD 句柄状态锁已中毒".to_owned(),
                user_action_hint: "请重启服务后重试".to_owned(),
            })?;
        let in_buf = encode_parsec_remove_buffer(driver_index);
        guard.remove_display(&in_buf)
    }

    fn parsec_ping_keepalive(&self) -> Result<(), VirtualDisplayDiagnostic> {
        let mut guard = self
            .parsec_state
            .lock()
            .map_err(|_| VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
                message: "Parsec VDD 句柄状态锁已中毒".to_owned(),
                user_action_hint: "请重启服务后重试".to_owned(),
            })?;
        let in_buf = [0u8; 32];
        guard.ping_keepalive(&in_buf)
    }

    fn parsec_close_handle(&self) {
        if let Ok(mut guard) = self.parsec_state.lock() {
            guard.close_handle();
        }
    }

    fn amyuni_set_slot(&self, slot: u8, plug_in: bool) -> Result<(), VirtualDisplayDiagnostic> {
        let packet = encode_amyuni_plug_packet(slot, plug_in);
        sys_ioctl::amyuni_ioctl(AMYUNI_IOCTL_PLUG, &packet)?;
        std::thread::sleep(AMYUNI_IOCTL_COOLDOWN);
        Ok(())
    }
}

#[cfg(windows)]
mod sys_ioctl {
    use std::{ffi::c_void, ptr};

    use windows::{
        Win32::Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_IO_PENDING, GetLastError, HANDLE,
            INVALID_HANDLE_VALUE,
        },
        core::GUID,
    };

    use super::{
        AMYUNI_USBMMIDD_GUID_U128, PARSEC_VDD_ADAPTER_GUID_U128, VirtualDisplayDiagKind,
        VirtualDisplayDiagnostic,
    };

    const GENERIC_RW: u32 = 0x8000_0000 | 0x4000_0000;
    const SHARE_RW: u32 = 0x0000_0001 | 0x0000_0002;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;

    #[repr(C)]
    struct RawOverlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: isize,
    }

    #[link(name = "cfgmgr32")]
    unsafe extern "system" {
        fn CM_Get_Device_Interface_List_SizeW(
            len: *mut u32,
            interface_class_guid: *const GUID,
            device_id: *const u16,
            flags: u32,
        ) -> u32;
        fn CM_Get_Device_Interface_ListW(
            interface_class_guid: *const GUID,
            device_id: *const u16,
            buffer: *mut u16,
            buffer_len: u32,
            flags: u32,
        ) -> u32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            file_name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attrs: *const c_void,
            creation_disposition: u32,
            flags_and_attrs: u32,
            template_file: isize,
        ) -> isize;
        fn CreateEventW(
            event_attrs: *const c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const u16,
        ) -> isize;
        fn DeviceIoControl(
            device: isize,
            io_control_code: u32,
            in_buffer: *const c_void,
            in_buffer_size: u32,
            out_buffer: *mut c_void,
            out_buffer_size: u32,
            bytes_returned: *mut u32,
            overlapped: *mut RawOverlapped,
        ) -> i32;
        fn GetOverlappedResult(
            file: isize,
            overlapped: *const RawOverlapped,
            bytes_transferred: *mut u32,
            wait: i32,
        ) -> i32;
    }

    fn first_device_interface_path(guid_u128: u128) -> Option<Vec<u16>> {
        let guid = GUID::from_u128(guid_u128);
        let mut char_len = 0u32;
        if unsafe { CM_Get_Device_Interface_List_SizeW(&mut char_len, &guid, ptr::null(), 0) } != 0
            || char_len <= 1
        {
            return None;
        }
        let mut buf = vec![0u16; char_len as usize];
        if unsafe {
            CM_Get_Device_Interface_ListW(&guid, ptr::null(), buf.as_mut_ptr(), char_len, 0)
        } != 0
            || buf[0] == 0
        {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let mut first = buf[..end].to_vec();
        first.push(0);
        Some(first)
    }

    pub(super) struct OwnedRawHandle(isize);
    // SAFETY: Win32 设备 HANDLE 仅在 `parsec_state` 互斥锁保护下串行使用并在唯一持有者析构时关闭。
    unsafe impl Send for OwnedRawHandle {}
    impl Drop for OwnedRawHandle {
        fn drop(&mut self) {
            if self.0 != 0 && self.0 != INVALID_HANDLE_VALUE.0 as isize {
                // SAFETY: RAII 配对释放有效内核句柄，杜绝早退泄漏。
                let _ = unsafe { CloseHandle(HANDLE(self.0 as *mut c_void)) };
            }
        }
    }

    #[derive(Default)]
    pub(super) struct ParsecHandleState {
        handle: Option<OwnedRawHandle>,
        active_count: usize,
    }

    impl ParsecHandleState {
        pub(super) const fn new() -> Self {
            Self {
                handle: None,
                active_count: 0,
            }
        }

        fn ensure_open(&mut self) -> Result<isize, VirtualDisplayDiagnostic> {
            if let Some(ref existing) = self.handle {
                return Ok(existing.0);
            }
            let path =
                first_device_interface_path(PARSEC_VDD_ADAPTER_GUID_U128).ok_or_else(|| {
                    VirtualDisplayDiagnostic {
                        kind: VirtualDisplayDiagKind::DriverNotInstalled,
                        message: "未检测到 Parsec VDD 在线设备接口".to_owned(),
                        user_action_hint: "请安装受支持的虚拟显示器驱动".to_owned(),
                    }
                })?;
            let raw = unsafe {
                CreateFileW(
                    path.as_ptr(),
                    GENERIC_RW,
                    SHARE_RW,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    0,
                )
            };
            if raw == INVALID_HANDLE_VALUE.0 as isize {
                let err = unsafe { GetLastError() };
                let kind = if err == ERROR_ACCESS_DENIED {
                    VirtualDisplayDiagKind::ElevationRequired
                } else {
                    VirtualDisplayDiagKind::DriverNotInstalled
                };
                return Err(VirtualDisplayDiagnostic {
                    kind,
                    message: format!("打开 Parsec VDD 接口失败（错误码 {}）", err.0),
                    user_action_hint: "请以管理员或系统服务运行".to_owned(),
                });
            }
            self.handle = Some(OwnedRawHandle(raw));
            Ok(raw)
        }

        pub(super) fn add_display(
            &mut self,
            in_buf: &[u8; 32],
        ) -> Result<u32, VirtualDisplayDiagnostic> {
            let handle = self.ensure_open()?;
            match parsec_ioctl_on_handle(handle, super::PARSEC_VDD_IOCTL_ADD, in_buf) {
                Ok(idx) => {
                    self.active_count = self.active_count.saturating_add(1);
                    Ok(idx)
                }
                Err(err) => {
                    if self.active_count == 0 {
                        self.handle = None;
                    }
                    Err(err)
                }
            }
        }

        pub(super) fn remove_display(
            &mut self,
            in_buf: &[u8; 32],
        ) -> Result<(), VirtualDisplayDiagnostic> {
            let Some(ref existing) = self.handle else {
                return Ok(());
            };
            let res = parsec_ioctl_on_handle(existing.0, super::PARSEC_VDD_IOCTL_REMOVE, in_buf);
            if res.is_ok() {
                self.active_count = self.active_count.saturating_sub(1);
                if self.active_count == 0 {
                    self.handle = None;
                }
            }
            res.map(|_| ())
        }

        pub(super) fn ping_keepalive(
            &mut self,
            in_buf: &[u8; 32],
        ) -> Result<(), VirtualDisplayDiagnostic> {
            let Some(ref existing) = self.handle else {
                return Ok(());
            };
            parsec_ioctl_on_handle(existing.0, super::PARSEC_VDD_IOCTL_UPDATE, in_buf).map(|_| ())
        }

        pub(super) fn close_handle(&mut self) {
            self.active_count = 0;
            self.handle = None;
        }
    }

    fn parsec_ioctl_on_handle(
        handle: isize,
        code: u32,
        in_buf: &[u8; 32],
    ) -> Result<u32, VirtualDisplayDiagnostic> {
        // SAFETY: `GetOverlappedResult(..., bWait=TRUE)` 规范要求必须绑定手动重置（`manual_reset = 1`）专用事件句柄。
        let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if event == 0 {
            let err = unsafe { GetLastError() };
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
                message: format!(
                    "创建 Parsec VDD Overlapped 事件句柄失败（错误码 {}）",
                    err.0
                ),
                user_action_hint: "请检查系统内核句柄配额后重试".to_owned(),
            });
        }
        let _evt_guard = OwnedRawHandle(event);

        let mut overlapped = RawOverlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: event,
        };
        let mut out_val = 0u32;
        let mut transferred = 0u32;
        let ok = unsafe {
            let mut r = DeviceIoControl(
                handle,
                code,
                in_buf.as_ptr().cast::<c_void>(),
                in_buf.len() as u32,
                (&mut out_val as *mut u32).cast::<c_void>(),
                4,
                &mut transferred,
                &mut overlapped,
            );
            if r == 0 && GetLastError() == ERROR_IO_PENDING {
                r = GetOverlappedResult(handle, &overlapped, &mut transferred, 1);
            }
            r
        };
        if ok == 0 {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
                message: format!("Parsec VDD IOCTL 0x{code:08x} 失败"),
                user_action_hint: "请检查 Parsec VDD 驱动状态".to_owned(),
            });
        }
        Ok(out_val)
    }

    pub(super) fn amyuni_ioctl(code: u32, packet: &[u8]) -> Result<(), VirtualDisplayDiagnostic> {
        let path = first_device_interface_path(AMYUNI_USBMMIDD_GUID_U128).ok_or_else(|| {
            VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverNotInstalled,
                message: "未检测到 Amyuni usbmmidd_v2 在线接口".to_owned(),
                user_action_hint: "请安装 WHQL 签名 MttVDD 虚拟显示器驱动".to_owned(),
            }
        })?;
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_RW,
                SHARE_RW,
                ptr::null(),
                OPEN_EXISTING,
                0,
                0,
            )
        };
        if handle == INVALID_HANDLE_VALUE.0 as isize {
            let err = unsafe { GetLastError() };
            let kind = if err == ERROR_ACCESS_DENIED {
                VirtualDisplayDiagKind::ElevationRequired
            } else {
                VirtualDisplayDiagKind::DriverNotInstalled
            };
            return Err(VirtualDisplayDiagnostic {
                kind,
                message: format!("打开 Amyuni usbmmidd_v2 失败（错误码 {}）", err.0),
                user_action_hint: "请以管理员或系统服务运行".to_owned(),
            });
        }
        let _dev_guard = OwnedRawHandle(handle);
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                code,
                packet.as_ptr().cast::<c_void>(),
                packet.len() as u32,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
                message: format!("Amyuni IOCTL 0x{code:08x} 失败"),
                user_action_hint: "Windows 11 24H2+ 建议改用 WHQL MttVDD 驱动".to_owned(),
            });
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod sys_ioctl {
    use super::{VirtualDisplayDiagKind, VirtualDisplayDiagnostic};

    #[derive(Default)]
    pub(super) struct ParsecHandleState;

    impl ParsecHandleState {
        pub(super) const fn new() -> Self {
            Self
        }

        pub(super) fn add_display(
            &mut self,
            _in_buf: &[u8; 32],
        ) -> Result<u32, VirtualDisplayDiagnostic> {
            Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverNotInstalled,
                message: "非 Windows 平台不支持 Parsec IOCTL".to_owned(),
                user_action_hint: String::new(),
            })
        }

        pub(super) fn remove_display(
            &mut self,
            _in_buf: &[u8; 32],
        ) -> Result<(), VirtualDisplayDiagnostic> {
            Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverNotInstalled,
                message: "非 Windows 平台不支持 Parsec IOCTL".to_owned(),
                user_action_hint: String::new(),
            })
        }

        pub(super) fn ping_keepalive(
            &mut self,
            _in_buf: &[u8; 32],
        ) -> Result<(), VirtualDisplayDiagnostic> {
            Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverNotInstalled,
                message: "非 Windows 平台不支持 Parsec IOCTL".to_owned(),
                user_action_hint: String::new(),
            })
        }

        pub(super) fn close_handle(&mut self) {}
    }

    pub(super) fn amyuni_ioctl(_code: u32, _packet: &[u8]) -> Result<(), VirtualDisplayDiagnostic> {
        Err(VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverNotInstalled,
            message: "非 Windows 平台不支持 Amyuni IOCTL".to_owned(),
            user_action_hint: String::new(),
        })
    }
}
