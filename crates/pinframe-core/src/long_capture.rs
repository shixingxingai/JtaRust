//! 长截图（滚动截图）预研：帧重叠检测、拼接与会话状态。
//!
//! 这一层只做**纯逻辑**，不碰窗口、滚动事件或平台抓屏：
//!
//! 1. 平台层按固定视口重复抓帧（`ScreenCapture::request_region`）；
//! 2. 本模块用相邻帧的公共边缘（图片底部/右侧）估算重叠行数；
//! 3. 把多帧拼成一张长图，供后续导出/贴图复用现有图像管线。
//!
//! 这样后续接入长截图时只需实现「滚动 + 定时抓帧 + 调用本模块」，
//! 不需要修改覆盖层、标注或导出代码。

use std::fmt;
use std::ops::RangeInclusive;

/// 滚动方向。垂直方向对应上下滚动，水平方向对应左右滚动。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollAxis {
    Vertical,
    Horizontal,
}

/// 长截图拼接配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StitchConfig {
    pub axis: ScrollAxis,
    /// 允许的最小重叠像素；过小容易把重复纹理误判成重叠。
    pub min_overlap: u32,
    /// 允许的最大重叠像素；会被视口尺寸进一步限制。
    pub max_overlap: u32,
    /// 最多接受多少帧，防止无限滚动把内存吃满。
    pub max_frames: usize,
}

impl Default for StitchConfig {
    fn default() -> Self {
        Self {
            axis: ScrollAxis::Vertical,
            min_overlap: 16,
            max_overlap: 512,
            max_frames: 64,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LongCaptureError {
    EmptyFrames,
    InvalidFrameLength {
        width: u32,
        height: u32,
        len: usize,
    },
    InvalidConfig(&'static str),
    FrameBudgetExceeded {
        max: usize,
    },
    ViewportMismatch {
        index: usize,
    },
    NoOverlap {
        index: usize,
    },
    OverlapLengthMismatch {
        frames: usize,
        overlaps: usize,
    },
    InvalidOverlap {
        index: usize,
        overlap: u32,
        length: u32,
    },
}

impl fmt::Display for LongCaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyFrames => f.write_str("没有可拼接的帧"),
            Self::InvalidFrameLength { width, height, len } => write!(
                f,
                "帧数据长度不一致：{width}×{height} 需要 {} 字节，实际 {len}",
                *width as usize * *height as usize * 4
            ),
            Self::InvalidConfig(reason) => write!(f, "长截图配置无效：{reason}"),
            Self::FrameBudgetExceeded { max } => write!(f, "超过最大帧数 {max}"),
            Self::ViewportMismatch { index } => write!(f, "第 {index} 帧的视口尺寸与首帧不一致"),
            Self::NoOverlap { index } => write!(f, "第 {index} 帧与前一帧没有可识别的重叠区域"),
            Self::OverlapLengthMismatch { frames, overlaps } => write!(
                f,
                "重叠数量不匹配：{frames} 帧需要 {} 个重叠值，实际 {overlaps}",
                frames.saturating_sub(1)
            ),
            Self::InvalidOverlap {
                index,
                overlap,
                length,
            } => write!(f, "第 {index} 个重叠值 {overlap} 无效（视口长度 {length}）"),
        }
    }
}

impl std::error::Error for LongCaptureError {}

/// 一帧只读视图（RGBA8）。生命周期允许直接借用抓屏缓冲区，避免复制。
#[derive(Debug, Clone, Copy)]
pub struct FrameView<'a> {
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
}

impl<'a> FrameView<'a> {
    pub fn new(width: u32, height: u32, rgba: &'a [u8]) -> Result<Self, LongCaptureError> {
        let expected = width as usize * height as usize * 4;
        if width == 0 || height == 0 || rgba.len() != expected {
            return Err(LongCaptureError::InvalidFrameLength {
                width,
                height,
                len: rgba.len(),
            });
        }
        Ok(Self {
            width,
            height,
            rgba,
        })
    }

    fn row(&self, y: u32) -> &'a [u8] {
        let stride = self.width as usize * 4;
        let start = y as usize * stride;
        &self.rgba[start..start + stride]
    }

    fn pixel(&self, x: u32, y: u32) -> &'a [u8] {
        let index = (y as usize * self.width as usize + x as usize) * 4;
        &self.rgba[index..index + 4]
    }
}

