//! 宿主机权威虚拟显示器协调器（`SystemVirtualDisplayPort` / `VirtualDisplayReconciler`）：
//! 统一协调常驻（`Resident`）、会话临时（`SessionEphemeral`）、隐私遮蔽（`PrivacyOverlay`）与外部（`External`）生命周期。
//!
//! @author kongweiguang

#[path = "virtual_display_ops.rs"]
mod ops;
#[path = "virtual_display_reconcile.rs"]
pub(crate) mod reconcile;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use nndesk_application::{
    AppError, DisplayDescriptor,
    ports::media::{
        VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec, VirtualDisplayTarget,
    },
};
use nndesk_domain::{
    ResidentDisplayConfig, VirtualDisplayControlModel, VirtualDisplayLifetime, VirtualDisplayMode,
};

use crate::{
    error::InfraError,
    platform::{
        state_watchdog::{
            recover_lingering_global_state_on_startup,
            recover_lingering_global_state_with_custom_healer,
        },
        virtual_display::{
            DisplayTopologySnapshot, VirtualDisplayDriverBackend, VirtualDisplayProbeReport,
        },
        virtual_display_state::*,
        virtual_display_topology::validate_virtual_display_spec,
        win_idd_driver::*,
        win_privacy_curtain::{acquire_privacy_takeover_on_port, release_privacy_takeover_on_port},
    },
};

/// 最后一个认证会话断开后，无头自动主虚拟屏保留等待断线重连的宽限期（15 秒）。
pub const HEADLESS_RECLAIM_GRACE: Duration = Duration::from_secs(15);

/// 宿主机权威虚拟显示器协调器兼容别名。
pub type VirtualDisplayReconciler = SystemVirtualDisplayPort;

/// 实现 `VirtualDisplayPort` 的宿主机权威虚拟显示器协调器（串行化账本对账 + 生命周期隔离）。
#[derive(Clone)]
pub struct SystemVirtualDisplayPort {
    backend: Arc<dyn VirtualDisplayDriverBackend>,
    runtime: Arc<Mutex<ReconcilerRuntime>>,
    reconcile_lock: Arc<Mutex<()>>,
    pub(crate) ledger_path: Option<PathBuf>,
    pub(crate) legacy_v1_path: Option<PathBuf>,
    pub(crate) uses_os_backend: bool,
}

impl Default for SystemVirtualDisplayPort {
    /// 构造默认生产虚拟显示器协调器。
    fn default() -> Self {
        Self::new()
    }
}

impl SystemVirtualDisplayPort {
    /// 构造绑定当前平台生产驱动后端的虚拟显示器协调器。
    pub fn new() -> Self {
        Self {
            backend: Self::default_platform_backend(),
            runtime: Arc::new(Mutex::new(ReconcilerRuntime::default())),
            reconcile_lock: Arc::default(),
            ledger_path: None,
            legacy_v1_path: None,
            uses_os_backend: true,
        }
    }

    /// 绑定指定持久化状态/账本文件路径（兼容传入 v1 `virtual_display_state.json` 并自动升级到 `virtual_display_ledger.json`）。
    pub fn with_state_file(state_path: PathBuf) -> Self {
        let (ledger_path, legacy_v1_path) = reconcile::resolve_ledger_paths(state_path);
        Self {
            ledger_path: Some(ledger_path),
            legacy_v1_path,
            ..Self::new()
        }
    }

    /// 绑定 Ledger v2 持久化路径构造生产协调器。
    pub fn with_ledger_file(ledger_path: PathBuf) -> Self {
        Self::with_state_file(ledger_path)
    }

    /// 按编译目标平台选择默认虚拟屏驱动后端。
    fn default_platform_backend() -> Arc<dyn VirtualDisplayDriverBackend> {
        #[cfg(target_os = "macos")]
        return Arc::new(crate::platform::mac_virtual_display::MacVirtualDisplayBackend::new());
        #[cfg(not(target_os = "macos"))]
        Arc::new(crate::platform::virtual_display::WindowsDisplayBackend::new())
    }

    /// 注入自定义驱动后端构造无文件持久化协调器（供隔离测试使用）。
    pub fn with_backend(backend: Arc<dyn VirtualDisplayDriverBackend>) -> Self {
        Self {
            backend,
            runtime: Arc::new(Mutex::new(ReconcilerRuntime::default())),
            reconcile_lock: Arc::default(),
            ledger_path: None,
            legacy_v1_path: None,
            uses_os_backend: false,
        }
    }

