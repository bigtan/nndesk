//! 源码静态策略检查：强制测试与源码分离（`tests/` 外置）及禁止 `nndesk-ui` 直接调用 OS/I/O API。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
};

use regex::Regex;
use serde_json::Value;

/// 扫描指定 crate 的 `src/` 目录，拒绝任何内联测试函数或内联 `#[cfg(test)]` 业务实现。
pub fn validate_external_tests(name: &str, package: &Value, violations: &mut Vec<String>) {
    let Some(manifest) = package.get("manifest_path").and_then(Value::as_str) else {
        return;
    };
    let Some(package_root) = Path::new(manifest).parent() else {
        return;
    };
    let source_root = package_root.join("src");
    if !source_root.is_dir() {
        return;
    }

    let mut sources = Vec::new();
    if let Err(error) = collect_rust_sources(&source_root, &mut sources) {
        violations.push(format!("cannot inspect {name} source tree: {error}"));
        return;
    }

    for source in sources {
        match fs::read_to_string(&source) {
            Ok(contents) => {
                validate_source_test_policy(name, package_root, &source, &contents, violations);
            }
            Err(error) => violations.push(format!("cannot read {}: {error}", source.display())),
        }
    }
}

/// 以属性锚定方式区分合法的外置测试路径声明与违规的内联测试代码。
pub fn validate_source_test_policy(
    package_name: &str,
    package_root: &Path,
    source: &Path,
    contents: &str,
    violations: &mut Vec<String>,
) {
    let test_attribute =
        Regex::new(r#"^\s*#\s*\[\s*(?:test\s*\]|tokio\s*::\s*test(?:\s*\(|\s*\]))"#)
            .expect("valid test regex");
    let cfg_attribute =
        Regex::new(r#"^\s*#\s*\[\s*cfg\s*\((?P<expr>[^]]*)\)\s*\]\s*$"#).expect("valid cfg regex");
    let path_attribute =
        Regex::new(r##"^\s*#\s*\[\s*path\s*=\s*"([^"]+)"\s*\]\s*$"##).expect("valid path regex");
    let module_declaration =
        Regex::new(r"^(?:pub(?:\([^)]*\))?\s+)?mod\s+[A-Za-z_][A-Za-z0-9_]*\s*;")
            .expect("valid mod regex");
    let import_declaration =
        Regex::new(r"^(?:pub(?:\([^)]*\))?\s+)?use\s+").expect("valid use regex");
    let lines = contents.lines().collect::<Vec<_>>();

    for (index, line) in lines.iter().enumerate() {
        if test_attribute.is_match(line) {
            violations.push(format!(
                "{package_name} contains inline test function in {}:{}; move tests under tests/",
                source.display(),
                index + 1
            ));
        }

        let Some(captures) = cfg_attribute.captures(line) else {
            continue;
        };
        let expression = captures.name("expr").map_or("", |m| m.as_str()).trim();
        if !cfg_expression_is_test_only(expression) {
            continue;
        }

        if next_test_module_path(&lines, index, &path_attribute, &module_declaration).is_some_and(
            |path| {
                path.as_deref()
                    .is_some_and(|rel| is_external_test_path(package_root, source, rel))
            },
        ) {
            continue;
        }

        if next_attribute_item(&lines, index).is_some_and(|item| import_declaration.is_match(item))
        {
            continue;
        }

        violations.push(format!(
            "{package_name} contains inline #[cfg(test)] item in {}:{}; move test implementation under tests/",
            source.display(),
            index + 1
        ));
    }
}

/// 扫描 `nndesk-ui/src/`，禁止界面层绕过 `nndesk-application` 直接访问文件系统、子进程或原始套接字。
pub fn validate_ui_resource_sources(package: &Value, violations: &mut Vec<String>) {
    let Some(manifest) = package.get("manifest_path").and_then(Value::as_str) else {
        return;
    };
    let Some(package_root) = Path::new(manifest).parent() else {
        return;
    };
    let source_root = package_root.join("src");
    if !source_root.is_dir() {
        return;
    }

    let mut sources = Vec::new();
    if let Err(error) = collect_rust_sources(&source_root, &mut sources) {
        violations.push(format!("cannot inspect nndesk-ui source tree: {error}"));
        return;
    }

    for source in sources {
        match fs::read_to_string(&source) {
            Ok(contents) => validate_ui_source_text(&source, &contents, violations),
            Err(error) => violations.push(format!("cannot read {}: {error}", source.display())),
        }
    }
}

/// 剥离行注释后检查 UI 源码是否包含禁用的 `std::fs` / `std::process` / 原始网络套接字 / `tokio` 引用。
pub fn validate_ui_source_text(source: &Path, contents: &str, violations: &mut Vec<String>) {
    let patterns = [
        (
            Regex::new(r"\b(?:std|tokio)::(?:fs|process)(?:::|\b)").expect("valid fs/process regex"),
            "filesystem/process",
        ),
        (
            Regex::new(
                r"\b(?:std|tokio)::net::(?:TcpStream|TcpListener|UdpSocket|UnixStream|UnixListener)\b",
            )
            .expect("valid socket regex"),
            "network socket",
        ),
        (
            Regex::new(r"\btokio::").expect("valid tokio regex"),
            "tokio runtime",
        ),
    ];

    let stripped = contents
        .lines()
        .map(|line| {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") || trimmed.starts_with('*') {
                ""
            } else {
                trimmed.split_once("//").map_or(trimmed, |(code, _)| code)
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    for (pattern, category) in &patterns {
        if let Some(found) = pattern.find(&stripped) {
            let line_number = stripped[..found.start()]
                .bytes()
                .filter(|b| *b == b'\n')
                .count()
                + 1;
            violations.push(format!(
                "nndesk-ui source directly uses {category} API in {}:{}; route access through nndesk-application",
                source.display(),
                line_number
            ));
        }
    }
}

/// 读取紧随 `#[cfg(test)]` 之后的外置模块声明及 `#[path = "..."]` 目标路径。
fn next_test_module_path(
    lines: &[&str],
    cfg_index: usize,
    path_attribute: &Regex,
    module_declaration: &Regex,
) -> Option<Option<String>> {
    let mut path = None;
    for line in lines.iter().skip(cfg_index + 1) {
        let item = line.trim();
        if item.is_empty() || item.starts_with("//") {
            continue;
        }
        if item.starts_with("#[") {
            if let Some(captures) = path_attribute.captures(item) {
                path = captures.get(1).map(|m| m.as_str().to_owned());
            }
            continue;
        }
        return module_declaration.is_match(item).then_some(path);
    }
    None
}

/// 校验外置测试文件路径真实落在当前 crate 的 `tests/` 子目录下。
fn is_external_test_path(package_root: &Path, source: &Path, relative_path: &str) -> bool {
    let Some(tests_root) = package_root.join("tests").canonicalize().ok() else {
        return false;
    };
    let Some(target) = source
        .parent()
        .map(|parent| parent.join(relative_path))
        .and_then(|path| path.canonicalize().ok())
    else {
        return false;
    };
    target.is_file() && target.starts_with(tests_root)
}

/// 查找属性块后的首个非注释语句行，用于识别纯 `#[cfg(test)] use ...;` 导入。
fn next_attribute_item<'a>(lines: &'a [&'a str], cfg_index: usize) -> Option<&'a str> {
    lines.iter().skip(cfg_index + 1).find_map(|line| {
        let item = line.trim();
        (!item.is_empty() && !item.starts_with('#') && !item.starts_with("//")).then_some(item)
    })
}

/// 判断 `cfg(...)` 表达式在非测试构建（`test = false`）下是否永假，拦截 `all(test, ...)` 等复合变体。
fn cfg_expression_is_test_only(expression: &str) -> bool {
    cfg_expression_without_test(expression) == Some(false)
}

/// 将 `test` 谓词固定为 `false` 并保留其它平台条件的未知性，避免误报 `any(test, windows)` 等合法生产路径。
fn cfg_expression_without_test(expression: &str) -> Option<bool> {
    let expression = expression.trim();
    if expression == "test" {
        return Some(false);
    }
    let open = expression.find('(')?;
    if !expression.ends_with(')') {
        return None;
    }
    let operator = expression[..open].trim();
    let inner = &expression[open + 1..expression.len() - 1];
    let values: Vec<Option<bool>> = split_cfg_arguments(inner)
        .into_iter()
        .map(cfg_expression_without_test)
        .collect();
    match operator {
        "all" if values.contains(&Some(false)) => Some(false),
        "all" if values.iter().all(|v| *v == Some(true)) => Some(true),
        "all" => None,
        "any" if values.contains(&Some(true)) => Some(true),
        "any" if values.iter().all(|v| *v == Some(false)) => Some(false),
        "any" => None,
        "not" if values.len() == 1 => values[0].map(|v| !v),
        _ => None,
    }
}

/// 按顶层括号深度拆分 Rust `cfg(...)` 参数列表。
fn split_cfg_arguments(expression: &str) -> Vec<&str> {
    let mut args = Vec::new();
    let mut depth = 0u32;
    let mut start = 0usize;
    for (index, ch) in expression.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                args.push(expression[start..index].trim());
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    let tail = expression[start..].trim();
    if !tail.is_empty() {
        args.push(tail);
    }
    args
}

/// 递归收集目录下所有 `.rs` 源文件。
fn collect_rust_sources(directory: &Path, sources: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_rust_sources(&path, sources)?;
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            sources.push(path);
        }
    }
    Ok(())
}
