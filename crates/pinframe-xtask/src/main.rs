//! 仓库级检查工具。
//!
//! - `cargo run -p pinframe-xtask -- check-arch`   架构边界（规格书 §15）
//! - `cargo run -p pinframe-xtask -- check-privacy` 零网络承诺与隐私声明关键披露（§6.4 / §11.6）
//!
//! `check-arch` 落实：平台细节不得渗进 `pinframe-core` / `pinframe-ui`，
//! 条件编译只允许出现在 `pinframe-win` 与 `pinframe-app`。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const STRICT_CRATES: [&str; 3] = ["pinframe-core", "pinframe-ui", "pinframe-platform"];
const FORBIDDEN: [&str; 6] = [
    "windows::",
    "HWND",
    "VK_",
    "objc2",
    "%APPDATA%",
    "%LOCALAPPDATA%",
];
const CFG_CRATE_ALLOWLIST: [&str; 3] = ["pinframe-win", "pinframe-app", "pinframe-xtask"];

/// `PRIVACY.md` 承诺"零网络"。这些依赖一旦出现在 `Cargo.lock`（直接或间接）就说明承诺已破。
///
/// 注意**不要**把 `tokio` / `mio` / `socket2` 放进来：它们现在是 winit 的传递依赖（Linux 侧），
/// 出现并不等于联网。这里只拦真正的网络客户端 / 更新器 / 遥测 SDK。
const NETWORK_CRATES: [&str; 21] = [
    "reqwest",
    "hyper",
    "hyper-util",
    "h2",
    "http",
    "http-body",
    "ureq",
    "curl",
    "curl-sys",
    "isahc",
    "surf",
    "attohttpc",
    "tungstenite",
    "tokio-tungstenite",
    "native-tls",
    "rustls",
    "openssl",
    "openssl-sys",
    "webpki-roots",
    "windows-update",
    "self_update",
];

/// `PRIVACY.md` 必须保留的关键披露（删掉即回归）。
const PRIVACY_MARKERS: [&str; 2] = ["Win+V", "7 天"];

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("check-arch") => check_arch(),
        Some("check-privacy") => check_privacy(),
        _ => {
            eprintln!("用法: cargo run -p pinframe-xtask -- <check-arch|check-privacy>");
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

fn check_privacy() -> ExitCode {
    let root = workspace_root();
    let mut violations: Vec<String> = Vec::new();

    match fs::read_to_string(root.join("Cargo.lock")) {
        Ok(lock) => {
            for name in lock_package_names(&lock) {
                if NETWORK_CRATES.contains(&name.as_str()) {
                    violations.push(format!(
                        "Cargo.lock: 依赖 `{name}` 属于网络/更新/遥测能力，违反零网络承诺（PRIVACY.md / 规格书 §6.4）。\
                         若确实需要，必须先改 PRIVACY.md 与 §11.6 并说明默认关闭，再把它从本清单移除"
                    ));
                }
            }
        }
        Err(err) => violations.push(format!("读取 Cargo.lock 失败：{err}")),
    }

    match fs::read_to_string(root.join("PRIVACY.md")) {
        Ok(text) => {
            for marker in PRIVACY_MARKERS {
                if !text.contains(marker) {
                    violations.push(format!(
                        "PRIVACY.md: 缺少关键披露 `{marker}`（规格书 §6.4 / §11.6 要求必须说明）"
                    ));
                }
            }
        }
        Err(err) => violations.push(format!("读取 PRIVACY.md 失败：{err}")),
    }

    if violations.is_empty() {
        println!("check-privacy: ok — 无网络依赖，隐私声明关键披露齐全");
        ExitCode::SUCCESS
    } else {
        eprintln!("check-privacy: 发现 {} 处问题", violations.len());
        for violation in &violations {
            eprintln!("  {violation}");
        }
        ExitCode::FAILURE
    }
}

/// 从 `Cargo.lock` 里取所有 `name = "..."`。锁文件（v3/v4）的包名行只有这一种写法。
fn lock_package_names(lock: &str) -> Vec<String> {
    lock.lines()
        .filter_map(|line| line.strip_prefix("name = \""))
        .filter_map(|rest| rest.strip_suffix('"'))
        .map(str::to_string)
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_package_names_from_lock() {
        let lock = r#"
version = 4

[[package]]
name = "anyhow"
version = "1.0.100"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "pinframe-app"
version = "0.1.0"
"#;
        assert_eq!(
            lock_package_names(lock),
            vec!["anyhow".to_string(), "pinframe-app".to_string()]
        );
    }

    #[test]
    fn ignores_non_package_name_lines() {
        let lock = "version = 4\n[[package]]\nversion = \"0.1.0\"\n";
        assert!(lock_package_names(lock).is_empty());
    }

    #[test]
    fn denylist_has_no_current_dependency() {
        // 回归保护：当前锁文件不应命中任何网络依赖（否则 check-privacy 立刻红）。
        let lock = fs::read_to_string(workspace_root().join("Cargo.lock")).unwrap();
        let hits: Vec<_> = lock_package_names(&lock)
            .into_iter()
            .filter(|name| NETWORK_CRATES.contains(&name.as_str()))
            .collect();
        assert!(hits.is_empty(), "发现网络依赖：{hits:?}");
    }
}