    /// 注入自定义驱动后端并绑定 Ledger 持久化文件。
    pub fn with_backend_and_state_file(
        backend: Arc<dyn VirtualDisplayDriverBackend>,
        state_path: PathBuf,
    ) -> Self {
        let (ledger_path, legacy_v1_path) = reconcile::resolve_ledger_paths(state_path);
        Self {
            ledger_path: Some(ledger_path),
            legacy_v1_path,
            ..Self::with_backend(backend)
        }
    }

    /// 注入自定义驱动后端并绑定 Ledger v2 文件的语义化构造别名。
    pub fn with_backend_and_ledger_file(
        backend: Arc<dyn VirtualDisplayDriverBackend>,
        ledger_path: PathBuf,
    ) -> Self {
        Self::with_backend_and_state_file(backend, ledger_path)
    }

    /// 注入模拟操作系统真值枚举行为的自定义后端并绑定持久化文件（用于回归验证僵尸槽位清理）。
    #[doc(hidden)]
    pub fn with_os_backend_and_state_file(
        backend: Arc<dyn VirtualDisplayDriverBackend>,
        state_path: PathBuf,
    ) -> Self {
        Self {
            uses_os_backend: true,
            ..Self::with_backend_and_state_file(backend, state_path)
        }
    }

    /// 获取底层驱动后端引用供内部模块协同编排。
    pub(crate) fn backend(&self) -> &dyn VirtualDisplayDriverBackend {
        self.backend.as_ref()
    }