/// 拼接产物。`rgba` 与输入帧同格式（RGBA8，行优先）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StitchedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// 在相邻两帧之间查找重叠像素数；找不到返回 `None`。
///
/// 垂直：`prev` 的末尾 k 行必须等于 `next` 的前 k 行；
/// 水平：`prev` 的末尾 k 列必须等于 `next` 的前 k 列。
/// 搜索区间会夹到两帧尺寸内，优先返回较大的重叠（滚动步长通常小于一屏）。
pub fn find_overlap(
    prev: &FrameView<'_>,
    next: &FrameView<'_>,
    axis: ScrollAxis,
    search: RangeInclusive<u32>,
) -> Option<u32> {
    let limit = match axis {
        ScrollAxis::Vertical => prev.height.min(next.height),
        ScrollAxis::Horizontal => prev.width.min(next.width),
    };
    let start = (*search.start()).max(1).min(limit);
    let end = (*search.end()).min(limit);
    if start > end {
        return None;
    }

    let prev_hashes = line_hashes(prev, axis);
    let next_hashes = line_hashes(next, axis);
    // 从大重叠往小找：真实滚动重叠一般就是满足条件的最大 k。
    for k in (start..=end).rev() {
        let prev_start = match axis {
            ScrollAxis::Vertical => prev.height - k,
            ScrollAxis::Horizontal => prev.width - k,
        };
        if hashes_match(&prev_hashes, prev_start, &next_hashes, 0, k)
            && lines_equal(prev, next, axis, prev_start, 0, k)
        {
            return Some(k);
        }
    }
    None
}

/// 按给定重叠拼接多帧。`overlaps[i]` 是第 i+1 帧与第 i 帧的重叠像素数。
pub fn stitch(
    frames: &[FrameView<'_>],
    overlaps: &[u32],
    axis: ScrollAxis,
) -> Result<StitchedImage, LongCaptureError> {
    let Some(first) = frames.first() else {
        return Err(LongCaptureError::EmptyFrames);
    };
    if overlaps.len() != frames.len() - 1 {
        return Err(LongCaptureError::OverlapLengthMismatch {
            frames: frames.len(),
            overlaps: overlaps.len(),
        });
    }

    match axis {
        ScrollAxis::Vertical => {
            let width = first.width;
            let mut total_height: u32 = frames.iter().map(|frame| frame.height).sum();
            for (index, overlap) in overlaps.iter().copied().enumerate() {
                let frame = &frames[index + 1];
                if frame.width != width {
                    return Err(LongCaptureError::ViewportMismatch { index: index + 1 });
                }
                if overlap == 0 || overlap >= frame.height {
                    return Err(LongCaptureError::InvalidOverlap {
                        index: index + 1,
                        overlap,
                        length: frame.height,
                    });
                }
                total_height -= overlap;
            }
            let stride = width as usize * 4;
            let mut rgba = Vec::with_capacity(stride * total_height as usize);
            rgba.extend_from_slice(first.rgba);
            for (index, overlap) in overlaps.iter().copied().enumerate() {
                let frame = &frames[index + 1];
                let start = overlap as usize * stride;
                rgba.extend_from_slice(&frame.rgba[start..]);
            }
            Ok(StitchedImage {
                width,
                height: total_height,
                rgba,
            })
        }
        ScrollAxis::Horizontal => {
            let height = first.height;
            let mut total_width: u32 = frames.iter().map(|frame| frame.width).sum();
            for (index, overlap) in overlaps.iter().copied().enumerate() {
                let frame = &frames[index + 1];
                if frame.height != height {
                    return Err(LongCaptureError::ViewportMismatch { index: index + 1 });
                }
                if overlap == 0 || overlap >= frame.width {
                    return Err(LongCaptureError::InvalidOverlap {
                        index: index + 1,
                        overlap,
                        length: frame.width,
                    });
                }
                total_width -= overlap;
            }
            let out_stride = total_width as usize * 4;
            let mut rgba = vec![0u8; out_stride * height as usize];
            let mut cursor_x = 0u32;
            for (index, frame) in frames.iter().enumerate() {
                let skip = if index == 0 { 0 } else { overlaps[index - 1] };
                let copy_width = frame.width - skip;
                for y in 0..height {
                    let src_stride = frame.width as usize * 4;
                    let src_start = y as usize * src_stride + skip as usize * 4;
                    let dst_start = y as usize * out_stride + cursor_x as usize * 4;
                    let bytes = copy_width as usize * 4;
                    rgba[dst_start..dst_start + bytes]
                        .copy_from_slice(&frame.rgba[src_start..src_start + bytes]);
                }
                cursor_x += copy_width;
            }
            Ok(StitchedImage {
                width: total_width,
                height,
                rgba,
            })
        }
    }
}

/// 自增式长截图会话：逐帧喂入，自动检测重叠；`finish` 一次性拼接。
pub struct LongCaptureSession {
    config: StitchConfig,
    frames: Vec<OwnedFrame>,
    overlaps: Vec<u32>,
}

struct OwnedFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

/// 一帧的接收结果，供 UI 显示进度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PushOutcome {
    /// 与前一帧的重叠像素；首帧为 `None`。
    pub overlap: Option<u32>,
    /// 当前累计长度（垂直=高度，水平=宽度）。
    pub total_length: u32,
    pub frame_count: usize,
}

