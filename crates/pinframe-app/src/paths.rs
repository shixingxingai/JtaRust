//! 路径解析。统一走 `directories`，禁止硬编码 `%APPDATA%`（规格书 §15）。
//!
//! 使用 `BaseDirs` 而不是 `ProjectDirs`：后者在 Windows 上会多套一层
//! `Pinframe\config`，与规格书 §9.6 约定的路径不一致。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use directories::BaseDirs;

/// 便携模式：exe 同目录存在 `portable.flag` 时，配置与日志都放 exe 目录。
///
/// 这是规格书 §15-5「路径一律走 directories」的唯一例外，见 §9.6 / §10.3。
fn portable_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    portable_dir_from(exe.parent()?)
}

fn portable_dir_from(exe_dir: &Path) -> Option<PathBuf> {
    exe_dir
        .join("portable.flag")
        .is_file()
        .then(|| exe_dir.to_path_buf())
}

fn base_dirs() -> Result<BaseDirs> {
    BaseDirs::new().context("无法解析用户目录")
}

/// 当前是否便携模式。启动日志/`--probe` 用它说明路径来源。
pub fn is_portable() -> bool {
    portable_dir().is_some()
}

pub fn config_dir() -> Result<PathBuf> {
    if let Some(dir) = portable_dir() {
        return Ok(dir);
    }
    Ok(base_dirs()?.config_dir().join("Pinframe"))
}

pub fn config_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.toml"))
}

pub fn log_dir() -> Result<PathBuf> {
    if let Some(dir) = portable_dir() {
        return Ok(dir.join("logs"));
    }
    Ok(base_dirs()?.data_local_dir().join("Pinframe").join("logs"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU32, Ordering};
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "pinframe-paths-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn portable_flag_switches_to_exe_dir() {
        let dir = TempDir::new();
        assert_eq!(portable_dir_from(dir.path()), None);
        std::fs::write(dir.path().join("portable.flag"), b"").unwrap();
        assert_eq!(
            portable_dir_from(dir.path()),
            Some(dir.path().to_path_buf())
        );
    }
}