    /// 获取运行时状态互斥锁守卫。
    pub(crate) fn lock_runtime(&self) -> Result<MutexGuard<'_, ReconcilerRuntime>, InfraError> {
        self.runtime.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "虚拟显示器状态锁已中毒".to_owned(),
        })
    }

    /// 获取串行对账互斥锁守卫。
    pub(crate) fn lock_reconcile(&self) -> Result<MutexGuard<'_, ()>, InfraError> {
        self.reconcile_lock
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "虚拟显示器挂载锁已中毒".to_owned(),
            })
    }

    /// 兼容旧内部模块的持久化加载与迁移入口。
    pub(crate) fn merge_persisted(&self) -> Result<(), InfraError> {
        let guard = self.lock_reconcile()?;
        reconcile::ensure_ledger_loaded_locked(self, &guard)
    }

    /// 兼容旧内部模块的持久化落盘入口。
    pub(crate) fn sync_persisted(&self) -> Result<(), InfraError> {
        reconcile::persist_runtime_ledger(self)
    }

    /// 设置用户首选虚拟显示器驱动标识（`None` 或 `"auto"` 表示自动选择）。
    pub fn set_preferred_driver(&self, preferred: Option<String>) {
        self.backend.set_preferred_driver(preferred);
    }

    /// 执行只读显示适配器探测。
    pub fn probe(&self) -> Result<VirtualDisplayProbeReport, AppError> {
        Ok(probe_from_adapters(&self.backend.enumerate_adapters()?))
    }

    /// 执行只读物理拓扑快照采集。
    pub fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, AppError> {
        Ok(self.backend.capture_topology_snapshot()?)
    }

    /// 返回当前受管（非 `External`）活跃虚拟屏句柄列表。
    pub fn active_handles(&self) -> Result<Vec<VirtualDisplayHandle>, AppError> {
        Ok(self.lock_runtime()?.active_handles())
    }

    /// 返回当前账本中全部受管虚拟屏快照（含 `External`）。
    pub fn managed_displays(&self) -> Result<Vec<ManagedVirtualDisplay>, AppError> {
        Ok(self.lock_runtime()?.ledger.managed_displays.clone())
    }

    /// 返回首次激活前保存的物理拓扑基线快照。
    pub fn saved_baseline_snapshot(&self) -> Result<Option<DisplayTopologySnapshot>, AppError> {
        Ok(self.lock_runtime()?.ledger.physical_baseline.clone())
    }

    /// 查询指定虚拟屏槽位当前的所有权分类。
    pub fn slot_owner(&self, slot: u8) -> Result<Option<VirtualDisplayOwnerKind>, AppError> {
        Ok(self
            .lock_runtime()?
            .ledger
            .managed_displays
            .iter()
            .find(|d| d.lifetime != VirtualDisplayLifetime::External && d.slot == slot)
            .map(ManagedVirtualDisplay::owner_kind))
    }

    /// 查询当前无头自动主虚拟屏的并发活跃认证会话引用计数。
    pub fn headless_session_ref_count(&self) -> Result<usize, AppError> {
        Ok(self.lock_runtime()?.headless_session_refs)
    }

    /// 查询当前防窥真熄屏接管（`PrivacyTakeover`）的活跃引用计数。
    pub fn privacy_takeover_ref_count(&self) -> Result<usize, AppError> {
        Ok(self.lock_runtime()?.privacy_takeover_refs)
    }

    /// 与实时 `enumerate_adapters()` 对账：同步在线模式、裁剪已失踪虚拟屏、收编或标记既有系统虚拟屏。
    pub fn observe_and_sync(&self) -> Result<(), AppError> {
        let guard = self.lock_reconcile()?;
        reconcile::ensure_ledger_loaded_locked(self, &guard)?;
        reconcile::observe_and_sync_locked(self, &guard)?;
        Ok(())
    }

    /// 进程冷启动自检入口：恢复看门狗/隐私/DPI/窗口状态 -> 回收临时与隐私屏（保留常驻屏） -> 协调常驻屏。
    pub fn startup_self_heal(&self) -> Result<(), AppError> {
        if let Some(root) = self
            .ledger_path
            .as_deref()
            .and_then(std::path::Path::parent)
        {
            if self.uses_os_backend {
                let _ = recover_lingering_global_state_on_startup(root);
            } else {
                let mut hook = || {
                    let _ = self.reclaim_ephemeral_and_privacy();
                };
                let _ = recover_lingering_global_state_with_custom_healer(root, Some(&mut hook));
            }
            let reclaim_res = self.reclaim_ephemeral_and_privacy();
            let (dpi, _) =
                crate::platform::viewport_ledger::recover_host_display_and_viewport_on_startup(
                    root,
                    crate::platform::viewport_ledger::OwnerKind::UserWorker,
                )?;
            reclaim_res?;
            if !dpi.is_clean() {
                return Err(AppError::from(InfraError::SystemControl {
                    action: "recover_physical_display_dpi",
                    reason: dpi.failures.join("；"),
                }));
            }
            self.reconcile_resident_displays()?;
            return Ok(());
        }
        self.reclaim_ephemeral_and_privacy()?;
        self.reconcile_resident_displays()
    }

    /// 无物理屏或仅存在低分哑显示器时兜底确保 1 块高清无头虚拟主屏。
    pub fn ensure_headless_primary_display(
        &self,
        w: u32,
        h: u32,
        hz: u16,
    ) -> Result<Option<VirtualDisplayHandle>, AppError> {
        self.ensure_headless_display(w, h, hz)
    }

    /// 入站会话鉴权通过后申请或复用无头主虚拟屏（支持多控端并发引用计数）。
    pub fn acquire_headless_session(
        &self,
        w: u32,
        h: u32,
        hz: u16,
    ) -> Result<Option<VirtualDisplayHandle>, AppError> {
        let guard = self.lock_reconcile()?;
        reconcile::ensure_ledger_loaded_locked(self, &guard)?;
        {
            let mut rt = self.lock_runtime()?;
            rt.headless_generation = rt.headless_generation.wrapping_add(1);
            if let Some(hd) = rt
                .find_headless_primary()
                .map(ManagedVirtualDisplay::to_handle)
            {
                rt.headless_session_refs = rt.headless_session_refs.saturating_add(1);
                return Ok(Some(hd));
            }
        }
        let Some(handle) = ops::ensure_headless_display_locked(self, &guard, w, h, hz)? else {
            return Ok(None);
        };
        let mut rt = self.lock_runtime()?;
        rt.headless_session_refs = rt.headless_session_refs.saturating_add(1);
        rt.headless_generation = rt.headless_generation.wrapping_add(1);
        Ok(Some(handle))
    }

    /// 认证会话断开时释放一次无头主虚拟屏引用；末个会话断开时返回 `Some(reclaim_epoch)`。
    pub fn release_headless_session(&self) -> Result<Option<u64>, AppError> {
        let mut rt = self.lock_runtime()?;
        if rt.headless_session_refs == 0 {
            return Ok(None);
        }
        rt.headless_session_refs -= 1;
        let idle = rt.headless_session_refs == 0 && rt.find_headless_primary().is_some();
        Ok(idle.then(|| {
            rt.headless_generation = rt.headless_generation.wrapping_add(1);
            rt.headless_generation
        }))
    }

    /// 15s 宽限期满后二次原子核验：`active_sessions == 0` 且无重连时才精确卸载无头虚拟屏。
    pub fn reclaim_headless_if_idle(
        &self,
        epoch: u64,
        active_sessions: usize,
    ) -> Result<bool, AppError> {
        let target = {
            let rt = self.lock_runtime()?;
            (active_sessions == 0
                && rt.headless_session_refs == 0
                && rt.headless_generation == epoch)
                .then(|| {
                    rt.find_headless_primary()
                        .map(ManagedVirtualDisplay::to_handle)
                })
                .flatten()
        };
        target.map_or(Ok(false), |h| {
            self.remove_display(&VirtualDisplayTarget::from_handle(&h), false)
                .map(|()| true)
        })
    }

    /// 开启 `MonitorPowerOff` 真断信号熄屏：挂载或复用 `PrivacyOverlay` 虚拟主屏并关断物理屏。
    pub fn acquire_privacy_takeover(
        &self,
        w: u32,
        h: u32,
        hz: u16,
    ) -> Result<VirtualDisplayHandle, AppError> {
        acquire_privacy_takeover_on_port(self, w, h, hz)
    }

    /// 退出 `MonitorPowerOff` 真熄屏：点亮物理屏（保留常驻与扩展虚拟屏）并卸载 `PrivacyOverlay` 专属屏。
    pub fn release_privacy_takeover(&self) -> Result<(), AppError> {
        release_privacy_takeover_on_port(self)
    }

    /// 按槽位动态挂载虚拟屏（`HeadlessPrimary` 标记为无头临时屏，其余为 `SessionEphemeral`）。
    pub fn attach_slot(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let owner = if mode == VirtualDisplayMountMode::HeadlessPrimary {
            VirtualDisplayOwnerKind::HeadlessPrimary
        } else {
            VirtualDisplayOwnerKind::UserManual
        };
        self.attach_slot_with_owner(slot, spec, mode, owner)
    }

    /// 按显式所有权角色挂载指定槽位虚拟屏（兼容既有防窥与无头测试契约）。
    pub fn attach_slot_with_owner(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        owner: VirtualDisplayOwnerKind,
    ) -> Result<VirtualDisplayHandle, AppError> {
        validate_virtual_display_spec(spec)?;
        let guard = self.lock_reconcile()?;
        let (lifetime, headless) = match owner {
            VirtualDisplayOwnerKind::PrivacyTakeover => {
                (VirtualDisplayLifetime::PrivacyOverlay, false)
            }
            VirtualDisplayOwnerKind::HeadlessPrimary => {
                (VirtualDisplayLifetime::SessionEphemeral, true)
            }
            VirtualDisplayOwnerKind::UserManual => {
                (VirtualDisplayLifetime::SessionEphemeral, false)
            }
        };
        reconcile::attach_slot_locked(
            self,
            &guard,
            reconcile::AttachSlotTarget {
                slot,
                spec,
                mode,
                lifetime,
                headless_primary: headless,
            },
        )
    }

    /// 按槽位号单独拔除指定虚拟屏而不影响其余活跃虚拟屏。
    pub fn detach_slot(&self, slot: u8) -> Result<(), AppError> {
        let guard = self.lock_reconcile()?;
        reconcile::ensure_ledger_loaded_locked(self, &guard)?;
        let target = self
            .lock_runtime()?
            .ledger
            .managed_displays
            .iter()
            .find(|d| d.lifetime != VirtualDisplayLifetime::External && d.slot == slot)
            .map(ManagedVirtualDisplay::to_handle)
            .ok_or_else(|| AppError::NotFound(format!("未找到槽位 slot={slot}")))?;
        ops::remove_display_locked(
            self,
            &guard,
            &VirtualDisplayTarget::from_handle(&target),
            false,
        )
    }
}

