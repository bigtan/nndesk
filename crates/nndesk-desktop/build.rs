//! NNDesk 桌面端构建脚本：在 Windows 下将多分辨率 `resources/icons/nndesk.ico` 编译为资源 ID 1
//! 并链接至 `nndesk-desktop.exe`（同步赋能 Explorer 文件图标、任务栏图标与 GPUI 原生窗口运行期图标），
//! 同时为 MSVC 主程序配置 8 MiB 主线程栈预算以支撑复杂 GPUI 渲染树。
//!
//! @author kongweiguang

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

const ICON_RELATIVE_PATH: &str = "../../resources/icons/nndesk.ico";
const RC_SCRIPT_NAME: &str = "nndesk.rc";
const BIN_NAME: &str = "nndesk-desktop";

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    println!("cargo:rerun-if-changed={RC_SCRIPT_NAME}");
    println!("cargo:rerun-if-changed={ICON_RELATIVE_PATH}");

    if target_os != "windows" {
        return;
    }

    if let Err(err) = embed_windows_icon_resource(&target_env) {
        panic!("编译并嵌入 Windows 应用图标资源失败：{err}");
    }

    if target_env == "msvc" {
        // Windows 默认主线程栈仅 1 MiB；参考 Zed / Kerminal 将主程序栈预算提升至 8 MiB。
        println!("cargo:rustc-link-arg-bin={BIN_NAME}=/STACK:8388608");
    }
}

/// 调用 Windows SDK `rc.exe`（或 GNU 下的 `windres`/`llvm-rc`）编译 `nndesk.rc` 并仅链接到 `nndesk-desktop` 可执行文件。
fn embed_windows_icon_resource(target_env: &str) -> Result<(), String> {
    let manifest_dir = PathBuf::from(
        env::var("CARGO_MANIFEST_DIR").map_err(|err| format!("缺少 CARGO_MANIFEST_DIR：{err}"))?,
    );
    let out_dir = PathBuf::from(env::var("OUT_DIR").map_err(|err| format!("缺少 OUT_DIR：{err}"))?);
    let icon_path = manifest_dir.join(ICON_RELATIVE_PATH);
    if !icon_path.is_file() {
        return Err(format!("找不到图标源文件：{}", icon_path.display()));
    }
    let rc_path = manifest_dir.join(RC_SCRIPT_NAME);
    if !rc_path.is_file() {
        return Err(format!("找不到资源脚本：{}", rc_path.display()));
    }

    let res_path = out_dir.join("nndesk.res");
    let status = if target_env == "gnu" {
        let windres = find_in_path("windres.exe")
            .or_else(|| find_in_path("windres"))
            .ok_or_else(|| "Windows GNU 工具链未找到 windres".to_owned())?;
        Command::new(windres)
            .current_dir(&manifest_dir)
            .args([RC_SCRIPT_NAME, "-O", "coff", "-o"])
            .arg(&res_path)
            .status()
            .map_err(|err| format!("启动 windres 失败：{err}"))?
    } else {
        let rc_exe = find_windows_rc_compiler()?;
        Command::new(&rc_exe)
            .current_dir(&manifest_dir)
            .args(["/nologo", "/c65001", "/fo"])
            .arg(&res_path)
            .arg(RC_SCRIPT_NAME)
            .status()
            .map_err(|err| format!("启动资源编译器 `{}` 失败：{err}", rc_exe.display()))?
    };

    if !status.success() {
        return Err(format!("资源编译器返回非零退出码：{status}"));
    }
    let meta = fs::metadata(&res_path)
        .map_err(|err| format!("无法读取生成的资源文件 `{}`：{err}", res_path.display()))?;
    if meta.len() == 0 {
        return Err(format!("生成的资源文件为空：{}", res_path.display()));
    }

    // 仅链接至主二进制，避免污染库目标与测试可执行文件。
    println!("cargo:rustc-link-arg-bin={BIN_NAME}={}", res_path.display());
    Ok(())
}

/// 按环境变量 `RC` → `PATH` → Windows 10/11 SDK 最新版本目录顺序定位 `rc.exe`。
fn find_windows_rc_compiler() -> Result<PathBuf, String> {
    if let Ok(explicit) = env::var("RC") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Ok(path);
        }
    }
    if let Some(found) = find_in_path("rc.exe").or_else(|| find_in_path("llvm-rc.exe")) {
        return Ok(found);
    }

    let host_arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => "x64",
    };

    let mut kit_roots = Vec::new();
    if let Ok(pf86) = env::var("ProgramFiles(x86)") {
        kit_roots.push(
            PathBuf::from(pf86)
                .join("Windows Kits")
                .join("10")
                .join("bin"),
        );
    }
    if let Ok(pf) = env::var("ProgramFiles") {
        kit_roots.push(
            PathBuf::from(pf)
                .join("Windows Kits")
                .join("10")
                .join("bin"),
        );
    }

    let mut candidates = Vec::new();
    for bin_root in kit_roots {
        let Ok(entries) = fs::read_dir(&bin_root) else {
            continue;
        };
        for entry in entries.flatten() {
            let candidate = entry.path().join(host_arch).join("rc.exe");
            if candidate.is_file() {
                candidates.push(candidate);
            }
        }
        let direct = bin_root.join(host_arch).join("rc.exe");
        if direct.is_file() {
            candidates.push(direct);
        }
    }

    candidates.sort();
    candidates
        .pop()
        .ok_or_else(|| "未在 PATH 或 Windows Kits\\10\\bin 中找到 rc.exe".to_owned())
}

/// 在当前进程 `PATH` 目录列表中查找指定可执行文件名。
fn find_in_path(exe_name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    env::split_paths(&path_var)
        .map(|dir| dir.join(exe_name))
        .find(|candidate| is_existing_file(candidate))
}

/// 判断给定路径是否为已存在的常规文件。
fn is_existing_file(path: &Path) -> bool {
    path.is_file()
}
