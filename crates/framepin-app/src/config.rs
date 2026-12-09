//! 配置读写。字段与默认值见规格书 §9.6。

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use framepin_platform::CapturePreference;
use serde::{Deserialize, Serialize};

/// 配置结构变更时递增，并在 `migrate` 中补迁移逻辑。
///
/// v2：补 `capture.backend` / `capture.wgc_slow_threshold_ms` / `pin.max_total_megapixels` /
/// `hotkeys.capture_full` / `hotkeys.open_settings`（M1 新增，加字段本身向后兼容，
/// 但老文件不会自动写出新键，用户就发现不了这些开关——迁移时顺手重写一次）。
///
/// v3：新增 `[long_capture]`（滚动步长、间隔、滚动条、清晰度、内存预算）。
pub const CURRENT_CONFIG_VERSION: u32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub config_version: u32,
    pub general: GeneralConfig,
    pub capture: CaptureConfig,
    pub long_capture: LongCaptureConfig,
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
            long_capture: LongCaptureConfig::default(),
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
        if self.config_version < CURRENT_CONFIG_VERSION {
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
    let first = path.with_extension("toml.bak");
    if !first.exists() {
        return first;
    }
    // 已经备份过：用递增后缀，绝不覆盖上一份损坏配置。
    for index in 2..1000 {
        let candidate = path.with_extension(format!("toml.bak-{index}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    path.with_extension("toml.bak-overflow")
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
    /// `auto` | `wgc` | `gdi`（§9.1 / §9.6）。写错时按 `auto` 处理并告警。
    pub backend: String,
    /// 连续 3 次 WGC 首帧超过这个值，下一次直接走 GDI（§9.1）。
    pub wgc_slow_threshold_ms: u64,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            include_cursor: false,
            magnifier_zoom: 8,
            auto_copy_on_enter: true,
            backend: "auto".into(),
            wgc_slow_threshold_ms: 90,
        }
    }
}

impl CaptureConfig {
    /// 把配置字符串翻译成平台层能用的枚举。未知值回退 `auto`，不静默改用户的文件。
    pub fn preference(&self) -> CapturePreference {
        CapturePreference::parse(&self.backend).unwrap_or_else(|| {
            tracing::warn!(
                value = %self.backend,
                "capture.backend 取值无效（应为 auto / wgc / gdi），本次按 auto 处理"
            );
            CapturePreference::Auto
        })
    }
}

/// 长截图（滚动截图）配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LongCaptureConfig {
    /// 每次滚动的目标距离，占视口高度的比例（0.2~0.9）。越小越稳，帧数越多。
    pub scroll_step: f32,
    /// 滚动后等待界面稳定的毫秒数。
    pub settle_ms: u64,
    /// 是否把页面滚动条一起拼进长图。
    pub include_scrollbar: bool,
    /// 关闭「包含滚动条」时从右侧裁掉的物理像素；`0` 表示按 DPI 自动（17 DIP）。
    pub scrollbar_width: u32,
    /// `high` | `standard`（标清按 2×2 盒式降采样，内存减到 1/4）。
    pub quality: String,
    /// 最多抓多少帧。
    pub max_frames: u32,
    /// 长图输出像素上限（MP）。超出时保留已完成部分，避免进程被大图拖垮。
    pub max_megapixels: u32,
}

impl Default for LongCaptureConfig {
    fn default() -> Self {
        Self {
            scroll_step: 0.6,
            settle_ms: 250,
            include_scrollbar: false,
            scrollbar_width: 0,
            quality: "high".into(),
            max_frames: 100,
            max_megapixels: 96,
        }
    }
}

impl LongCaptureConfig {
    pub fn quality(&self) -> CaptureQuality {
        CaptureQuality::parse(&self.quality)
    }

    /// 滚动比例夹到可稳定识别的区间；配置写错时不 panic。
    pub fn scroll_step_ratio(&self) -> f32 {
        if self.scroll_step.is_finite() {
            self.scroll_step.clamp(0.2, 0.9)
        } else {
            0.6
        }
    }

