//! Linux 硬件编解码运行时驱动探测（`libnvidia-encode.so.1` / `libva.so.2` + `/dev/dri/renderD128..135`）。
//!
//! 全程使用 `libloading` 动态探测与 sysfs 只读检查，零构建期 CUDA/VA-API/FFmpeg 静态依赖，
//! 为日志与 UI 诊断如实输出本机 GPU 渲染节点权限与硬件加速库就绪度。
//!
//! @author kongweiguang

use std::{
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
};

use libloading::Library;
use tracing::{debug, info};

/// 单个 DRM 渲染节点（`/dev/dri/renderD128..135`）的探测结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinuxDrmRenderNode {
    pub path: PathBuf,
    pub accessible: bool,
    pub permission_denied: bool,
    pub vendor_id: Option<String>,
    pub vendor_name: String,
}

/// Linux 硬件编解码驱动与渲染节点综合诊断报告。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LinuxCodecProbeReport {
    pub render_nodes: Vec<LinuxDrmRenderNode>,
    pub nvenc_available: bool,
    pub vaapi_available: bool,
    pub vaapi_drm_available: bool,
    pub diagnostics: Vec<String>,
}

impl LinuxCodecProbeReport {
    /// 判断本机是否检测到至少一个可打开的 DRM 渲染节点。
    pub fn has_accessible_render_node(&self) -> bool {
        self.render_nodes.iter().any(|node| node.accessible)
    }

    /// 判断本机是否具备 VA-API 运行时就绪条件（库文件存在且至少有一个可访问的渲染节点）。
    pub fn is_vaapi_ready(&self) -> bool {
        self.vaapi_available && self.vaapi_drm_available && self.has_accessible_render_node()
    }

    /// 生成单行中文诊断摘要，便于启动日志与故障排查。
    pub fn summary_line(&self) -> String {
        format!(
            "Linux 硬件编解码探测: NVENC={}, VA-API={} (DRM={}), 渲染节点={} (可访问={})",
            if self.nvenc_available {
                "已加载"
            } else {
                "未检测到"
            },
            if self.vaapi_available {
                "已加载"
            } else {
                "未检测到"
            },
            if self.vaapi_drm_available {
                "已加载"
            } else {
                "未检测到"
            },
            self.render_nodes.len(),
            self.render_nodes.iter().filter(|n| n.accessible).count(),
        )
    }
}

/// 执行 Linux 运行时硬件编解码库（NVENC / VA-API）与 DRM 渲染节点探测。
pub fn probe_linux_hardware_codecs() -> LinuxCodecProbeReport {
    let render_nodes = scan_drm_render_nodes();
    let nvenc_available = probe_dynamic_symbol(
        &["libnvidia-encode.so.1", "libnvidia-encode.so"],
        b"NvEncodeAPICreateInstance\0",
    );
    let vaapi_available = probe_dynamic_symbol(&["libva.so.2", "libva.so"], b"vaInitialize\0");
    let vaapi_drm_available =
        probe_dynamic_symbol(&["libva-drm.so.2", "libva-drm.so"], b"vaGetDisplayDRM\0");

    let mut diagnostics = Vec::new();
    if nvenc_available {
        diagnostics.push("检测到 libnvidia-encode.so.1（NVIDIA NVENC 运行时驱动可用）".to_owned());
    } else {
        diagnostics.push(
            "未加载到 libnvidia-encode.so.1（非 NVIDIA 显卡或未安装闭源驱动，跳过 NVENC）"
                .to_owned(),
        );
    }

    if vaapi_available && vaapi_drm_available {
        diagnostics.push("检测到 libva.so.2 与 libva-drm.so.2（VA-API 运行时库就绪）".to_owned());
    } else if vaapi_available {
        diagnostics.push(
            "已加载 libva.so.2 但缺少 libva-drm.so.2，无法通过 DRM 节点初始化 VA-API".to_owned(),
        );
    } else {
        diagnostics.push(
            "未加载到 libva.so.2（系统未安装 VA-API 运行时，回退 OpenH264 软编解）".to_owned(),
        );
    }

    if render_nodes.is_empty() {
        diagnostics.push(
            "未发现 /dev/dri/renderD128..135 渲染节点（无硬件 GPU 或容器未挂载 /dev/dri）"
                .to_owned(),
        );
    } else {
        for node in &render_nodes {
            if node.accessible {
                diagnostics.push(format!(
                    "渲染节点 {} 可访问（厂商：{}）",
                    node.path.display(),
                    node.vendor_name
                ));
            } else if node.permission_denied {
                diagnostics.push(format!(
                    "渲染节点 {} 存在但权限不足（厂商：{}），请将当前用户加入 `render` / `video` 用户组",
                    node.path.display(),
                    node.vendor_name
                ));
            } else {
                diagnostics.push(format!(
                    "渲染节点 {} 不可打开（厂商：{}）",
                    node.path.display(),
                    node.vendor_name
                ));
            }
        }
    }

    let report = LinuxCodecProbeReport {
        render_nodes,
        nvenc_available,
        vaapi_available,
        vaapi_drm_available,
        diagnostics,
    };
    info!("{}", report.summary_line());
    for line in &report.diagnostics {
        debug!(diagnostic = line, "Linux 编解码探测明细");
    }
    report
}