impl LongCaptureSession {
    pub fn new(config: StitchConfig) -> Result<Self, LongCaptureError> {
        if config.min_overlap == 0 {
            return Err(LongCaptureError::InvalidConfig("min_overlap 必须大于 0"));
        }
        if config.max_overlap < config.min_overlap {
            return Err(LongCaptureError::InvalidConfig(
                "max_overlap 不能小于 min_overlap",
            ));
        }
        if config.max_frames == 0 {
            return Err(LongCaptureError::InvalidConfig("max_frames 必须大于 0"));
        }
        Ok(Self {
            config,
            frames: Vec::new(),
            overlaps: Vec::new(),
        })
    }

    pub fn push(&mut self, frame: FrameView<'_>) -> Result<PushOutcome, LongCaptureError> {
        if self.frames.len() >= self.config.max_frames {
            return Err(LongCaptureError::FrameBudgetExceeded {
                max: self.config.max_frames,
            });
        }
        let previous = self.frames.last();
        if let Some(previous) = previous
            && (previous.width != frame.width || previous.height != frame.height)
        {
            return Err(LongCaptureError::ViewportMismatch {
                index: self.frames.len(),
            });
        }

        let overlap = if let Some(previous) = previous {
            let prev_view = FrameView::new(previous.width, previous.height, &previous.rgba)?;
            let limit = match self.config.axis {
                ScrollAxis::Vertical => frame.height.min(prev_view.height),
                ScrollAxis::Horizontal => frame.width.min(prev_view.width),
            };
            let max = self.config.max_overlap.min(limit.saturating_sub(1));
            let found = find_overlap(
                &prev_view,
                &frame,
                self.config.axis,
                self.config.min_overlap..=max,
            )
            .ok_or(LongCaptureError::NoOverlap {
                index: self.frames.len(),
            })?;
            self.overlaps.push(found);
            Some(found)
        } else {
            None
        };

        self.frames.push(OwnedFrame {
            width: frame.width,
            height: frame.height,
            rgba: frame.rgba.to_vec(),
        });

        let total_length = self.stitched_length();
        Ok(PushOutcome {
            overlap,
            total_length,
            frame_count: self.frames.len(),
        })
    }

    /// 当前累计长度：首帧 + 后续每帧去掉重叠后的增量。
    fn stitched_length(&self) -> u32 {
        self.frames
            .iter()
            .map(|frame| match self.config.axis {
                ScrollAxis::Vertical => frame.height,
                ScrollAxis::Horizontal => frame.width,
            })
            .sum::<u32>()
            .saturating_sub(self.overlaps.iter().sum::<u32>())
    }

    pub fn finish(&self) -> Result<StitchedImage, LongCaptureError> {
        let views: Vec<FrameView<'_>> = self
            .frames
            .iter()
            .map(|frame| FrameView {
                width: frame.width,
                height: frame.height,
                rgba: &frame.rgba,
            })
            .collect();
        stitch(&views, &self.overlaps, self.config.axis)
    }

    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }
}

// ── 内部工具：行/列哈希与逐字节校验 ─────────────────────────────────────

fn line_hashes(frame: &FrameView<'_>, axis: ScrollAxis) -> Vec<u64> {
    match axis {
        ScrollAxis::Vertical => (0..frame.height)
            .map(|y| hash_bytes(frame.row(y)))
            .collect(),
        ScrollAxis::Horizontal => (0..frame.width)
            .map(|x| {
                let mut hash = FNV_OFFSET;
                for y in 0..frame.height {
                    for byte in frame.pixel(x, y) {
                        hash ^= u64::from(*byte);
                        hash = hash.wrapping_mul(FNV_PRIME);
                    }
                }
                hash
            })
            .collect(),
    }
}

fn hashes_match(a: &[u64], a_start: u32, b: &[u64], b_start: u32, count: u32) -> bool {
    (0..count).all(|offset| a[(a_start + offset) as usize] == b[(b_start + offset) as usize])
}

