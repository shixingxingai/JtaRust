//! 导出：PNG / JPG 编码与文件名模板（OUT-02）。
//!
//! 纯函数、不碰文件系统：目录解析和写盘留在 `framepin-app`，
//! 这样编码与模板都能脱离桌面单测（§12.1）。

/// 本地时间的一份快照。不引 `chrono` 进 core：时间来源由调用方提供。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CivilTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

/// RGBA8 → PNG（无损，`ColorType::Rgba`）。
///
/// 长度不符直接拒绝：宁可报错，也不要按错的 stride 编码出一张乱图。
pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 || rgba.len() != width as usize * height as usize * 4 {
        return Err(format!(
            "PNG 输入尺寸不匹配：{width}x{height} 需要 {} 字节，实际 {}",
            width as usize * height as usize * 4,
            rgba.len()
        ));
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|err| format!("写 PNG 头失败：{err}"))?;
        writer
            .write_image_data(rgba)
            .map_err(|err| format!("写 PNG 数据失败：{err}"))?;
    }
    Ok(out)
}

/// RGBA8 → JPG（丢弃 alpha，质量 1~100）。
pub fn encode_jpeg(width: u32, height: u32, rgba: &[u8], quality: u8) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 || rgba.len() != width as usize * height as usize * 4 {
        return Err(format!(
            "JPG 输入尺寸不匹配：{width}x{height} 需要 {} 字节，实际 {}",
            width as usize * height as usize * 4,
            rgba.len()
        ));
    }
    let width = u16::try_from(width).map_err(|_| "JPG 宽度超过 65535".to_string())?;
    let height = u16::try_from(height).map_err(|_| "JPG 高度超过 65535".to_string())?;
    let quality = quality.clamp(1, 100);

    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, quality)
        .encode(rgba, width, height, jpeg_encoder::ColorType::Rgba)
        .map_err(|err| format!("JPG 编码失败：{err}"))?;
    Ok(out)
}

/// 把 `FramePin_{yyyyMMdd}_{HHmmss}` 这类模板展开成文件名（**不含扩展名**）。
///
/// 支持 `{yyyy}` `{MM}` `{dd}` `{HH}` `{mm}` `{ss}` 以及组合 `{yyyyMMdd}` `{HHmmss}`；
/// 不认识的占位符原样保留，避免把用户模板静默吃掉。
pub fn expand_filename(template: &str, time: CivilTime) -> String {
    let replacements = [
        (
            "{yyyyMMdd}",
            format!("{:04}{:02}{:02}", time.year, time.month, time.day),
        ),
        (
            "{HHmmss}",
            format!("{:02}{:02}{:02}", time.hour, time.minute, time.second),
        ),
        ("{yyyy}", format!("{:04}", time.year)),
        ("{MM}", format!("{:02}", time.month)),
        ("{dd}", format!("{:02}", time.day)),
        ("{HH}", format!("{:02}", time.hour)),
        ("{mm}", format!("{:02}", time.minute)),
        ("{ss}", format!("{:02}", time.second)),
    ];
    let mut name = template.to_owned();
    for (token, value) in replacements {
        name = name.replace(token, &value);
    }
    // 文件名不能带路径分隔符：模板来自配置，不信任它。
    let name: String = name
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect();
    let trimmed = name.trim().trim_matches('.').to_owned();
    if trimmed.is_empty() {
        format!(
            "FramePin_{:04}{:02}{:02}_{:02}{:02}{:02}",
            time.year, time.month, time.day, time.hour, time.minute, time.second
        )
    } else {
        trimmed
    }
}

/// 按 `[output] format` 选编码器；未知格式回退 PNG。
pub fn encode_for_format(format: &str) -> &'static str {
    match format.trim().to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "jpg",
        _ => "png",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time() -> CivilTime {
        CivilTime {
            year: 2026,
            month: 12,
            day: 6,
            hour: 9,
            minute: 5,
            second: 3,
        }
    }

    #[test]
    fn png_has_valid_signature_and_ihdr() {
        let rgba = vec![255u8; 4 * 4];
        let bytes = encode_png(2, 2, &rgba).unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&bytes[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 2);
        assert_eq!(u32::from_be_bytes(bytes[20..24].try_into().unwrap()), 2);
        assert_eq!(bytes[25], 6, "RGBA");
    }

    #[test]
    fn jpeg_has_soi_and_rejects_bad_length() {
        let rgba = vec![128u8; 8 * 8 * 4];
        let bytes = encode_jpeg(8, 8, &rgba, 90).unwrap();
        assert_eq!(&bytes[..2], &[0xFF, 0xD8], "JPEG SOI");
        assert!(encode_jpeg(8, 8, &rgba[..16], 90).is_err());
    }

    #[test]
    fn both_encoders_reject_zero_or_short_input() {
        assert!(encode_png(0, 1, &[]).is_err());
        assert!(encode_png(1, 1, &[0; 3]).is_err());
        assert!(encode_jpeg(1, 1, &[0; 3], 90).is_err());
    }

    #[test]
    fn template_expands_and_pads() {
        assert_eq!(
            expand_filename("FramePin_{yyyyMMdd}_{HHmmss}", time()),
            "FramePin_20261206_090503"
        );
        assert_eq!(
            expand_filename("{yyyy}-{MM}-{dd}_{HH}{mm}{ss}", time()),
            "2026-12-06_090503"
        );
    }

    #[test]
    fn template_keeps_unknown_tokens_and_strips_path_separators() {
        assert_eq!(expand_filename("shot_{unknown}", time()), "shot_{unknown}");
        assert_eq!(
            expand_filename("../a/b:c", time()),
            "_a_b_c",
            "前导点被去掉，避免生成隐藏文件或被当成相对路径"
        );
        assert_eq!(
            expand_filename("   ", time()),
            "FramePin_20261206_090503",
            "空模板回退到默认名"
        );
    }

    #[test]
    fn format_falls_back_to_png() {
        assert_eq!(encode_for_format("JPG"), "jpg");
        assert_eq!(encode_for_format("jpeg"), "jpg");
        assert_eq!(encode_for_format("webp"), "png");
    }
}