    pub fn settle(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.settle_ms.clamp(60, 5_000))
    }

    /// 输出预算：MP × 4 字节，硬上限 512 MB，防止极端配置把内存打满。
    pub fn max_output_bytes(&self) -> usize {
        let bytes = u64::from(self.max_megapixels.clamp(1, 192)) * 4_000_000;
        bytes.min(512 * 1024 * 1024) as usize
    }
}

/// 长截图清晰度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureQuality {
    High,
    Standard,
}

impl CaptureQuality {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "standard" | "std" | "sd" | "low" => Self::Standard,
            _ => Self::High,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Standard => "standard",
        }
    }

    /// 在拼接前对每一帧做的整数倍降采样。
    pub const fn downscale_factor(self) -> u32 {
        match self {
            Self::High => 1,
            Self::Standard => 2,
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
            filename_template: "FramePin_{yyyyMMdd}_{HHmmss}".into(),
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
    /// 贴图总像素预算（§9.4）。64 MP ≈ 7 张 4K，满载 CPU+显存约 640 MB。
    pub max_total_megapixels: u32,
    pub scale_step: f32,
}

impl Default for PinConfig {
    fn default() -> Self {
        Self {
            default_opacity: 1.0,
            shadow: true,
            max_windows: 64,
            max_total_megapixels: 64,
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
    pub capture_full: String,
    pub open_settings: String,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            capture: "F1".into(),
            repeat_last: "Shift+F1".into(),
            pin_clipboard: "F3".into(),
            toggle_pins: "Ctrl+Shift+F3".into(),
            capture_full: "Ctrl+Shift+A".into(),
            open_settings: "Ctrl+Shift+S".into(),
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
                "framepin-test-{}-{}",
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
    fn capture_backend_defaults_and_falls_back_to_auto() {
        let config = Config::default();
        assert_eq!(config.capture.preference(), CapturePreference::Auto);
        assert_eq!(config.capture.wgc_slow_threshold_ms, 90);
        assert_eq!(config.pin.max_total_megapixels, 64);
        assert_eq!(config.hotkeys.capture_full, "Ctrl+Shift+A");
        assert_eq!(config.hotkeys.open_settings, "Ctrl+Shift+S");

        let mut config = Config::default();
        config.capture.backend = "GDI".into();
        assert_eq!(config.capture.preference(), CapturePreference::Gdi);
        config.capture.backend = "dxgi".into();
        assert_eq!(
            config.capture.preference(),
            CapturePreference::Auto,
            "未知取值回退 auto，不 panic"
        );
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
        assert_eq!(config.config_version, CURRENT_CONFIG_VERSION);
        // v1 → v2 的迁移要顺手把新键写进文件，否则用户看不到这些开关。
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("backend = \"auto\""), "{text}");
        assert!(text.contains("max_total_megapixels"), "{text}");
        assert!(text.contains("capture_full"), "{text}");
        assert!(text.contains("[long_capture]"), "{text}");
    }

    #[test]
    fn long_capture_defaults_and_quality_parsing() {
        let config = Config::default();
        assert_eq!(config.long_capture.scroll_step, 0.6);
        assert_eq!(config.long_capture.settle_ms, 250);
        assert!(!config.long_capture.include_scrollbar);
        assert_eq!(config.long_capture.quality(), CaptureQuality::High);
        assert_eq!(config.long_capture.quality().downscale_factor(), 1);
        assert_eq!(config.long_capture.max_output_bytes(), 96 * 4_000_000);

        let mut config = Config::default();
        config.long_capture.scroll_step = 0.99;
        assert_eq!(config.long_capture.scroll_step_ratio(), 0.9);
        config.long_capture.quality = "STANDARD".into();
        assert_eq!(config.long_capture.quality(), CaptureQuality::Standard);
        assert_eq!(config.long_capture.quality().downscale_factor(), 2);
        config.long_capture.max_megapixels = 999;
        assert_eq!(config.long_capture.max_output_bytes(), 512 * 1024 * 1024);
    }
}
