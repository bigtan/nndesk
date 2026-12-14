//! Windows `Root\MttVDD` PnP 设备节点状态探测与启停控制（`SetupAPI` + `CfgMgr32`）。
//!
//! 设计原因与约束：
//! - 已发布的官方 `MttVDD 26.12.3` 及更早版本中，`Driver.cpp::ReloadDriver(HANDLE hPipe)` 误将 Win32 管道句柄
//!   当作 `WDFOBJECT` 查询上下文导致运行期管道重载为空操作，且 `InitAdapter()` 会把 `<count>0</count>` 强制钳回 `1`；
//! - 因此运行期精确控制 MttVDD 活跃虚拟屏数（`0..=3`）必须在写入 `vdd_settings.xml` 后，通过 Windows 原生 PnP
//!   状态控制（`DICS_DISABLE` / `DICS_ENABLE`）关闭或重启 `Root\MttVDD` 设备节点；
//! - 使用系统原生 `setupapi.dll` 与 `cfgmgr32.dll` 完成非阻塞、无弹窗启停，遇权限不足时明确上抛 `ElevationRequired`，
//!   绝不吞错返回假成功。
//!
//! @author kongweiguang

use crate::platform::win_idd_mtt::MttVddOpError;

/// `Root\MttVDD` PnP 设备节点在设备管理器中的安装与启用状态。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MttVddPnpState {
    /// 未检测到非幽灵（真实连接 PnP）的 `Root\MttVDD` 显示设备节点。
    NotInstalled,
    /// 至少存在一个已安装且处于启用态的 `Root\MttVDD` 显示设备节点。
    Enabled,
    /// 仅检测到已安装但当前处于禁用态（`CM_PROB_DISABLED`）的 `Root\MttVDD` 显示设备节点。
    Disabled,
}

/// 精确判定单条 Windows 设备 `SPDRP_HARDWAREID` 是否属于 MttVDD / IddSample 驱动家族。
///
/// 匹配大小写无关且自动忽略首尾空白与嵌入 NUL。
pub fn is_mtt_vdd_hardware_id(hwid: &str) -> bool {
    let normalized = hwid.trim_matches(|ch: char| ch.is_whitespace() || ch == '\0');
    normalized.eq_ignore_ascii_case(r"root\mttvdd")
        || normalized.eq_ignore_ascii_case("mttvdd")
        || normalized.eq_ignore_ascii_case(r"root\iddsampledriver")
        || normalized.eq_ignore_ascii_case("iddsampledriver")
}

/// 只读探测当前宿主机 `GUID_DEVCLASS_DISPLAY` 中 `Root\MttVDD` PnP 设备节点的真实安装与启停状态。
#[cfg(windows)]
pub fn probe_mtt_vdd_pnp_state() -> MttVddPnpState {
    sys::probe_pnp_state()
}

/// 非 Windows 平台无 `Root\MttVDD` PnP 设备节点，始终返回 `MttVddPnpState::NotInstalled`。
#[cfg(not(windows))]
pub fn probe_mtt_vdd_pnp_state() -> MttVddPnpState {
    MttVddPnpState::NotInstalled
}

/// 启用或禁用本机所有真实存在的 `Root\MttVDD` PnP 设备节点（`DICS_ENABLE` / `DICS_DISABLE`）。
#[cfg(windows)]
pub(crate) fn set_mtt_vdd_pnp_enabled(enabled: bool) -> Result<(), MttVddOpError> {
    sys::set_pnp_enabled(enabled)
}

/// 非 Windows 平台不支持控制 `Root\MttVDD` PnP 设备节点。
#[cfg(not(windows))]
pub(crate) fn set_mtt_vdd_pnp_enabled(_enabled: bool) -> Result<(), MttVddOpError> {
    Err(MttVddOpError::PipeUnavailable(
        "当前非 Windows 平台，不支持 MttVDD PnP 设备控制".to_owned(),
    ))
}

/// 重启或唤醒 `Root\MttVDD` PnP 设备节点，使刚落盘的 `vdd_settings.xml` 屏数、GPU 绑定与分辨率表立即生效。
#[cfg(windows)]
pub(crate) fn restart_mtt_vdd_pnp_device() -> Result<(), MttVddOpError> {
    sys::restart_pnp_device()
}

/// 非 Windows 平台不支持重启 `Root\MttVDD` PnP 设备节点。
#[cfg(not(windows))]
pub(crate) fn restart_mtt_vdd_pnp_device() -> Result<(), MttVddOpError> {
    Err(MttVddOpError::PipeUnavailable(
        "当前非 Windows 平台，不支持 MttVDD PnP 设备控制".to_owned(),
    ))
}

#[cfg(windows)]
mod sys {
    use std::mem::size_of;