impl VirtualDisplayPort for SystemVirtualDisplayPort {
    /// 返回当前生效虚拟显示器驱动的控制语义模型。
    fn control_model(&self) -> VirtualDisplayControlModel {
        self.backend.control_model()
    }

    /// 在宿主机上按指定生命周期创建虚拟显示器，并在 Ledger v2 中串行记录与落盘。
    fn create_display(
        &self,
        mut spec: VirtualDisplaySpec,
        lifetime: VirtualDisplayLifetime,
    ) -> Result<VirtualDisplayHandle, AppError> {
        validate_virtual_display_spec(spec)?;
        let guard = self.lock_reconcile()?;
        reconcile::ensure_ledger_loaded_locked(self, &guard)?;
        let _ = reconcile::observe_and_sync_locked(self, &guard);
        let slot = {
            let rt = self.lock_runtime()?;
            let free = usize::from(spec.slot) < MAX_EXTENDED_VIRTUAL_DISPLAYS
                && !rt.is_slot_occupied(spec.slot);
            if free {
                spec.slot
            } else {
                rt.next_free_slot()?
            }
        };
        let mode = if spec.make_primary || spec.mode == VirtualDisplayMode::SuperScreenExclusive {
            VirtualDisplayMountMode::SuperScreenExclusive
        } else {
            VirtualDisplayMountMode::Extended
        };
        spec.slot = slot;
        reconcile::attach_slot_locked(
            self,
            &guard,
            reconcile::AttachSlotTarget {
                slot,
                spec,
                mode,
                lifetime,
                headless_primary: false,
            },
        )
    }

