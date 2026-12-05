//! 路径解析。统一走 `directories`，禁止硬编码 `%APPDATA%`（规格书 §15）。
//!
//! 使用 `BaseDirs` 而不是 `ProjectDirs`：后者在 Windows 上会多套一层
//! `Pinframe\config`，与规格书 §9.6 约定的路径不一致。

use std::path::PathBuf;

use anyhow::{Context, Result};
use directories::BaseDirs;

fn base_dirs() -> Result<BaseDirs> {
    BaseDirs::new().context("无法解析用户目录")
}

pub fn config_dir() -> Result<PathBuf> {
    Ok(base_dirs()?.config_dir().join("Pinframe"))
}

pub fn config_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.toml"))
}

pub fn log_dir() -> Result<PathBuf> {
    Ok(base_dirs()?.data_local_dir().join("Pinframe").join("logs"))
}
