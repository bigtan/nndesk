//! UI 层与应用层解耦桥接契约：定义控制台与远程桌面会话窗所需的纯同步/无运行时业务端口。
//!
//! 本模块严禁引入 `tokio`、`iroh`、`rusqlite` 或平台系统依赖；桌面端组合根（`nndesk-desktop`）
//! 通过实现 `UiAppBridge` 与 `SessionCommandBridge` 注入真实服务，UI 自身始终面向契约渲染。
//!
//! @author kongweiguang

use nndesk_application::{
    IdrReason, ReliableInputEvent, RemotePowerAction,
    ports::{media::VirtualDisplaySpec, storage::AppSettings, transport::DiscoveredLanPeer},
};
use nndesk_domain::{
    AccessMode, Device, DeviceId, EndpointIdentity, QuickLaunchPreset, StreamProfile, TransferId,
    TransferTask, TransportPathKind,
};

#[path = "bridge_memory.rs"]
mod memory;

pub use memory::InMemoryUiBridge;

/// 发起远程桌面连接时的目标描述（支持已保存设备、mDNS 局域网节点或协助票据/EndpointId）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionLaunchRequest {
    pub device_id: Option<DeviceId>,
    pub target_input: String,
    pub credential: Option<String>,
    pub access_mode: AccessMode,
    pub profile: StreamProfile,
    pub preferred_display_id: Option<u16>,
}

/// 顶栏本机 P2P 节点可达态摘要，严格如实反映底层节点状态，禁止伪造就绪态。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalNodeStatus {
    pub ready: bool,
    pub path_summary: String,
    pub detail_tooltip: String,
    pub endpoint_id: EndpointIdentity,
}

impl LocalNodeStatus {
    /// 构造默认 P2P 就绪摘要，便于组合根按实际 Iroh 节点状态填充或覆盖。
    pub fn ready_direct(endpoint_id: EndpointIdentity) -> Self {
        Self {
            ready: true,
            path_summary: "P2P 就绪 · 直连优先".to_owned(),
            detail_tooltip: format!(
                "点击复制本机 EndpointId：{}（优先 UDP 直连，失败回退加密中继）",
                endpoint_id.as_str()
            ),
            endpoint_id,
        }
    }
}

/// 文件传输展示快照，附带实时吞吐率与传输路径标签，避免 UI 伪造速率。
#[derive(Clone, Debug, PartialEq)]
pub struct TransferProgressItem {
    pub task: TransferTask,
    pub throughput_bytes_per_sec: u64,
    pub path_kind: TransportPathKind,
}

/// 主控制台窗口业务动作桥接接口，由组合根注入真实 `application` 服务实现。
pub trait UiAppBridge: Send + Sync {
    /// 返回本机节点状态胶囊数据与 `EndpointIdentity`。
    fn local_node_status(&self) -> LocalNodeStatus;

    /// 返回本机可分享的完整协助票据（`nnd1:...`）。
    fn local_share_ticket(&self) -> String;

    /// 返回当前生效的 6 位临时访问 PIN。
    fn local_temporary_pin(&self) -> String;

    /// 手动刷新 6 位临时访问 PIN 并返回最新值。
    fn refresh_temporary_pin(&self) -> Result<String, String>;

    /// 将指定文本复制到系统剪贴板（由基础设施层适配器执行）。
    fn copy_to_clipboard(&self, text: &str) -> Result<(), String>;

    /// 读取设备簿全部已配对设备快照。
    fn devices(&self) -> Vec<Device>;

    /// 读取局域网 mDNS 自动发现的同网段节点列表。
    fn discovered_lan_peers(&self) -> Vec<DiscoveredLanPeer>;

    /// 读取当前文件传输任务列表及其实时吞吐快照。
    fn transfers(&self) -> Vec<TransferProgressItem>;

    /// 读取当前持久化设置模型。
    fn settings(&self) -> AppSettings;

