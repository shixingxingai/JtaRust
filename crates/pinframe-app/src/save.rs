//! OUT-02：另存 PNG / JPG。
//!
//! 目录解析与写盘在这里，编码与文件名模板在 `pinframe-core::export`（纯逻辑、可单测）。
//! 写盘用「临时文件 + rename」，中途失败不会留下半张图。

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use pinframe_core::export::{
    CivilTime, encode_for_format, encode_jpeg, encode_png, expand_filename,
};
use pinframe_platform::RawImage;

/// 保存 `image`，返回实际写出的路径。同名文件已存在时追加 `_2`、`_3`……
pub fn save_image(image: &RawImage, config: &crate::config::Config) -> Result<PathBuf> {
    let format = encode_for_format(&config.output.format);
    let dir = resolve_dir(&config.output.save_dir)?;
    fs::create_dir_all(&dir).with_context(|| format!("创建保存目录失败：{}", dir.display()))?;

    let name = expand_filename(&config.output.filename_template, local_time()?);
    let path = unique_path(&dir, &name, format);
    save_image_to(&path, image, config)?;
    Ok(path)
}

/// 对话框选定路径后落盘；扩展名决定编码格式。
pub fn save_image_to(path: &Path, image: &RawImage, config: &crate::config::Config) -> Result<()> {
    let format = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(encode_for_format)
        .unwrap_or_else(|| encode_for_format(&config.output.format));
    let bytes = if format == "jpg" {
        encode_jpeg(
            image.width,
            image.height,
            &image.rgba,
            config.output.jpg_quality,
        )
    } else {
        encode_png(image.width, image.height, &image.rgba)
    }
    .map_err(anyhow::Error::msg)?;

    let tmp = path.with_extension(format!("{format}.tmp"));
    fs::write(&tmp, &bytes).with_context(|| format!("写入临时文件失败：{}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("替换目标文件失败：{}", path.display()))?;
    Ok(())
}

/// 另存为对话框的默认文件名（含扩展名）。
pub fn suggested_name(config: &crate::config::Config) -> Result<String> {
    let format = encode_for_format(&config.output.format);
    let name = expand_filename(&config.output.filename_template, local_time()?);
    Ok(format!("{name}.{format}"))
}

/// `save_dir` 为空 = 系统图片目录下的 `Pinframe`（§9.6）。
fn resolve_dir(configured: &str) -> Result<PathBuf> {
    let configured = configured.trim();
    if !configured.is_empty() {
        return Ok(PathBuf::from(configured));
    }
    let dirs = directories::UserDirs::new().context("无法解析用户目录")?;
    let pictures = dirs
        .picture_dir()
        .map_or_else(|| dirs.home_dir().join("Pictures"), Path::to_path_buf);
    Ok(pictures.join("Pinframe"))
}

fn unique_path(dir: &Path, name: &str, format: &str) -> PathBuf {
    let first = dir.join(format!("{name}.{format}"));
    if !first.exists() {
        return first;
    }
    for index in 2..1000 {
        let candidate = dir.join(format!("{name}_{index}.{format}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    // 极端情况下用毫秒时间戳兜底，绝不覆盖已有截图。
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis())
        .unwrap_or(0);
    dir.join(format!("{name}_{stamp}.{format}"))
}

fn local_time() -> Result<CivilTime> {
    // 拿不到本地时区时退回 UTC：文件名只是排序/可读用途，不能因此失败。
    let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    Ok(CivilTime {
        year: now.year(),
        month: now.month() as u32,
        day: now.day() as u32,
        hour: now.hour() as u32,
        minute: now.minute() as u32,
        second: now.second() as u32,
    })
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
                "pinframe-save-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn image() -> RawImage {
        RawImage::from_rgba(2, 2, vec![255; 16]).unwrap()
    }

    #[test]
    fn saves_png_and_avoids_overwriting() {
        let dir = TempDir::new();
        let mut config = crate::config::Config::default();
        config.output.save_dir = dir.0.display().to_string();
        config.output.filename_template = "shot".into();
        config.output.format = "png".into();

        let first = save_image(&image(), &config).unwrap();
        let second = save_image(&image(), &config).unwrap();
        assert_eq!(first.file_name().unwrap(), "shot.png");
        assert_eq!(second.file_name().unwrap(), "shot_2.png");
        assert!(fs::read(&first).unwrap().starts_with(b"\x89PNG"));
    }

    #[test]
    fn saves_jpg_with_configured_quality() {
        let dir = TempDir::new();
        let mut config = crate::config::Config::default();
        config.output.save_dir = dir.0.display().to_string();
        config.output.filename_template = "shot".into();
        config.output.format = "jpg".into();
        config.output.jpg_quality = 80;

        let path = save_image(&image(), &config).unwrap();
        assert_eq!(path.extension().unwrap(), "jpg");
        assert_eq!(&fs::read(&path).unwrap()[..2], &[0xFF, 0xD8]);
    }

    #[test]
    fn empty_save_dir_falls_back_to_pictures() {
        let dir = resolve_dir("").unwrap();
        assert!(dir.ends_with("Pinframe"));
    }
}