    /// 按目标定位条件精确移除单块虚拟显示器；`allow_resident == false` 时拒绝移除常驻屏；
    /// 外部自建屏只要非系统唯一活跃屏亦允许手动移除。
    fn remove_display(
        &self,
        target: &VirtualDisplayTarget,
        allow_resident: bool,
    ) -> Result<(), AppError> {
        let guard = self.lock_reconcile()?;
        ops::remove_display_locked(self, &guard, target, allow_resident)
    }

    /// 无物理屏或仅存在低分哑显示器时兜底确保一块高清虚拟显示器；无需兜底时返回 `Ok(None)`。
    fn ensure_headless_display(
        &self,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<Option<VirtualDisplayHandle>, AppError> {
        let guard = self.lock_reconcile()?;
        ops::ensure_headless_display_locked(self, &guard, width, height, refresh_hz)
    }

    /// 更新宿主机常驻虚拟显示器配置并立即执行增量协调。
    fn set_resident_config(&self, config: ResidentDisplayConfig) -> Result<(), AppError> {
        config.validate()?;
        let guard = self.lock_reconcile()?;
        reconcile::ensure_ledger_loaded_locked(self, &guard)?;
        {
            let mut rt = self.lock_runtime()?;
            rt.ledger.resident_config = config;
        }
        reconcile::persist_runtime_ledger(self)?;
        ops::reconcile_resident_displays_locked(self, &guard)
    }

    /// 返回当前生效的宿主机常驻虚拟显示器配置快照。
    fn resident_config(&self) -> ResidentDisplayConfig {
        if let Ok(rt) = self.runtime.lock()
            && rt.disk_loaded
        {
            return rt.ledger.resident_config;
        }
        if let Some(ref path) = self.ledger_path
            && let Ok(Some(disk)) = load_ledger_v2(path)
        {
            return disk.resident_config;
        }
        self.runtime
            .lock()
            .map(|rt| rt.ledger.resident_config)
            .unwrap_or_default()
    }

    /// 根据当前常驻配置增量协调宿主机上的常驻虚拟显示器集合。
    fn reconcile_resident_displays(&self) -> Result<(), AppError> {
        let guard = self.lock_reconcile()?;
        ops::reconcile_resident_displays_locked(self, &guard)
    }

    /// 将当前全部会话期临时虚拟屏晋升为常驻虚拟屏，并回收任何防窥独占屏，返回晋升数量。
    fn promote_ephemeral_to_resident(&self) -> Result<usize, AppError> {
        let guard = self.lock_reconcile()?;
        ops::promote_ephemeral_to_resident_locked(self, &guard)
    }

    /// 回收全部会话期临时与隐私遮蔽虚拟显示器（保留 `Resident` 与 `External`），
    /// 若此前曾由隐私或超级屏熄灭物理屏则保留 `Resident` 还原物理拓扑基线。
    fn reclaim_ephemeral_and_privacy(&self) -> Result<(), AppError> {
        let guard = self.lock_reconcile()?;
        reconcile::reclaim_displays_locked(self, &guard, false)
    }

    /// 强制清理全部受管虚拟显示器（含 `Resident`，绝不销毁 `External` 外部自建虚拟屏）。
    fn purge_all_including_resident(&self) -> Result<(), AppError> {
        let guard = self.lock_reconcile()?;
        reconcile::reclaim_displays_locked(self, &guard, true)
    }

    /// 为系统枚举到的显示器列表补充生命周期归属与可移除标志。
    fn annotate_displays(&self, displays: &mut [DisplayDescriptor]) {
        ops::annotate_displays_snapshot(self, displays);
    }
}
