//! 仓库级检查工具。
//!
//! `cargo run -p pinframe-xtask -- check-arch`
//!
//! 落实规格书 §15 的边界约束：平台细节不得渗进 `pinframe-core` / `pinframe-ui`，
//! 条件编译只允许出现在 `pinframe-win` 与 `pinframe-app`。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const STRICT_CRATES: [&str; 2] = ["pinframe-core", "pinframe-ui"];
const FORBIDDEN: [&str; 5] = ["windows::", "HWND", "VK_", "objc2", "%APPDATA%"];
const CFG_CRATE_ALLOWLIST: [&str; 3] = ["pinframe-win", "pinframe-app", "pinframe-xtask"];

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("check-arch") => check_arch(),
        _ => {
            eprintln!("用法: cargo run -p pinframe-xtask -- check-arch");
            ExitCode::from(2)
        }
    }
}

fn check_arch() -> ExitCode {
    let root = workspace_root();
    let mut violations: Vec<String> = Vec::new();

    for krate in STRICT_CRATES {
        let src = root.join("crates").join(krate).join("src");
        for file in collect_rs(&src) {
            let Ok(text) = fs::read_to_string(&file) else {
                continue;
            };
            for (index, line) in text.lines().enumerate() {
                let code = strip_comment(line);
                for needle in FORBIDDEN {
                    if code.contains(needle) {
                        violations.push(format!(
                            "{}:{}: 不允许出现 `{needle}`（{}，规格书 §15）",
                            display_relative(&root, &file),
                            index + 1,
                            krate
                        ));
                    }
                }
            }
        }
    }

    let crates_dir = root.join("crates");
    if let Ok(entries) = fs::read_dir(&crates_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if CFG_CRATE_ALLOWLIST.contains(&name.as_str()) {
                continue;
            }
            for file in collect_rs(&entry.path().join("src")) {
                let Ok(text) = fs::read_to_string(&file) else {
                    continue;
                };
                for (index, line) in text.lines().enumerate() {
                    if strip_comment(line).contains("cfg(target_os") {
                        violations.push(format!(
                            "{}:{}: `cfg(target_os)` 只允许出现在 pinframe-win / pinframe-app（规格书 §15）",
                            display_relative(&root, &file),
                            index + 1
                        ));
                    }
                }
            }
        }
    }

    if violations.is_empty() {
        println!("check-arch: ok — 架构边界未被破坏");
        ExitCode::SUCCESS
    } else {
        eprintln!("check-arch: 发现 {} 处边界违规", violations.len());
        for violation in &violations {
            eprintln!("  {violation}");
        }
        ExitCode::FAILURE
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

fn collect_rs(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(collect_rs(&path));
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
    files
}

/// 去掉行尾注释，避免规则说明本身触发规则。
fn strip_comment(line: &str) -> &str {
    line.split("//").next().unwrap_or("")
}

fn display_relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}
