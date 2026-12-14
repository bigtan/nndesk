//! 被控端单会话多屏流订阅管理与显示器拓扑重编号对账。
//!
//! 设计目的：彻底移除旧版按会话持有的虚拟显示器槽位与句柄所有权，仅维护该会话订阅的
//! `(display_id -> StreamProfile)` 映射，并在宿主机显示器拓扑重编号或下线时保持一致性。
//!
//! @author kongweiguang

use std::collections::BTreeMap;

use nndesk_domain::StreamProfile;
use nndesk_protocol::DisplayDescriptor;

use crate::error::AppError;

/// 拓扑更新对账结果：记录虚拟屏 ID 迁移映射与已确认下线的旧 ID。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct TopologyReconcileOutcome {
    pub remapped: Vec<(u16, u16)>,
    pub removed_ids: Vec<u16>,
}

/// 单条入站远控会话持有的多屏视频流订阅集合（不拥有宿主机虚拟显示器生命周期）。
#[derive(Clone, Debug, Default)]
pub struct SessionDisplaySubscriptions {
    subscribed_displays: BTreeMap<u16, StreamProfile>,
}

impl SessionDisplaySubscriptions {
    /// 创建初始会话订阅状态，默认将协商主屏登记入订阅表。
    pub fn with_primary_subscription(display_id: u16, profile: StreamProfile) -> Self {
        let mut subscribed_displays = BTreeMap::new();
        subscribed_displays.insert(display_id, profile);
        Self {
            subscribed_displays,
        }
    }

    /// 返回当前单会话内所有已订阅的 `(display_id -> StreamProfile)` 映射快照。
    pub fn subscribed_displays(&self) -> &BTreeMap<u16, StreamProfile> {
        &self.subscribed_displays
    }

    /// 登记或更新单个显示器的分窗视频流订阅。
    pub fn subscribe_display(
        &mut self,
        display_id: u16,
        profile: StreamProfile,
    ) -> Result<(), AppError> {
        profile.validate()?;
        self.subscribed_displays.insert(display_id, profile);
        Ok(())
    }

    /// 退订指定副屏视频流（关闭独立副屏窗口时调用，不影响主会话或其他已订阅屏幕）。
    pub fn unsubscribe_display(&mut self, display_id: u16) -> bool {
        self.subscribed_displays.remove(&display_id).is_some()
    }

    /// 在驱动临时编号重绑至真实 OS/DXGI 编号时，将既有分窗订阅迁移到新编号。
    pub(crate) fn rebind_display_id(&mut self, old_display_id: u16, new_display_id: u16) -> bool {
        if old_display_id == new_display_id {
            return false;
        }
        let Some(profile) = self.subscribed_displays.remove(&old_display_id) else {
            return false;
        };
        self.subscribed_displays
            .entry(new_display_id)
            .or_insert(profile);
        true
    }

    /// 对比前后两帧宿主机显示器拓扑快照，按稳定设备名迁移重编号虚拟屏订阅并清理已确认下线的旧 ID。
    ///
    /// 设计取舍：仅依据此前已出现在 `prev_displays` 中的虚拟屏进行下线判定，
    /// 避免刚创建但尚未出现在 DXGI 枚举中的新虚拟屏订阅被提前误删。
    pub(crate) fn reconcile_with_topology(
        &mut self,
        prev_displays: &[DisplayDescriptor],
        next_displays: &[DisplayDescriptor],
    ) -> TopologyReconcileOutcome {
        let mut remapped = Vec::new();
        let mut removed_ids = Vec::new();

        for prev in prev_displays.iter().filter(|d| d.is_virtual) {
            if let Some(next) = next_displays
                .iter()
                .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(&prev.name))
            {
                if next.id != prev.id {
                    remapped.push((prev.id, next.id));
                }
            } else {
                removed_ids.push(prev.id);
            }
        }

        for old_id in &removed_ids {
            self.subscribed_displays.remove(old_id);
        }

        if !remapped.is_empty() {
            self.apply_remaps(&remapped);
        }

        TopologyReconcileOutcome {
            remapped,
            removed_ids,
        }
    }

    /// 将给定的 `(old_id, new_id)` 重映射批量应用到当前会话的订阅表。
    pub(crate) fn apply_remaps(&mut self, remapped: &[(u16, u16)]) {
        if remapped.is_empty() {
            return;
        }
        let mut migrated = Vec::with_capacity(remapped.len());
        for &(old_id, new_id) in remapped {
            if old_id != new_id
                && let Some(profile) = self.subscribed_displays.remove(&old_id)
            {
                migrated.push((new_id, profile));
            }
        }
        for (new_id, profile) in migrated {
            self.subscribed_displays.entry(new_id).or_insert(profile);
        }
    }
}
