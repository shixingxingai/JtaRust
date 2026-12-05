//! 配置读写。字段与默认值见规格书 §9.6。

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// 配置结构变更时递增，并在 `migrate` 中补迁移逻辑。
pub const CURRENT_CONFIG_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub config_version: u32,
    pub general: GeneralConfig,
    pub capture: CaptureConfig,
    pub annotate: AnnotateConfig,
    pub output: OutputConfig,
    pub pin: PinConfig,
    pub history: HistoryConfig,
    pub hotkeys: HotkeyConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            config_version: CURRENT_CONFIG_VERSION,
            general: GeneralConfig::default(),
            capture: CaptureConfig::default(),
            annotate: AnnotateConfig::default(),
            output: OutputConfig::default(),
            pin: PinConfig::default(),
            history: HistoryConfig::default(),
            hotkeys: HotkeyConfig::default(),
        }
    }
}

impl Config {
    /// 读取配置；不存在则创建默认配置，损坏则备份为 `.bak` 后重建。
    pub fn load_or_create(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<Self>(&text) {
                Ok(parsed) => {
                    let migrated = parsed.migrate();
                    if migrated.config_version != parsed_version(&text) {
                        migrated.save(path)?;
                    }
                    Ok(migrated)
                }
                Err(err) => {
                    let backup = backup_path(path);
                    tracing::warn!(
                        path = %path.display(),
                        backup = %backup.display(),
                        %err,
                        "配置解析失败，已备份并重建"
                    );
                    let _ = fs::rename(path, &backup);
                    let config = Self::default();
                    config.save(path)?;
                    Ok(config)
                }
            },
            Err(err) if err.kind() == ErrorKind::NotFound => {
                let config = Self::default();
                config.save(path)?;
                Ok(config)
            }
            Err(err) => Err(err).with_context(|| format!("读取配置失败：{}", path.display())),
        }
    }

    /// 原子写入：先写 `.tmp` 再 rename，避免中途断电留下半截文件。
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("创建配置目录失败：{}", parent.display()))?;
        }
        let text = toml::to_string_pretty(self).context("序列化配置失败")?;
        let tmp = tmp_path(path);
        fs::write(&tmp, text).with_context(|| format!("写入临时配置失败：{}", tmp.display()))?;
        fs::rename(&tmp, path).with_context(|| format!("替换配置失败：{}", path.display()))?;
        Ok(())
    }

    fn migrate(mut self) -> Self {
        if self.config_version == 0 {
            self.config_version = CURRENT_CONFIG_VERSION;
        }
        if self.config_version > CURRENT_CONFIG_VERSION {
            tracing::warn!(
                found = self.config_version,
                supported = CURRENT_CONFIG_VERSION,
                "配置版本高于当前程序，未知字段将被忽略"
            );
        }
        self
    }
}

fn parsed_version(text: &str) -> u32 {
    toml::from_str::<toml::Value>(text)
        .ok()
        .and_then(|value| value.get("config_version").and_then(|v| v.as_integer()))
        .map(|v| v.max(0) as u32)
        .unwrap_or(0)
}

fn backup_path(path: &Path) -> PathBuf {
    path.with_extension("toml.bak")
}

fn tmp_path(path: &Path) -> PathBuf {
    path.with_extension("toml.tmp")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub language: String,
    pub theme: String,
    pub start_with_windows: bool,
    pub single_instance: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            language: "zh-CN".into(),
            theme: "system".into(),
            start_with_windows: false,
            single_instance: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureConfig {
    pub include_cursor: bool,
    pub magnifier_zoom: u8,
    pub auto_copy_on_enter: bool,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            include_cursor: false,
            magnifier_zoom: 8,
            auto_copy_on_enter: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AnnotateConfig {
    pub default_color: String,
    pub default_width: u8,
    pub recent_colors: Vec<String>,
    pub font_family: String,
    pub font_size: u16,
}

impl Default for AnnotateConfig {
    fn default() -> Self {
        Self {
            default_color: "#FF3B30".into(),
            default_width: 3,
            recent_colors: vec!["#FF3B30".into(), "#007AFF".into(), "#34C759".into()],
            font_family: "auto".into(),
            font_size: 18,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputConfig {
    pub save_dir: String,
    pub format: String,
    pub jpg_quality: u8,
    pub filename_template: String,
    pub copy_path_after_save: bool,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            save_dir: String::new(),
            format: "png".into(),
            jpg_quality: 92,
            filename_template: "Pinframe_{yyyyMMdd}_{HHmmss}".into(),
            copy_path_after_save: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PinConfig {
    pub default_opacity: f32,
    pub shadow: bool,
    pub max_windows: u32,
    pub scale_step: f32,
}

impl Default for PinConfig {
    fn default() -> Self {
        Self {
            default_opacity: 1.0,
            shadow: true,
            max_windows: 64,
            scale_step: 0.1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryConfig {
    pub enabled: bool,
    pub max_items: u32,
    pub max_total_mb: u64,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_items: 50,
            max_total_mb: 500,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyConfig {
    pub capture: String,
    pub repeat_last: String,
    pub pin_clipboard: String,
    pub toggle_pins: String,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            capture: "F1".into(),
            repeat_last: "Shift+F1".into(),
            pin_clipboard: "F3".into(),
            toggle_pins: "Ctrl+Shift+F3".into(),
        }
    }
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
                "pinframe-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn creates_default_when_missing() {
        let dir = TempDir::new();
        let path = dir.path().join("config.toml");

        let config = Config::load_or_create(&path).unwrap();

        assert_eq!(config.config_version, CURRENT_CONFIG_VERSION);
        assert_eq!(config.hotkeys.capture, "F1");
        assert!(path.exists());
    }

    #[test]
    fn roundtrip_preserves_values() {
        let dir = TempDir::new();
        let path = dir.path().join("config.toml");

        let mut config = Config::default();
        config.general.language = "en-US".into();
        config.annotate.default_width = 7;
        config.save(&path).unwrap();

        let loaded = Config::load_or_create(&path).unwrap();
        assert_eq!(loaded.general.language, "en-US");
        assert_eq!(loaded.annotate.default_width, 7);
    }

    #[test]
    fn corrupt_file_is_backed_up_and_rebuilt() {
        let dir = TempDir::new();
        let path = dir.path().join("config.toml");
        fs::write(&path, "config_version = [ broken").unwrap();

        let config = Config::load_or_create(&path).unwrap();

        assert_eq!(config.config_version, CURRENT_CONFIG_VERSION);
        assert!(dir.path().join("config.toml.bak").exists());
        assert!(path.exists());
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let dir = TempDir::new();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "config_version = 1\n[general]\nlanguage = \"en-US\"\n",
        )
        .unwrap();

        let config = Config::load_or_create(&path).unwrap();

        assert_eq!(config.general.language, "en-US");
        assert_eq!(config.hotkeys.pin_clipboard, "F3");
    }
}