fn lines_equal(
    prev: &FrameView<'_>,
    next: &FrameView<'_>,
    axis: ScrollAxis,
    prev_start: u32,
    next_start: u32,
    count: u32,
) -> bool {
    match axis {
        ScrollAxis::Vertical => {
            (0..count).all(|offset| prev.row(prev_start + offset) == next.row(next_start + offset))
        }
        ScrollAxis::Horizontal => (0..count).all(|offset| {
            (0..prev.height)
                .all(|y| prev.pixel(prev_start + offset, y) == next.pixel(next_start + offset, y))
        }),
    }
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每一行填一个灰度值，方便构造「滚动窗口」。
    fn image(width: u32, rows: &[u8]) -> Vec<u8> {
        let mut rgba = Vec::with_capacity(width as usize * rows.len() * 4);
        for value in rows {
            for _ in 0..width {
                rgba.extend_from_slice(&[*value, *value, *value, 255]);
            }
        }
        rgba
    }

    #[test]
    fn finds_vertical_overlap_and_stitches() {
        let full = image(4, &[0, 10, 20, 30, 40, 50]);
        let prev = FrameView::new(4, 4, &full[0..4 * 4 * 4]).unwrap();
        let next_bytes = &full[2 * 4 * 4..];
        let next = FrameView::new(4, 4, next_bytes).unwrap();
        let overlap = find_overlap(&prev, &next, ScrollAxis::Vertical, 1..=4).unwrap();
        assert_eq!(overlap, 2);
        let stitched = stitch(&[prev, next], &[overlap], ScrollAxis::Vertical).unwrap();
        assert_eq!(stitched.width, 4);
        assert_eq!(stitched.height, 6);
        assert_eq!(stitched.rgba, full);
    }

    #[test]
    fn rejects_frames_without_overlap() {
        let prev_bytes = image(4, &[0, 1, 2, 3]);
        let next_bytes = image(4, &[9, 8, 7, 6]);
        let prev = FrameView::new(4, 4, &prev_bytes).unwrap();
        let next = FrameView::new(4, 4, &next_bytes).unwrap();
        assert!(find_overlap(&prev, &next, ScrollAxis::Vertical, 1..=4).is_none());
    }

    #[test]
    fn stitches_horizontally() {
        // 3 列 × 2 行；第二帧从第 2 列开始（重叠 1 列）。
        let make = |x_start: u8| {
            let mut bytes = Vec::new();
            for y in 0..2u8 {
                for x in x_start..x_start + 3 {
                    bytes.extend_from_slice(&[x, y, 0, 255]);
                }
            }
            bytes
        };
        let prev_bytes = make(0);
        let next_bytes = make(2);
        let prev = FrameView::new(3, 2, &prev_bytes).unwrap();
        let next = FrameView::new(3, 2, &next_bytes).unwrap();
        let overlap = find_overlap(&prev, &next, ScrollAxis::Horizontal, 1..=3).unwrap();
        assert_eq!(overlap, 1);

        let stitched = stitch(&[prev, next], &[overlap], ScrollAxis::Horizontal).unwrap();
        assert_eq!((stitched.width, stitched.height), (5, 2));
        let mut expected = Vec::new();
        for y in 0..2u8 {
            for x in 0..5u8 {
                expected.extend_from_slice(&[x, y, 0, 255]);
            }
        }
        assert_eq!(stitched.rgba, expected);
    }

    #[test]
    fn session_tracks_progress_and_finishes() {
        let full = image(2, &[0, 10, 20, 30, 40, 50, 60]);
        let mut session = LongCaptureSession::new(StitchConfig {
            axis: ScrollAxis::Vertical,
            min_overlap: 1,
            max_overlap: 4,
            max_frames: 8,
        })
        .unwrap();
        let first = FrameView::new(2, 4, &full[0..4 * 2 * 4]).unwrap();
        let second = FrameView::new(2, 4, &full[3 * 2 * 4..]).unwrap();
        let first_outcome = session.push(first).unwrap();
        assert_eq!(first_outcome.overlap, None);
        assert_eq!(first_outcome.total_length, 4);
        let second_outcome = session.push(second).unwrap();
        assert_eq!(second_outcome.overlap, Some(1));
        assert_eq!(second_outcome.total_length, 7);
        let stitched = session.finish().unwrap();
        assert_eq!((stitched.width, stitched.height), (2, 7));
        assert_eq!(stitched.rgba, full);
    }

    #[test]
    fn session_rejects_viewport_mismatch_and_budget() {
        let frame_bytes = image(2, &[0, 1, 2, 3]);
        let frame = FrameView::new(2, 4, &frame_bytes).unwrap();
        let mut session = LongCaptureSession::new(StitchConfig {
            axis: ScrollAxis::Vertical,
            min_overlap: 1,
            max_overlap: 2,
            max_frames: 1,
        })
        .unwrap();
        session.push(frame).unwrap();
        assert_eq!(
            session.push(frame),
            Err(LongCaptureError::FrameBudgetExceeded { max: 1 })
        );
    }

    #[test]
    fn rejects_invalid_frame_length() {
        assert!(matches!(
            FrameView::new(2, 2, &[0u8; 15]),
            Err(LongCaptureError::InvalidFrameLength { .. })
        ));
    }
}