    /// 按乐观 `expected_revision` 门禁保存设置；冲突或 I/O 失败必须返回可读中文原因。
    fn save_settings(
        &self,
        draft: AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, String>;

    /// 启动独立远程桌面会话窗口。
    fn open_session(&self, request: SessionLaunchRequest) -> Result<(), String>;

    /// 向离线设备发送 Wake-on-LAN 局域网唤醒魔术包。
    fn wake_device(&self, device_id: DeviceId) -> Result<(), String>;

    /// 重命名指定设备并返回更新后的设备聚合。
    fn rename_device(&self, device_id: DeviceId, new_name: String) -> Result<Device, String>;

    /// 切换设备收藏状态并返回更新后的设备聚合。
    fn toggle_favorite(&self, device_id: DeviceId) -> Result<Device, String>;

    /// 从设备簿移除指定设备。
    fn remove_device(&self, device_id: DeviceId) -> Result<(), String>;

    /// 新增或更新指定设备的快速启动预设。
    fn upsert_preset(
        &self,
        device_id: DeviceId,
        preset: QuickLaunchPreset,
    ) -> Result<Device, String>;

    /// 向远端设备下发电源或锁屏指令。
    fn send_power_action(
        &self,
        device_id: DeviceId,
        action: RemotePowerAction,
    ) -> Result<(), String>;

    /// 打开指定设备的独立 QUIC 远端终端通道。
    fn open_terminal(&self, device_id: DeviceId) -> Result<(), String>;

    /// 打开指定设备的端口映射管理面板或激活规则。
    fn open_port_forward(&self, device_id: DeviceId) -> Result<(), String>;

    /// 触发向目标设备上传本地文件（传入空列表时可由组合根弹出系统文件选择器）。
    fn start_file_upload(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
    ) -> Result<Vec<TransferProgressItem>, String>;

    /// 取消进行中的文件传输任务。
    fn cancel_transfer(&self, transfer_id: TransferId) -> Result<(), String>;

    /// 暂停进行中的文件传输任务（默认返回不支持说明，避免组合根未接线时伪造成功态）。
    fn pause_transfer(&self, _transfer_id: TransferId) -> Result<(), String> {
        Err("当前传输通道暂不支持中途暂停，可先取消后重试".to_owned())
    }

    /// 恢复已暂停的文件传输任务（默认返回不支持说明）。
    fn resume_transfer(&self, _transfer_id: TransferId) -> Result<(), String> {
        Err("当前传输通道暂不支持恢复暂停任务".to_owned())
    }

    /// 重试已失败或已取消的文件传输任务。
    fn retry_transfer(&self, transfer_id: TransferId) -> Result<TransferProgressItem, String>;
}

/// 独立远程桌面会话窗口的命令桥接接口，面向 `ViewerSessionOrchestrator` 与媒体管线解耦。
pub trait SessionCommandBridge: Send + Sync {
    /// 通过 Plane 0 可靠流发送按键、鼠标点击、滚轮、Unicode 文本或修饰键释放。
    fn send_reliable_input(&self, event: ReliableInputEvent) -> Result<(), String>;

    /// 通过 Plane 1 Datagram 发送桌面模式绝对归一化鼠标移动。
    fn send_mouse_move(&self, display_id: u16, x_norm: u16, y_norm: u16) -> Result<(), String>;

    /// 通过 Plane 1 Datagram 发送游戏锁鼠模式相对鼠标位移。
    fn send_mouse_relative(&self, dx: i16, dy: i16) -> Result<(), String>;

    /// 立即向远端发送 `ReleaseAllModifiers` 防止任何修饰键卡死。
    fn release_all_modifiers(&self) -> Result<(), String>;

    /// 切换当前活跃远端显示器。
    fn switch_display(&self, display_id: u16) -> Result<(), String>;

    /// 请求远端创建或激活虚拟显示器（超级屏）。
    fn request_virtual_display(&self, spec: VirtualDisplaySpec) -> Result<(), String>;

    /// 还原远端物理显示器拓扑并关闭虚拟屏。
    fn restore_physical_displays(&self) -> Result<(), String>;

    /// 在推流中热更新串流画质、帧率、编码器与外设策略。
    fn update_profile(&self, profile: StreamProfile) -> Result<(), String>;

    /// 请求远端立即编码并发送 IDR 关键帧。
    fn request_idr(&self, reason: IdrReason) -> Result<(), String>;

    /// 开关被控端防窥隐私黑屏。
    fn set_privacy_screen(&self, enabled: bool) -> Result<(), String>;

    /// 开关锁定被控端本地物理键鼠输入。
    fn set_lock_remote_input(&self, locked: bool) -> Result<(), String>;

    /// 开关被控端物理扬声器静音。
    fn set_host_muted(&self, muted: bool) -> Result<(), String>;

    /// 开关本地麦克风向远端透传。
    fn set_mic_passthrough(&self, enabled: bool) -> Result<(), String>;

    /// 开关当前远程桌面会话窗口置顶；平台不支持时返回可读错误，绝不伪造成功态。
    fn set_always_on_top(&self, enabled: bool) -> Result<(), String>;

    /// 向远端发送安全组合键或电源操作（`Ctrl+Alt+Del`、锁屏、重启等）。
    fn send_power_action(&self, action: RemotePowerAction) -> Result<(), String>;

    /// 截取当前远端桌面画面并写入剪贴板或保存路径，返回可读提示文本。
    fn capture_screenshot(&self) -> Result<String, String>;

    /// 导出本次会话网络与编解码诊断日志，返回导出结果摘要。
    fn export_diagnostics(&self) -> Result<String, String>;

    /// 通过 Plane 3 低优先级通道上传拖拽到画布的本地文件。
    fn upload_dropped_files(&self, paths: Vec<String>) -> Result<(), String>;

    /// 打开或切换文件传输抽屉。
    fn open_file_transfer(&self) -> Result<(), String>;

    /// 打开端口映射窗口或管理抽屉。
    fn open_port_forward(&self) -> Result<(), String>;

    /// 打开独立远程终端通道（提供默认实现以保持现有组合根兼容）。
    fn open_remote_terminal(&self) -> Result<(), String> {
        Err("请在主控制台设备页通过独立 QUIC 批量流打开远程终端".to_owned())
    }

    /// 触发一次有界重连流程。
    fn reconnect(&self) -> Result<(), String>;

    /// 触发有界优雅断开，回收所有远端与本地资源。
    fn disconnect(&self, reason: &str) -> Result<(), String>;
}
