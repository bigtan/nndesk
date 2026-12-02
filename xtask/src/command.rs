//! 子进程执行封装：使用参数数组调用 `cargo`，避免 shell 转义与路径空格歧义。
//!
//! @author kongweiguang

use std::{
    error::Error,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};

/// 根据 `xtask` 自身 manifest 位置定位工作区根目录，不依赖调用者的当前工作目录。
pub fn workspace_root() -> Result<PathBuf, Box<dyn Error>> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "xtask is not located under workspace root".into())
}

/// 在工作区根目录执行 `cargo` 子命令并严格校验退出状态码。
pub fn cargo(root: &Path, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
    let status = Command::new("cargo")
        .current_dir(root)
        .args(arguments)
        .status()?;
    require_success("cargo", status)
}

/// 将非零进程退出码转为可读错误，避免静默吞掉门禁失败。
fn require_success(program: &str, status: ExitStatus) -> Result<(), Box<dyn Error>> {
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} exited with status {status}").into())
    }
}