/// 扫描 `/dev/dri/renderD128` 至 `/dev/dri/renderD135`，校验可读权限并从 sysfs 读取 PCI 厂商名。
fn scan_drm_render_nodes() -> Vec<LinuxDrmRenderNode> {
    let mut nodes = Vec::new();
    for minor in 128u32..=135u32 {
        let name = format!("renderD{minor}");
        let path = PathBuf::from("/dev/dri").join(&name);
        if !path.exists() {
            continue;
        }
        let (accessible, permission_denied) = match OpenOptions::new().read(true).open(&path) {
            Ok(_) => (true, false),
            Err(err) => (false, err.kind() == std::io::ErrorKind::PermissionDenied),
        };
        let vendor_id = read_drm_vendor_id(&name);
        let vendor_name = classify_pci_vendor(vendor_id.as_deref()).to_owned();
        nodes.push(LinuxDrmRenderNode {
            path,
            accessible,
            permission_denied,
            vendor_id,
            vendor_name,
        });
    }
    nodes
}

/// 从 `/sys/class/drm/<render_name>/device/vendor` 读取 PCI 厂商十六进制 ID。
fn read_drm_vendor_id(render_name: &str) -> Option<String> {
    let sysfs_path = Path::new("/sys/class/drm")
        .join(render_name)
        .join("device")
        .join("vendor");
    fs::read_to_string(sysfs_path)
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

/// 将常见 GPU PCI Vendor ID 映射为易读厂商名称。
fn classify_pci_vendor(vendor_id: Option<&str>) -> &'static str {
    match vendor_id {
        Some("0x10de") => "NVIDIA",
        Some("0x8086") => "Intel",
        Some("0x1002") => "AMD",
        Some("0x1af4") => "VirtIO",
        Some("0x15ad") => "VMware",
        _ => "Unknown GPU",
    }
}

/// 尝试按顺序 `dlopen` 动态库候选名并校验指定导出符号是否存在。
fn probe_dynamic_symbol(sonames: &[&str], symbol_nul: &[u8]) -> bool {
    for &soname in sonames {
        // SAFETY: 仅按标准 SONAME 加载驱动运行时库并查找只读导出符号指针，不调用任何初始化函数。
        let loaded = unsafe {
            Library::new(soname)
                .ok()
                .and_then(|lib| {
                    lib.get::<*const std::ffi::c_void>(symbol_nul)
                        .ok()
                        .map(|_| ())
                })
                .is_some()
        };
        if loaded {
            return true;
        }
    }
    false
}