    use windows::{
        Win32::{
            Devices::DeviceAndDriverInstallation::{
                CM_DEVNODE_STATUS_FLAGS, CM_Get_DevNode_Status, CM_PROB, CM_PROB_DISABLED,
                CR_SUCCESS, DICS_DISABLE, DICS_ENABLE, DICS_FLAG_GLOBAL, DIF_PROPERTYCHANGE,
                HDEVINFO, SETUP_DI_GET_CLASS_DEVS_FLAGS, SP_CLASSINSTALL_HEADER, SP_DEVINFO_DATA,
                SP_PROPCHANGE_PARAMS, SPDRP_HARDWAREID, SetupDiCallClassInstaller,
                SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
                SetupDiGetDeviceRegistryPropertyW, SetupDiSetClassInstallParamsW,
            },
            Foundation::{
                CloseHandle, ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, GetLastError, HANDLE,
            },
            System::Threading::{CreateEventW, WaitForSingleObject},
        },
        core::{GUID, HRESULT, PCWSTR},
    };

    use super::{MttVddOpError, MttVddPnpState, is_mtt_vdd_hardware_id};

    /// Windows Display 设备类 GUID：`{4D36E968-E325-11CE-BFC1-08002BE10318}`。
    const GUID_DEVCLASS_DISPLAY: GUID = GUID::from_u128(0x4d36_e968_e325_11ce_bfc1_0800_2be1_0318);
    /// 停用后有界等待 `CM_Get_DevNode_Status` 落稳的步长与上限。
    const DISABLE_POLL_STEP_MS: u32 = 50;
    const DISABLE_POLL_MAX_STEPS: usize = 20;
    const ENABLE_RETRY_DELAY_MS: u32 = 200;

