//! 主控端零积压鼠标移动最新值合并器（`MouseMoveCoalescer`）：
//! - 绝对坐标采用单槽最新值覆写（O(1) 零排队积压，100% 保留手停落点坐标，彻底消除 `mpsc(128)` 满队丢尾点缺陷）；
//! - 相对位移采用 `i32` 饱和累加并按 `i16::MIN..=i16::MAX` 分块消费，确保 500–1000Hz 高回报率甩鼠零视角丢失；
//! - 点击前显式清空待发陈旧绝对移动，根除 Plane 1 旧位移晚于 Plane 0 点击包发出导致的光标回跳竞态。
//!
//! @author kongweiguang

use std::sync::Mutex;

use tokio::sync::Notify;

/// 经最新值覆写或饱和累加分块后待发往 Plane 1 的单条鼠标移动事件。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CoalescedMouseEvent {
    /// 归一化绝对坐标移动（`0..=65535`）。
    Absolute {
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    },
    /// 锁鼠模式下的单块相对像素增量（`i16::MIN..=i16::MAX`）。
    Relative { dx: i16, dy: i16 },
}

/// 合并器受互斥锁保护的内部最新值与累加器状态。
#[derive(Debug, Default)]
struct CoalescedMouseState {
    pending_absolute: Option<(u16, u16, u16)>,
    acc_dx: i32,
    acc_dy: i32,
    closed: bool,
}

impl CoalescedMouseState {
    /// 按“最新绝对位置优先，其次按 `i16` 边界分块切分相对增量”的确定性顺序取出下一条待发事件。
    ///
    /// 设计原因与取舍：
    /// - 正常远控下绝对坐标与锁鼠相对位移互斥触发；优先弹出 `pending_absolute` 后，下一轮循环仍会无等待排空剩余 `(acc_dx, acc_dy)`；
    /// - 对超出单包 `i16` 范围的高速甩鼠增量按 `i16::MIN..=i16::MAX` 钳制分块并扣减累加器，兼顾线缆紧凑格式与零增量丢失。
    fn pop_next(&mut self) -> Option<CoalescedMouseEvent> {
        if let Some((display_id, x_norm, y_norm)) = self.pending_absolute.take() {
            return Some(CoalescedMouseEvent::Absolute {
                display_id,
                x_norm,
                y_norm,
            });
        }
        if self.acc_dx != 0 || self.acc_dy != 0 {
            let chunk_dx = self.acc_dx.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            let chunk_dy = self.acc_dy.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            self.acc_dx -= i32::from(chunk_dx);
            self.acc_dy -= i32::from(chunk_dy);
            return Some(CoalescedMouseEvent::Relative {
                dx: chunk_dx,
                dy: chunk_dy,
            });
        }
        None
    }
}

/// 线程安全、零排队积压的鼠标移动最新值合并器（`Mutex<CoalescedMouseState> + Notify`）。
pub struct MouseMoveCoalescer {
    state: Mutex<CoalescedMouseState>,
    notify: Notify,
}

impl Default for MouseMoveCoalescer {
    /// 创建初始为空且处于开启态的鼠标移动合并器。
    fn default() -> Self {
        Self::new()
    }
}

impl MouseMoveCoalescer {
    /// 构造零积压鼠标移动最新值合并器。
    ///
    /// 设计约束：内部仅持有定长 `CoalescedMouseState` 与单 `Notify`，全程零堆分配，适用于 GPUI 主线程与 `WM_INPUT` 回调高频调用。
    pub fn new() -> Self {
        Self {
            state: Mutex::new(CoalescedMouseState::default()),
            notify: Notify::new(),
        }
    }

    /// 覆写待发送的最新归一化绝对坐标并唤醒发送协程。
    ///
    /// 设计原因与取舍：用单槽覆写替代固定容量 FIFO 队列，牺牲中间过渡采样点以换取 0 排队滞后与 100% 最终落点保留。
    pub fn push_absolute(&self, display_id: u16, x_norm: u16, y_norm: u16) {
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if guard.closed {
                return;
            }
            guard.pending_absolute = Some((display_id, x_norm, y_norm));
        }
        self.notify.notify_one();
    }

    /// 将相对鼠标位移饱和累加至 `i32` 累加器并唤醒发送协程（零增量静默跳过，避免无效唤醒）。
    ///
    /// 设计原因与约束：相对视角旋转具备严格可加性，不能像绝对坐标那样丢弃中间增量，因此用 `i32::saturating_add` 聚合后由消费端按 `i16` 分块发出。
    pub fn push_relative(&self, dx: i16, dy: i16) {
        if dx == 0 && dy == 0 {
            return;
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if guard.closed {
                return;
            }
            guard.acc_dx = guard.acc_dx.saturating_add(i32::from(dx));
            guard.acc_dy = guard.acc_dy.saturating_add(i32::from(dy));
        }
        self.notify.notify_one();
    }

    /// 清空尚未发出的待发绝对坐标移动（不影响锁鼠相对位移累加器）。
    ///
    /// 设计原因：在 Plane 0 发送携带权威点击坐标的 `ReliableInputEvent::MouseButton` 前调用，
    /// 彻底杜绝陈旧的 Plane 1 移动包晚于点击发出而把远端光标拉回点击前旧位置。
    pub fn clear_pending_absolute(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending_absolute = None;
    }

    /// 清空尚未发出的相对位移累加器（用于退出锁鼠模式切回绝对坐标前，防止残留相对增量拉偏光标）。
    pub fn clear_pending_relative(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.acc_dx = 0;
        guard.acc_dy = 0;
    }

    /// 非阻塞同步弹出下一条合并后的鼠标事件（无待发事件时返回 `None`，供消费循环与确定性单测直接调用）。
    pub fn try_pop(&self) -> Option<CoalescedMouseEvent> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.pop_next()
    }

    /// 异步等待并取出下一条合并后的鼠标事件；调用 `close()` 清空积存状态后立即返回 `None`。
    ///
    /// 并发约束：在加锁检查状态前先调用 `notified.as_mut().enable()` 登记等待位，彻底消除 `close()` `notify_waiters()` 漏唤醒竞态。
    pub async fn recv(&self) -> Option<CoalescedMouseEvent> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(event) = guard.pop_next() {
                    return Some(event);
                }
                if guard.closed {
                    return None;
                }
            }

            notified.await;
        }
    }

    /// 关闭合并器并唤醒后台发送任务优雅退出（`DesktopSessionBridge::drop` 时调用，防止后台协程泄漏）。
    pub fn close(&self) {
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.closed = true;
            guard.pending_absolute = None;
            guard.acc_dx = 0;
            guard.acc_dy = 0;
        }
        self.notify.notify_waiters();
    }
}
