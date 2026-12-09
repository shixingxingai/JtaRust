//! 路径解析。统一走 `directories`，禁止硬编码 `%APPDATA%`（规格书 §15）。
//!
//! 使用 `BaseDirs` 而不是 `ProjectDirs`：后者在 Windows 上会多套一层
//! `JtaRust\config`，与规格书 §9.6 约定的路径不一致。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Once;

use anyhow::{Context, Result};
use directories::BaseDirs;

/// 旧品牌目录名（按新→旧优先）。只在一次性迁移里引用，正常路径不再使用。
const LEGACY_DIRS: [&str; 2] = ["FramePin", "Pinframe"];
static MIGRATE_LEGACY: Once = Once::new();

/// 首次启动时把旧品牌的配置与日志复制到新目录。
///
/// 采用复制而不是移动：旧版本若仍在运行，配置不会被抽走；新目录已存在时直接跳过。
fn migrate_legacy_once() {
    MIGRATE_LEGACY.call_once(|| {
        let Some(base) = BaseDirs::new() else {
            return;
        };
        let config_root = base.config_dir();
        let local_root = base.data_local_dir();
        let config_new = config_root.join("JtaRust");
        let logs_new = local_root.join("JtaRust").join("logs");
        // FramePin 优先；它不存在时回退到更早的 Pinframe。
        for legacy in LEGACY_DIRS {
            copy_dir_if_missing(&config_root.join(legacy), &config_new);
            copy_dir_if_missing(&local_root.join(legacy).join("logs"), &logs_new);
        }
    });
}

fn copy_dir_if_missing(old: &Path, new: &Path) {
    if new.exists() || !old.is_dir() {
        return;
    }
    if let Err(err) = copy_dir_all(old, new) {
        // 日志系统可能尚未初始化；迁移失败只提示，不阻断启动。
        eprintln!(
            "迁移旧配置失败（{} -> {}）：{err}",
            old.display(),
            new.display()
        );
    }
}

fn copy_dir_all(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_all(&entry.path(), &target)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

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
    migrate_legacy_once();
    Ok(base_dirs()?.config_dir().join("JtaRust"))
}

pub fn config_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.toml"))
}

pub fn log_dir() -> Result<PathBuf> {
    if let Some(dir) = portable_dir() {
        return Ok(dir.join("logs"));
    }
    migrate_legacy_once();
    Ok(base_dirs()?.data_local_dir().join("JtaRust").join("logs"))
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
                "jta-rust-paths-{}-{}",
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

    #[test]
    fn migrates_legacy_config_once_without_overwriting() {
        let temp = TempDir::new();
        let old = temp.path().join("Pinframe");
        let new = temp.path().join("JtaRust");
        std::fs::create_dir_all(old.join("sub")).unwrap();
        std::fs::write(old.join("config.toml"), b"version = 2").unwrap();
        std::fs::write(old.join("sub").join("pins.toml"), b"x = 1").unwrap();

        copy_dir_if_missing(&old, &new);
        assert_eq!(
            std::fs::read_to_string(new.join("config.toml")).unwrap(),
            "version = 2"
        );
        assert_eq!(
            std::fs::read_to_string(new.join("sub").join("pins.toml")).unwrap(),
            "x = 1"
        );

        // 已存在的新目录不会被旧数据覆盖。
        std::fs::write(new.join("config.toml"), b"version = 99").unwrap();
        copy_dir_if_missing(&old, &new);
        assert_eq!(
            std::fs::read_to_string(new.join("config.toml")).unwrap(),
            "version = 99"
        );
    }
}