    struct OwnedDevInfoSet(HDEVINFO);
    impl Drop for OwnedDevInfoSet {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: 配对释放 `SetupDiGetClassDevsW` 返回的设备信息集句柄。
                let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
            }
        }
    }

    struct OwnedKernelEvent(HANDLE);
    impl Drop for OwnedKernelEvent {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: 配对关闭临时内核等待事件句柄。
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    /// 检查给定设备节点 `SPDRP_HARDWAREID` 多字符串列表中是否命中 `Root\MttVDD`。
    fn devnode_matches_mtt_vdd(dev_info: HDEVINFO, dev_data: &SP_DEVINFO_DATA) -> bool {
        let mut required_bytes = 0u32;
        // SAFETY: 首次只读查询 `SPDRP_HARDWAREID` 缓冲字节长度。
        let _ = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                dev_info,
                dev_data,
                SPDRP_HARDWAREID,
                None,
                None,
                Some(&mut required_bytes),
            )
        };
        if required_bytes < 2 {
            let err = unsafe { GetLastError() };
            if err != ERROR_INSUFFICIENT_BUFFER || required_bytes < 2 {
                return false;
            }
        }

        let mut buf = vec![0u8; required_bytes as usize];
        // SAFETY: `buf` 长度严格匹配上一步查询的 `required_bytes`。
        if unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                dev_info,
                dev_data,
                SPDRP_HARDWAREID,
                None,
                Some(&mut buf),
                Some(&mut required_bytes),
            )
        }
        .is_err()
        {
            return false;
        }

        let units: Vec<u16> = buf
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        units
            .split(|&ch| ch == 0)
            .filter(|slice| !slice.is_empty())
            .any(|slice| is_mtt_vdd_hardware_id(&String::from_utf16_lossy(slice)))
    }

    /// 枚举当前系统中所有真实挂载在 PnP 树上的 `Root\MttVDD` 设备节点（过滤幽灵离线节点）。
    fn enumerate_live_mtt_devnodes()
    -> Result<(OwnedDevInfoSet, Vec<(SP_DEVINFO_DATA, CM_PROB)>), String> {
        // SAFETY: 只读枚举本机 Display 类全部设备节点（包含禁用态，后续由 `CM_Get_DevNode_Status` 剔除幽灵节点）。
        let raw_set = unsafe {
            SetupDiGetClassDevsW(
                Some(&GUID_DEVCLASS_DISPLAY),
                PCWSTR::null(),
                None,
                SETUP_DI_GET_CLASS_DEVS_FLAGS(0),
            )
        }
        .map_err(|err| format!("枚举 Display 类 PnP 设备失败：{err}"))?;
        let dev_info = OwnedDevInfoSet(raw_set);

        let mut matched = Vec::new();
        let mut index = 0u32;
        loop {
            let mut dev_data = SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            // SAFETY: 按索引顺序枚举设备信息集直至结束。
            if unsafe { SetupDiEnumDeviceInfo(dev_info.0, index, &mut dev_data) }.is_err() {
                break;
            }
            index = index.saturating_add(1);
            if !devnode_matches_mtt_vdd(dev_info.0, &dev_data) {
                continue;
            }
            let mut status = CM_DEVNODE_STATUS_FLAGS::default();
            let mut problem = CM_PROB::default();
            // SAFETY: `DevInst` 为 `SetupDiEnumDeviceInfo` 返回的有效 PnP 设备实例句柄。
            let cr =
                unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, dev_data.DevInst, 0) };
            if cr != CR_SUCCESS {
                continue;
            }
            matched.push((dev_data, problem));
        }
        Ok((dev_info, matched))
    }

    pub(super) fn probe_pnp_state() -> MttVddPnpState {
        let Ok((_dev_info, nodes)) = enumerate_live_mtt_devnodes() else {
            return MttVddPnpState::NotInstalled;
        };
        if nodes.is_empty() {
            return MttVddPnpState::NotInstalled;
        }
        if nodes
            .iter()
            .any(|&(_, problem)| problem != CM_PROB_DISABLED)
        {
            MttVddPnpState::Enabled
        } else {
            MttVddPnpState::Disabled
        }
    }

    fn is_access_denied_win32(err: &windows::core::Error) -> bool {
        err.code() == HRESULT::from_win32(ERROR_ACCESS_DENIED.0)
            || unsafe { GetLastError() } == ERROR_ACCESS_DENIED
    }

    pub(super) fn set_pnp_enabled(enabled: bool) -> Result<(), MttVddOpError> {
        let (dev_info, mut nodes) =
            enumerate_live_mtt_devnodes().map_err(MttVddOpError::PipeUnavailable)?;
        if nodes.is_empty() {
            return Err(MttVddOpError::PipeUnavailable(
                "未检测到已安装的 MttVDD PnP 显示设备节点（Root\\MttVDD）".to_owned(),
            ));
        }

        let state_change = if enabled { DICS_ENABLE } else { DICS_DISABLE };
        let action_label = if enabled { "启用" } else { "停用" };

        for (dev_data, problem) in &mut nodes {
            if enabled && *problem != CM_PROB_DISABLED {
                continue;
            }
            if !enabled && *problem == CM_PROB_DISABLED {
                continue;
            }
            let params = SP_PROPCHANGE_PARAMS {
                ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                    cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                    InstallFunction: DIF_PROPERTYCHANGE,
                },
                StateChange: state_change,
                Scope: DICS_FLAG_GLOBAL,
                HwProfile: 0,
            };
            // SAFETY: `params.ClassInstallHeader` 位于结构体首部且尺寸按 `SP_PROPCHANGE_PARAMS` 精确声明。
            unsafe {
                SetupDiSetClassInstallParamsW(
                    dev_info.0,
                    Some(dev_data),
                    Some(&params.ClassInstallHeader),
                    size_of::<SP_PROPCHANGE_PARAMS>() as u32,
                )
            }
            .map_err(|err| {
                if is_access_denied_win32(&err) {
                    MttVddOpError::ElevationRequired(
                        "动态启停 MttVDD 虚拟显示器需要管理员权限或 NNDesk 后台系统服务（LocalSystem）".to_owned(),
                    )
                } else {
                    MttVddOpError::IoFailure(format!(
                        "配置 MttVDD PnP {action_label}参数失败：{err}"
                    ))
                }
            })?;

            // SAFETY: 已在 `dev_info` 上设置 `DIF_PROPERTYCHANGE` 安装参数并执行状态变更。
            unsafe { SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, dev_info.0, Some(dev_data)) }
                .map_err(|err| {
                    if is_access_denied_win32(&err) {
                        MttVddOpError::ElevationRequired(
                            "动态启停 MttVDD 虚拟显示器需要管理员权限或 NNDesk 后台系统服务（LocalSystem）".to_owned(),
                        )
                    } else {
                        MttVddOpError::IoFailure(format!(
                            "执行 MttVDD PnP {action_label}失败：{err}"
                        ))
                    }
                })?;
        }
        Ok(())
    }

    pub(super) fn restart_pnp_device() -> Result<(), MttVddOpError> {
        match probe_pnp_state() {
            MttVddPnpState::NotInstalled => Err(MttVddOpError::PipeUnavailable(
                "未检测到已安装的 MttVDD PnP 显示设备节点（Root\\MttVDD）".to_owned(),
            )),
            MttVddPnpState::Disabled => set_pnp_enabled(true),
            MttVddPnpState::Enabled => {
                set_pnp_enabled(false)?;
                // SAFETY: 创建永不触发的手动重置内核事件，用于有界轮询 PnP 停用落稳并释放 CPU 时间片。
                let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()).ok() }
                    .map(OwnedKernelEvent);
                let wait_ms = |ms: u32| {
                    if let Some(ref ev) = event {
                        // SAFETY: 有效内核事件句柄且等待上限已严格有界。
                        let _ = unsafe { WaitForSingleObject(ev.0, ms) };
                    }
                };
                for _ in 0..DISABLE_POLL_MAX_STEPS {
                    if probe_pnp_state() == MttVddPnpState::Disabled {
                        break;
                    }
                    wait_ms(DISABLE_POLL_STEP_MS);
                }
                match set_pnp_enabled(true) {
                    Ok(()) => Ok(()),
                    Err(MttVddOpError::ElevationRequired(msg)) => {
                        Err(MttVddOpError::ElevationRequired(msg))
                    }
                    Err(_) => {
                        wait_ms(ENABLE_RETRY_DELAY_MS);
                        set_pnp_enabled(true)
                    }
                }
            }
        }
    }
}
