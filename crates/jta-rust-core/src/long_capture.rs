//! 长截图（滚动截图）：重叠检测、固定元素处理、增量拼接与会话状态。
//!
//! 这一层只做**纯逻辑**，不碰窗口、滚动事件或平台抓屏：
//!
//! 1. 平台层按固定视口重复抓帧（`ScreenCapture::request_region`）；
//! 2. 本模块用相邻帧的公共边缘估算滚动距离，并按行/列增量拼进输出缓冲；
//! 3. 固定导航栏、底栏、悬浮按钮等「滚动时位置不变」的元素只保留一次，
//!    避免拼接处出现重复元素；固定元素遮挡掉的内容无法凭空恢复，会被跳过；
//! 4. 输出缓冲带像素预算，超长页面不会一次性把所有帧留在内存里。
//!
//! 会话是**流式**的：每帧只保留上一帧用于重叠检测，输出直接追加到一张长图里，
//! 内存占用约为「一张长图 + 两帧」，而不是「所有帧 + 一张长图」。
//!
//! 拼接失败（找不到重叠、画面没有滚动、超出预算）都返回明确错误，
//! 调用方可以保留已完成的部分继续导出，不会产生半截乱图。

use std::collections::HashMap;
use std::fmt;
use std::ops::RangeInclusive;
use std::sync::Arc;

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
    /// 最多接受多少帧，防止无限滚动把 CPU/内存吃满。
    pub max_frames: usize,
    /// 有效画面右边缘（垂直）/下边缘（水平）要裁掉的像素，用于排除滚动条。
    pub trim_edge: u32,
    /// 输出 RGBA 字节预算；`0` 表示不限制（不建议）。
    pub max_output_bytes: usize,
}

impl Default for StitchConfig {
    fn default() -> Self {
        Self {
            axis: ScrollAxis::Vertical,
            min_overlap: 16,
            max_overlap: 8192,
            max_frames: 100,
            trim_edge: 0,
            max_output_bytes: 384 * 1024 * 1024,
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
    /// 相邻帧没有可识别的重叠：通常意味着已经滚到底，或滚动步长过大。
    NoOverlap {
        index: usize,
    },
    /// 相邻帧几乎没有变化：已经到底，或目标窗口不响应滚轮。
    NoScroll {
        index: usize,
    },
    /// 继续拼接会超出输出像素预算。
    MemoryBudgetExceeded {
        needed: usize,
        max: usize,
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
    AlreadyFinished,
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
            Self::NoOverlap { index } => {
                write!(f, "第 {index} 帧与前一帧没有可识别的重叠区域")
            }
            Self::NoScroll { index } => write!(f, "第 {index} 帧与前一帧相比没有滚动"),
            Self::MemoryBudgetExceeded { needed, max } => {
                write!(f, "长图需要 {needed} 字节，超过内存预算 {max} 字节")
            }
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
            Self::AlreadyFinished => f.write_str("长截图会话已经结束"),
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

    fn stride(&self) -> usize {
        self.width as usize * 4
    }

    fn row(&self, y: u32) -> &'a [u8] {
        let start = y as usize * self.stride();
        &self.rgba[start..start + self.stride()]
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

impl StitchedImage {
    /// 转成平台层可直接使用的像素数据，避免调用方再拷贝一次。
    pub fn into_parts(self) -> (u32, u32, Vec<u8>) {
        (self.width, self.height, self.rgba)
    }
}

/// 一帧的接收结果，供 UI 显示进度与自适应滚动。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PushOutcome {
    /// 与前一帧的重叠像素；首帧为 `None`。
    pub overlap: Option<u32>,
    /// 本次实际滚动的像素数（垂直=行，水平=列）；首帧为 0。
    pub step: u32,
    /// 本帧真正追加到长图的像素数（已扣掉重叠与固定元素）。
    pub added: u32,
    /// 当前累计长度（垂直=高度，水平=宽度）。
    pub total_length: u32,
    pub frame_count: usize,
}

/// 在相邻两帧之间查找重叠像素数；找不到返回 `None`。
///
/// 垂直：`prev` 的末尾 k 行必须等于 `next` 的前 k 行；
/// 水平：`prev` 的末尾 k 列必须等于 `next` 的前 k 列。
/// 先用行/列哈希做「锚点投票」估算滚动距离，再逐字节复核；
/// 内容太平凡（大量相同行）时退回 KMP 精确匹配。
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

    let cross = match axis {
        ScrollAxis::Vertical => prev.width.min(next.width),
        ScrollAxis::Horizontal => prev.height.min(next.height),
    };
    let prev_hashes = line_signatures(prev, axis, cross);
    let next_hashes = line_signatures(next, axis, cross);
    let len = prev_hashes.len().min(next_hashes.len()) as u32;
    if len == 0 {
        return None;
    }
    let min_step = len.saturating_sub(end).max(1);
    let max_step = len.saturating_sub(start);
    let prev_hashes = &prev_hashes[..len as usize];
    let next_hashes = &next_hashes[..len as usize];

    let step = match_scroll(
        prev,
        next,
        axis,
        cross,
        &[],
        prev_hashes,
        next_hashes,
        &[],
        min_step,
        max_step,
    )?;
    Some(len - step)
}

/// 按给定重叠拼接多帧。`overlaps[i]` 是第 i+1 帧与第 i 帧的重叠像素数。
///
/// 这是无固定元素、无裁剪的简单版本；需要处理导航栏/悬浮元素时使用
/// [`LongCaptureSession`]。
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

/// 流式长截图会话：逐帧喂入，自动检测滚动距离、固定元素与内存预算。
///
/// 输出在内部增量生长，只保留上一帧用于重叠检测；`finish` 把成品一次性交出去。
pub struct LongCaptureSession {
    config: StitchConfig,
    frame_width: u32,
    frame_height: u32,
    /// 有效横轴长度（垂直=宽度，水平=高度），已扣掉滚动条。
    cross: u32,
    output: Vec<u8>,
    previous: Option<Arc<OwnedFrame>>,
    pending_first: Option<Arc<OwnedFrame>>,
    overlaps: Vec<u32>,
    frames: usize,
    total_lines: u32,
    /// 最后一次成功拼接时检测到的底部（右侧）固定栏高度。
    last_bottom_band: u32,
    committed: bool,
    finished: bool,
}

struct OwnedFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl OwnedFrame {
    fn view(&self) -> FrameView<'_> {
        FrameView {
            width: self.width,
            height: self.height,
            rgba: &self.rgba,
        }
    }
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
            frame_width: 0,
            frame_height: 0,
            cross: 0,
            output: Vec::new(),
            previous: None,
            pending_first: None,
            overlaps: Vec::new(),
            frames: 0,
            total_lines: 0,
            last_bottom_band: 0,
            committed: false,
            finished: false,
        })
    }

    pub fn push(&mut self, frame: FrameView<'_>) -> Result<PushOutcome, LongCaptureError> {
        if self.finished {
            return Err(LongCaptureError::AlreadyFinished);
        }
        if self.frames >= self.config.max_frames {
            return Err(LongCaptureError::FrameBudgetExceeded {
                max: self.config.max_frames,
            });
        }

        if self.frames == 0 {
            return self.push_first(frame);
        }

        let previous = self
            .previous
            .as_ref()
            .expect("非首帧一定保留上一帧")
            .clone();
        if previous.width != frame.width || previous.height != frame.height {
            return Err(LongCaptureError::ViewportMismatch { index: self.frames });
        }
        let prev = previous.view();

        let lines = line_count(&frame, self.config.axis);
        if lines < 2 {
            return Err(LongCaptureError::NoScroll { index: self.frames });
        }
        if frames_essentially_same(&prev, &frame, self.config.axis, self.cross) {
            return Err(LongCaptureError::NoScroll { index: self.frames });
        }

        let analysis = analyze_static(&prev, &frame, self.config.axis, self.cross);
        let prev_hashes = line_signatures(&prev, self.config.axis, self.cross);
        let next_hashes = line_signatures(&frame, self.config.axis, self.cross);

        let changed = prev_hashes
            .iter()
            .zip(next_hashes.iter())
            .filter(|(a, b)| a != b)
            .count();
        if changed < (lines as usize / 200).max(2) {
            return Err(LongCaptureError::NoScroll { index: self.frames });
        }

        let min_step = lines
            .saturating_sub(self.config.max_overlap.min(lines.saturating_sub(1)))
            .max(1);
        let max_step = lines
            .saturating_sub(self.config.min_overlap)
            .min(lines.saturating_sub(1))
            .max(1);
        if min_step > max_step {
            return Err(LongCaptureError::NoOverlap { index: self.frames });
        }
        let step = match_scroll(
            &prev,
            &frame,
            self.config.axis,
            self.cross,
            &analysis.masked_bands,
            &prev_hashes,
            &next_hashes,
            &analysis.rects,
            min_step,
            max_step,
        )
        .ok_or(LongCaptureError::NoOverlap { index: self.frames })?;
        let overlap = lines.saturating_sub(step);

        let bottom_band = analysis
            .removable_bands
            .iter()
            .find(|band| band.end == lines)
            .map(|band| band.len())
            .unwrap_or(0);
        let content_end = lines.saturating_sub(bottom_band);
        let append_start = content_end.saturating_sub(step);

        // 先算要追加多少行：固定带（除顶部已保留的以外）会被跳过。
        let mut to_append = Vec::new();
        for y in append_start..content_end {
            if analysis.removable_bands.iter().any(|band| band.contains(y)) {
                continue;
            }
            to_append.push(y);
        }
        let line_bytes = self.cross as usize * 4;
        let added = to_append.len() as u32;
        // 首帧要整屏拷进来（固定带按规则取舍），预算必须把这段也算上。
        let commit_bytes = if self.committed {
            0
        } else {
            let first = self.pending_first.as_ref().expect("首帧一定已缓存");
            let view = first.view();
            let first_lines = line_count(&view, self.config.axis);
            let kept = (0..first_lines)
                .filter(|y| {
                    let in_band = analysis
                        .removable_bands
                        .iter()
                        .any(|band| band.contains(*y));
                    !in_band
                        || analysis
                            .removable_bands
                            .iter()
                            .any(|band| band.start == 0 && band.contains(*y))
                })
                .count();
            kept * line_bytes
        };
        let needed = self
            .output
            .len()
            .saturating_add(commit_bytes)
            .saturating_add(to_append.len() * line_bytes);
        if self.config.max_output_bytes > 0 && needed > self.config.max_output_bytes {
            return Err(LongCaptureError::MemoryBudgetExceeded {
                needed,
                max: self.config.max_output_bytes,
            });
        }

        if !self.committed {
            let first = self.pending_first.take().expect("首帧一定已缓存");
            let first_lines = line_count(&first.view(), self.config.axis);
            let mut out = Vec::with_capacity(needed);
            for y in 0..first_lines {
                let keep_top = analysis
                    .removable_bands
                    .iter()
                    .any(|band| band.start == 0 && band.contains(y));
                if !keep_top && analysis.removable_bands.iter().any(|band| band.contains(y)) {
                    continue;
                }
                append_line(
                    &first.view(),
                    y,
                    self.config.axis,
                    self.cross,
                    None,
                    &mut out,
                );
            }
            self.output = out;
            self.committed = true;
        }

        for y in &to_append {
            append_line(
                &frame,
                *y,
                self.config.axis,
                self.cross,
                Some(&analysis.rects),
                &mut self.output,
            );
        }

        self.previous = Some(Arc::new(OwnedFrame {
            width: frame.width,
            height: frame.height,
            rgba: frame.rgba.to_vec(),
        }));
        self.pending_first = None;
        self.frames += 1;
        self.overlaps.push(overlap);
        self.last_bottom_band = bottom_band;
        self.total_lines = (self.output.len() / line_bytes) as u32;

        Ok(PushOutcome {
            overlap: Some(overlap),
            step,
            added,
            total_length: self.total_lines,
            frame_count: self.frames,
        })
    }

    fn push_first(&mut self, frame: FrameView<'_>) -> Result<PushOutcome, LongCaptureError> {
        self.frame_width = frame.width;
        self.frame_height = frame.height;
        let raw_cross = match self.config.axis {
            ScrollAxis::Vertical => frame.width,
            ScrollAxis::Horizontal => frame.height,
        };
        let cross = raw_cross.saturating_sub(self.config.trim_edge);
        if cross == 0 {
            return Err(LongCaptureError::InvalidConfig(
                "trim_edge 不能吃掉整个视口",
            ));
        }
        self.cross = cross;

        let lines = line_count(&frame, self.config.axis);
        let line_bytes = cross as usize * 4;
        let needed = lines as usize * line_bytes;
        if self.config.max_output_bytes > 0 && needed > self.config.max_output_bytes {
            return Err(LongCaptureError::MemoryBudgetExceeded {
                needed,
                max: self.config.max_output_bytes,
            });
        }

        let owned = Arc::new(OwnedFrame {
            width: frame.width,
            height: frame.height,
            rgba: frame.rgba.to_vec(),
        });
        self.previous = Some(owned.clone());
        self.pending_first = Some(owned);
        self.frames = 1;
        self.total_lines = lines;
        Ok(PushOutcome {
            overlap: None,
            step: 0,
            added: lines,
            total_length: lines,
            frame_count: 1,
        })
    }

    /// 结束采集并取出成品。只有首帧时输出等于当前视口（保留固定元素）。
    pub fn finish(&mut self) -> Result<StitchedImage, LongCaptureError> {
        if self.finished {
            return Err(LongCaptureError::AlreadyFinished);
        }
        self.finished = true;
        if self.frames == 0 {
            return Err(LongCaptureError::EmptyFrames);
        }

        let line_bytes = self.cross as usize * 4;
        if !self.committed {
            let first = self
                .pending_first
                .as_ref()
                .or(self.previous.as_ref())
                .expect("首帧一定已缓存")
                .clone();
            let view = first.view();
            let lines = line_count(&view, self.config.axis);
            let needed = lines as usize * line_bytes;
            if self.config.max_output_bytes > 0 && needed > self.config.max_output_bytes {
                return Err(LongCaptureError::MemoryBudgetExceeded {
                    needed,
                    max: self.config.max_output_bytes,
                });
            }
            self.output.clear();
            self.output.reserve(needed);
            for y in 0..lines {
                append_line(
                    &view,
                    y,
                    self.config.axis,
                    self.cross,
                    None,
                    &mut self.output,
                );
            }
            self.total_lines = lines;
        } else if self.last_bottom_band > 0 {
            let Some(last) = self.previous.as_ref() else {
                return Err(LongCaptureError::EmptyFrames);
            };
            let view = last.view();
            let lines = line_count(&view, self.config.axis);
            let start = lines.saturating_sub(self.last_bottom_band);
            let extra = (lines - start) as usize * line_bytes;
            let needed = self.output.len().saturating_add(extra);
            if self.config.max_output_bytes == 0 || needed <= self.config.max_output_bytes {
                for y in start..lines {
                    append_line(
                        &view,
                        y,
                        self.config.axis,
                        self.cross,
                        Some(&[]),
                        &mut self.output,
                    );
                }
                self.total_lines = (self.output.len() / line_bytes) as u32;
            }
        }

        match self.config.axis {
            ScrollAxis::Vertical => Ok(StitchedImage {
                width: self.cross,
                height: self.total_lines,
                rgba: std::mem::take(&mut self.output),
            }),
            ScrollAxis::Horizontal => {
                let columns = self.total_lines;
                let rows = self.cross;
                let mut rgba = vec![0u8; columns as usize * rows as usize * 4];
                for column in 0..columns as usize {
                    let src = &self.output[column * rows as usize * 4..];
                    for y in 0..rows as usize {
                        let dst = (y * columns as usize + column) * 4;
                        rgba[dst..dst + 4].copy_from_slice(&src[y * 4..y * 4 + 4]);
                    }
                }
                Ok(StitchedImage {
                    width: columns,
                    height: rows,
                    rgba,
                })
            }
        }
    }

    pub fn frame_count(&self) -> usize {
        self.frames
    }

    /// 是否已经拼接了至少两帧。UI 可据此提示「未检测到滚动」。
    pub fn is_committed(&self) -> bool {
        self.committed
    }

    pub fn total_length(&self) -> u32 {
        self.total_lines
    }
}

// ── 帧内行/列访问 ──────────────────────────────────────────────────────

fn line_count(frame: &FrameView<'_>, axis: ScrollAxis) -> u32 {
    match axis {
        ScrollAxis::Vertical => frame.height,
        ScrollAxis::Horizontal => frame.width,
    }
}

/// 一行的「细节强度」：相邻采样像素的最大通道差。
///
/// 用于区分真正的 UI 元素（文字/图标/边框）和纯色/平滑渐变背景：
/// 后者即使位置固定也不该被当成悬浮控件删掉。
fn line_detail_full(frame: &FrameView<'_>, axis: ScrollAxis, index: u32) -> u8 {
    match axis {
        ScrollAxis::Vertical => {
            let row = frame.row(index);
            detail_across(row, frame.width as usize)
        }
        ScrollAxis::Horizontal => {
            let mut detail = 0u8;
            for y in 0..frame.height.saturating_sub(1) {
                detail = detail.max(pixel_diff(frame.pixel(index, y), frame.pixel(index, y + 1)));
                if detail == u8::MAX {
                    break;
                }
            }
            detail
        }
    }
}

fn detail_across(bytes: &[u8], pixels: usize) -> u8 {
    let mut detail = 0u8;
    for x in 0..pixels.saturating_sub(1) {
        detail = detail.max(pixel_diff(
            &bytes[x * 4..x * 4 + 4],
            &bytes[(x + 1) * 4..(x + 1) * 4 + 4],
        ));
        if detail == u8::MAX {
            break;
        }
    }
    detail
}

fn pixel_diff(a: &[u8], b: &[u8]) -> u8 {
    let mut diff = 0u8;
    for channel in 0..3 {
        diff = diff.max(a[channel].abs_diff(b[channel]));
    }
    diff
}

fn frames_essentially_same(
    prev: &FrameView<'_>,
    next: &FrameView<'_>,
    axis: ScrollAxis,
    cross: u32,
) -> bool {
    let lines = line_count(prev, axis);
    if lines != line_count(next, axis) {
        return false;
    }
    let tolerance = (lines / 500).max(2);
    let mut changed = 0u32;
    for index in 0..lines {
        if line_hash_effective(prev, axis, index, cross)
            != line_hash_effective(next, axis, index, cross)
        {
            changed += 1;
            if changed > tolerance {
                return false;
            }
        }
    }
    true
}

// ── 固定元素分析 ───────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Band {
    start: u32,
    end: u32,
}

impl Band {
    fn len(self) -> u32 {
        self.end.saturating_sub(self.start)
    }

    fn contains(self, line: u32) -> bool {
        line >= self.start && line < self.end
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PixelRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl PixelRect {
    fn right(self) -> u32 {
        self.x.saturating_add(self.width)
    }

    fn bottom(self) -> u32 {
        self.y.saturating_add(self.height)
    }

    fn covers_line(self, line: u32) -> bool {
        line >= self.y && line < self.bottom()
    }

    fn area(self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    fn contains(self, other: Self) -> bool {
        other.x >= self.x
            && other.y >= self.y
            && other.right() <= self.right()
            && other.bottom() <= self.bottom()
    }
}

#[derive(Debug, Default)]
struct StaticAnalysis {
    /// 所有在同一位置完全相同的行/列。重叠匹配时屏蔽它们，
    /// 避免固定栏里的空白行干扰滚动距离计算。
    masked_bands: Vec<Band>,
    /// 带细节的固定带：导航栏、底栏、整宽悬浮条等，输出时只保留一次。
    removable_bands: Vec<Band>,
    /// 局部悬浮控件（按钮/浮窗），追加新内容时抹掉重复出现的那一份。
    rects: Vec<PixelRect>,
}

const DETAIL_MIN: u8 = 24;
/// 固定带内「有明显细节」的横向像素占比下限。
///
/// 滚动内容里偶然对齐的背景带几乎整行同色，只有一两个边缘像素不同，
/// 占比远低于这个值；导航栏/底栏的文字、按钮会覆盖足够多的位置。
const FIXED_BAND_COVERAGE: f32 = 0.02;
/// 锚点只要求「不是纯色」，门槛低于固定元素：文字抗锯齿、浅色背景都有细微变化。
const ANCHOR_DETAIL_MIN: u8 = 4;
const TILE: u32 = 8;
/// 悬浮控件的静态瓦片在纵向至少连续这么多格才有效。
/// 滚动内容偶然对齐形成的薄静态带通常只有 1~2 格高，会被剔除。
const MIN_STATIC_RUN_TILES: u32 = 3;
const MAX_ANCHOR_FREQ: usize = 8;
const MAX_RECTS: usize = 16;

fn analyze_static(
    prev: &FrameView<'_>,
    next: &FrameView<'_>,
    axis: ScrollAxis,
    cross: u32,
) -> StaticAnalysis {
    let lines = line_count(prev, axis);
    let mut flags = vec![false; lines as usize];
    for index in 0..lines {
        flags[index as usize] = line_hash_effective(prev, axis, index, cross)
            == line_hash_effective(next, axis, index, cross)
            && line_eq_effective(prev, next, axis, index, index, cross, &[]);
    }
    let masked_bands = group_bands(&flags);
    // 固定栏/底栏贴在视口边缘；滚动内容里偶然对齐的背景带出现在中间，
    // 即使带上悬浮按钮的细节也不应当成固定元素删除，否则会压缩行距。
    let removable_bands: Vec<Band> = masked_bands
        .iter()
        .copied()
        .filter(|band| {
            band.len() >= 2
                && (band.start == 0 || band.end == lines)
                && band_detail_coverage(prev, axis, *band, cross) >= FIXED_BAND_COVERAGE
        })
        .collect();
    // 只跳过真正的固定带（有细节的导航栏/底栏）；滚动内容里偶然对齐的
    // 整行像素也会形成 masked band，若按它跳过瓦片，会把悬浮控件切成
    // 几段，导致后续帧里控件重复出现。
    let rects = if axis == ScrollAxis::Vertical {
        detect_floating_rects(prev, next, cross, &removable_bands)
    } else {
        Vec::new()
    };
    StaticAnalysis {
        masked_bands,
        removable_bands,
        rects,
    }
}

fn group_bands(flags: &[bool]) -> Vec<Band> {
    let mut bands = Vec::new();
    let mut start = None;
    for (index, flag) in flags.iter().copied().enumerate() {
        match (flag, start) {
            (true, None) => start = Some(index as u32),
            (false, Some(begin)) => {
                bands.push(Band {
                    start: begin,
                    end: index as u32,
                });
                start = None;
            }
            _ => {}
        }
    }
    if let Some(begin) = start {
        bands.push(Band {
            start: begin,
            end: flags.len() as u32,
        });
    }
    bands
}

/// 固定带里「相邻像素差达到 [`DETAIL_MIN`]」的位置占比。
fn band_detail_coverage(frame: &FrameView<'_>, axis: ScrollAxis, band: Band, cross: u32) -> f32 {
    let step = ((band.len() / 8).max(1)) as usize;
    let mut total = 0u64;
    let mut detailed = 0u64;
    for line in (band.start..band.end).step_by(step) {
        match axis {
            ScrollAxis::Vertical => {
                let row = &frame.row(line)[..cross as usize * 4];
                for x in 0..cross.saturating_sub(1) as usize {
                    let offset = x * 4;
                    if pixel_diff(&row[offset..offset + 4], &row[offset + 4..offset + 8])
                        >= DETAIL_MIN
                    {
                        detailed += 1;
                    }
                    total += 1;
                }
            }
            ScrollAxis::Horizontal => {
                for y in 0..cross.saturating_sub(1) {
                    if pixel_diff(frame.pixel(line, y), frame.pixel(line, y + 1)) >= DETAIL_MIN {
                        detailed += 1;
                    }
                    total += 1;
                }
            }
        }
    }
    if total == 0 {
        0.0
    } else {
        detailed as f32 / total as f32
    }
}

/// 用 8×8 瓦片找「滚动时完全不动」的局部悬浮控件。
///
/// 细节瓦片（文字/图标）只作为种子；随后沿「同位置完全一致」的瓦片向外扩张，
/// 这样能覆盖悬浮按钮的纯色背景（纯色瓦片本身没有细节，不能单独作为种子）。
///
/// 滚动内容里偶尔会有整行/整块像素恰好与上一帧相同（等距背景条纹、纯色
/// 间隔带），它们会形成横贯视口的薄静态带。这里要求静态瓦片在纵向至少
/// 连续 [`MIN_STATIC_RUN_TILES`] 个瓦片，把这类薄带剔除，避免悬浮控件
/// 与背景带连成一片后判定失效。
fn detect_floating_rects(
    prev: &FrameView<'_>,
    next: &FrameView<'_>,
    cross: u32,
    fixed_bands: &[Band],
) -> Vec<PixelRect> {
    let width = cross;
    let height = prev.height;
    if width < TILE * 4 || height < TILE * 4 {
        return Vec::new();
    }
    let cols = width.div_ceil(TILE);
    let rows = height.div_ceil(TILE);
    let mut static_tiles = vec![false; (cols * rows) as usize];
    let mut detailed_tiles = vec![false; (cols * rows) as usize];

    for row in 0..rows {
        let y0 = row * TILE;
        let y1 = (y0 + TILE).min(height);
        if y0 < height / 2 {
            continue;
        }
        if fixed_bands
            .iter()
            .any(|band| y0 >= band.start && y1 <= band.end)
        {
            continue;
        }
        for col in 0..cols {
            let x0 = col * TILE;
            let x1 = (x0 + TILE).min(width);
            let index = (row * cols + col) as usize;
            if tile_is_static(prev, next, x0, y0, x1, y1) {
                static_tiles[index] = true;
                detailed_tiles[index] = tile_has_detail(prev, x0, y0, x1, y1);
            }
        }
    }
    let static_tiles = vertical_run_support(&static_tiles, cols, rows);

    // 1) 细节瓦片连通块作为种子。
    let mut seed_tiles = vec![false; static_tiles.len()];
    for (index, seed) in seed_tiles.iter_mut().enumerate() {
        *seed = detailed_tiles[index] && static_tiles[index];
    }
    let mut seeds = Vec::new();
    let mut seed_visited = vec![false; seed_tiles.len()];
    for row in 0..rows {
        for col in 0..cols {
            let index = (row * cols + col) as usize;
            if !seed_tiles[index] || seed_visited[index] {
                continue;
            }
            let (min_col, max_col, min_row, max_row) =
                flood_tiles(&seed_tiles, &mut seed_visited, cols, rows, col, row);
            if max_col - min_col + 1 >= 2 && max_row - min_row + 1 >= 2 {
                seeds.push((min_col, max_col, min_row, max_row));
            }
            if seeds.len() >= 32 {
                break;
            }
        }
    }

    // 2) 从每个种子沿静态瓦片扩张，覆盖悬浮控件的纯色背景。
    let mut rects = Vec::new();
    for (min_col, max_col, min_row, max_row) in seeds {
        let mut visited = vec![false; static_tiles.len()];
        let (x0, x1, y0, y1) =
            flood_tiles(&static_tiles, &mut visited, cols, rows, min_col, min_row);
        let mut rect = tile_rect(x0, x1, y0, y1, width, height);
        // 扩张过大说明连到了整块静态背景：退回种子 + 3 瓦片边距，避免误伤正文。
        if rect.width * 5 > width * 3 || rect.height * 5 > height * 3 {
            let margin = 3;
            rect = tile_rect(
                min_col.saturating_sub(margin),
                (max_col + margin + 1).min(cols - 1),
                min_row.saturating_sub(margin),
                (max_row + margin + 1).min(rows - 1),
                width,
                height,
            );
        }
        if rect.width < TILE * 2 || rect.height < TILE * 2 {
            continue;
        }
        // 边缘瓦片混合了控件和滚动内容，无法满足「完全静止」，判定出的
        // 矩形通常比控件小一圈；向外扩一个瓦片，抹掉重复出现时的细边。
        rects.push(expand_rect(rect, TILE, width, height));
    }

    rects.sort_by_key(|rect| std::cmp::Reverse(rect.area()));
    let mut filtered: Vec<PixelRect> = Vec::new();
    for rect in rects {
        if filtered.iter().all(|kept| !kept.contains(rect)) {
            filtered.push(rect);
        }
    }
    filtered.truncate(MAX_RECTS);
    filtered
}

fn tile_rect(
    min_col: u32,
    max_col: u32,
    min_row: u32,
    max_row: u32,
    width: u32,
    height: u32,
) -> PixelRect {
    let x = min_col * TILE;
    let y = min_row * TILE;
    PixelRect {
        x,
        y,
        width: ((max_col + 1) * TILE).min(width).saturating_sub(x),
        height: ((max_row + 1) * TILE).min(height).saturating_sub(y),
    }
}

/// 只保留纵向连续长度达到 [`MIN_STATIC_RUN_TILES`] 的静态瓦片。
fn vertical_run_support(static_tiles: &[bool], cols: u32, rows: u32) -> Vec<bool> {
    let mut supported = vec![false; static_tiles.len()];
    for col in 0..cols {
        let mut row = 0;
        while row < rows {
            if !static_tiles[(row * cols + col) as usize] {
                row += 1;
                continue;
            }
            let start = row;
            while row < rows && static_tiles[(row * cols + col) as usize] {
                row += 1;
            }
            if row - start >= MIN_STATIC_RUN_TILES {
                for y in start..row {
                    supported[(y * cols + col) as usize] = true;
                }
            }
        }
    }
    supported
}

fn expand_rect(rect: PixelRect, margin: u32, width: u32, height: u32) -> PixelRect {
    let x0 = rect.x.saturating_sub(margin);
    let y0 = rect.y.saturating_sub(margin);
    let x1 = rect.right().saturating_add(margin).min(width);
    let y1 = rect.bottom().saturating_add(margin).min(height);
    PixelRect {
        x: x0,
        y: y0,
        width: x1.saturating_sub(x0),
        height: y1.saturating_sub(y0),
    }
}

fn tile_is_static(
    prev: &FrameView<'_>,
    next: &FrameView<'_>,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> bool {
    for y in y0..y1 {
        for x in x0..x1 {
            if prev.pixel(x, y) != next.pixel(x, y) {
                return false;
            }
        }
    }
    true
}

fn tile_has_detail(frame: &FrameView<'_>, x0: u32, y0: u32, x1: u32, y1: u32) -> bool {
    let mut detail = 0u8;
    for y in y0..y1 {
        for x in x0..x1 {
            let pixel = frame.pixel(x, y);
            if x + 1 < x1 {
                detail = detail.max(pixel_diff(pixel, frame.pixel(x + 1, y)));
            }
            if y + 1 < y1 {
                detail = detail.max(pixel_diff(pixel, frame.pixel(x, y + 1)));
            }
        }
    }
    detail >= DETAIL_MIN
}

fn flood_tiles(
    tiles: &[bool],
    visited: &mut [bool],
    cols: u32,
    rows: u32,
    start_col: u32,
    start_row: u32,
) -> (u32, u32, u32, u32) {
    let mut stack = vec![(start_col, start_row)];
    let mut min_col = start_col;
    let mut max_col = start_col;
    let mut min_row = start_row;
    let mut max_row = start_row;
    while let Some((col, row)) = stack.pop() {
        let index = (row * cols + col) as usize;
        if visited[index] || !tiles[index] {
            continue;
        }
        visited[index] = true;
        min_col = min_col.min(col);
        max_col = max_col.max(col);
        min_row = min_row.min(row);
        max_row = max_row.max(row);
        if col > 0 {
            stack.push((col - 1, row));
        }
        if col + 1 < cols {
            stack.push((col + 1, row));
        }
        if row > 0 {
            stack.push((col, row - 1));
        }
        if row + 1 < rows {
            stack.push((col, row + 1));
        }
    }
    (min_col, max_col, min_row, max_row)
}

// ── 掩码行/列访问 ──────────────────────────────────────────────────────

fn line_hash_effective(frame: &FrameView<'_>, axis: ScrollAxis, index: u32, cross: u32) -> u64 {
    match axis {
        ScrollAxis::Vertical => {
            let row = &frame.row(index)[..cross as usize * 4];
            hash_bytes(row)
        }
        ScrollAxis::Horizontal => {
            let mut hash = FNV_OFFSET;
            for y in 0..cross {
                for byte in frame.pixel(index, y) {
                    hash ^= u64::from(*byte);
                    hash = hash.wrapping_mul(FNV_PRIME);
                }
            }
            hash
        }
    }
}

/// 行/列的粗粒度签名：把一行切成 16 段，每段亮度均值量化到 4 bit。
///
/// 真实 Windows 应用在 125% DPI 下滚动步长常是 47.5/60 这种小数物理像素，
/// 逐字节哈希会因亚像素抗锯齿全部失配；块均值量化对 ±1px 的渲染差异不敏感，
/// 但不同文字行仍然差异巨大，适合做滚动锚点。
fn line_signature(frame: &FrameView<'_>, axis: ScrollAxis, index: u32, cross: u32) -> u64 {
    const BLOCKS: u32 = 16;
    let span = cross.max(1);
    let mut signature = 0u64;
    for block in 0..BLOCKS {
        let start = block * span / BLOCKS;
        let end = ((block + 1) * span / BLOCKS).max(start + 1).min(span);
        let mut sum = 0u64;
        let mut count = 0u64;
        let step = ((end - start) / 8).max(1);
        match axis {
            ScrollAxis::Vertical => {
                let row = &frame.row(index)[..cross as usize * 4];
                let mut x = start;
                while x < end {
                    let offset = x as usize * 4;
                    sum += u64::from(row[offset])
                        + u64::from(row[offset + 1])
                        + u64::from(row[offset + 2]);
                    count += 1;
                    x += step;
                }
            }
            ScrollAxis::Horizontal => {
                let mut y = start;
                while y < end {
                    let pixel = frame.pixel(index, y);
                    sum += u64::from(pixel[0]) + u64::from(pixel[1]) + u64::from(pixel[2]);
                    count += 1;
                    y += step;
                }
            }
        }
        let average = if count > 0 { sum / (count * 3) } else { 0 };
        signature |= ((average >> 4) & 0xF) << (block * 4);
    }
    signature
}

fn line_signatures(frame: &FrameView<'_>, axis: ScrollAxis, cross: u32) -> Vec<u64> {
    (0..line_count(frame, axis))
        .map(|index| line_signature(frame, axis, index, cross))
        .collect()
}

fn signature_is_flat(signature: u64) -> bool {
    let first = signature & 0xF;
    (1..16).all(|block| (signature >> (block * 4)) & 0xF == first)
}

fn line_eq_effective(
    prev: &FrameView<'_>,
    next: &FrameView<'_>,
    axis: ScrollAxis,
    prev_index: u32,
    next_index: u32,
    cross: u32,
    rects: &[PixelRect],
) -> bool {
    match axis {
        ScrollAxis::Vertical => {
            if rects.is_empty() {
                return prev.row(prev_index)[..cross as usize * 4]
                    == next.row(next_index)[..cross as usize * 4];
            }
            let a = &prev.row(prev_index)[..cross as usize * 4];
            let b = &next.row(next_index)[..cross as usize * 4];
            for (start, end) in row_segments_union(prev_index, next_index, cross, rects) {
                if a[start as usize * 4..end as usize * 4]
                    != b[start as usize * 4..end as usize * 4]
                {
                    return false;
                }
            }
            true
        }
        ScrollAxis::Horizontal => {
            (0..cross).all(|y| prev.pixel(prev_index, y) == next.pixel(next_index, y))
        }
    }
}

fn line_detail_effective(frame: &FrameView<'_>, axis: ScrollAxis, index: u32, cross: u32) -> u8 {
    match axis {
        ScrollAxis::Vertical => {
            let row = &frame.row(index)[..cross as usize * 4];
            detail_across(row, cross as usize)
        }
        ScrollAxis::Horizontal => line_detail_full(frame, axis, index),
    }
}

/// 两帧同一文档行在不同屏幕位置上可能有不同的悬浮控件遮挡；
/// 比较时取两边遮罩的并集，只比较两边都可见的像素。
fn row_segments_union(
    prev_line: u32,
    next_line: u32,
    cross: u32,
    rects: &[PixelRect],
) -> Vec<(u32, u32)> {
    let ranges: Vec<(u32, u32)> = rects
        .iter()
        .filter(|rect| rect.covers_line(prev_line) || rect.covers_line(next_line))
        .map(|rect| (rect.x.min(cross), rect.right().min(cross)))
        .filter(|(start, end)| end > start)
        .collect();
    mask_out(cross, ranges)
}

fn mask_out(cross: u32, mut ranges: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    if ranges.is_empty() {
        return vec![(0, cross)];
    }
    ranges.sort_unstable();
    let mut segments = Vec::new();
    let mut cursor = 0u32;
    for (start, end) in ranges {
        if start > cursor {
            segments.push((cursor, start));
        }
        cursor = cursor.max(end);
    }
    if cursor < cross {
        segments.push((cursor, cross));
    }
    segments
}

// ── 滚动距离匹配 ───────────────────────────────────────────────────────

/// 估算 `next` 相对 `prev` 向上滚动了多少行/列（真实像素）。
///
/// 固定元素只用于「跳过不参与投票的行」；步长始终是真实行号差，
/// 不再经过会因遮罩而不均匀的内容索引。
#[allow(clippy::too_many_arguments)]
fn match_scroll(
    prev: &FrameView<'_>,
    next: &FrameView<'_>,
    axis: ScrollAxis,
    cross: u32,
    bands: &[Band],
    prev_hashes: &[u64],
    next_hashes: &[u64],
    rects: &[PixelRect],
    min_step: u32,
    max_step: u32,
) -> Option<u32> {
    let lines = prev_hashes.len().min(next_hashes.len());
    if lines < 2 || min_step == 0 || min_step > max_step {
        return None;
    }
    let max_step = max_step.min(lines as u32 - 1);
    if min_step > max_step {
        return None;
    }

    // 锚点投票：只使用「有细节、出现次数少」的行/列，避开大片纯色背景。
    let mut occurrences: HashMap<u64, Vec<u32>> = HashMap::new();
    for (index, signature) in prev_hashes.iter().enumerate() {
        let line = index as u32;
        if line_in_bands(line, bands) || signature_is_flat(*signature) {
            continue;
        }
        if line_detail_effective(prev, axis, line, cross) < ANCHOR_DETAIL_MIN {
            continue;
        }
        let entry = occurrences.entry(*signature).or_default();
        if entry.len() < MAX_ANCHOR_FREQ {
            entry.push(line);
        }
    }
    let mut votes: HashMap<u32, u32> = HashMap::new();
    for (index, signature) in next_hashes.iter().enumerate() {
        let line = index as u32;
        if line_in_bands(line, bands) || signature_is_flat(*signature) {
            continue;
        }
        if line_detail_effective(next, axis, line, cross) < ANCHOR_DETAIL_MIN {
            continue;
        }
        let Some(positions) = occurrences.get(signature) else {
            continue;
        };
        for prev_line in positions {
            if *prev_line <= line {
                continue;
            }
            let step = *prev_line - line;
            if step >= min_step && step <= max_step {
                *votes.entry(step).or_insert(0) += 1;
            }
        }
    }
    let mut candidates: Vec<(u32, u32)> = votes.into_iter().collect();
    candidates.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let had_votes = !candidates.is_empty();
    for (step, _) in candidates.into_iter().take(12) {
        if verify_step(
            prev,
            next,
            axis,
            cross,
            bands,
            prev_hashes,
            next_hashes,
            rects,
            step,
        ) {
            return Some(step);
        }
    }

    // 纯色/极低对比页面没有锚点：用逐字节哈希做最长后缀=前缀匹配。
    if !had_votes {
        let prev_exact: Vec<u64> = (0..lines as u32)
            .map(|index| line_hash_effective(prev, axis, index, cross))
            .collect();
        let next_exact: Vec<u64> = (0..lines as u32)
            .map(|index| line_hash_effective(next, axis, index, cross))
            .collect();
        let k = longest_suffix_prefix(&prev_exact, &next_exact, lines - 1);
        if k > 0 {
            let step = lines as u32 - k as u32;
            if step >= min_step
                && step <= max_step
                && verify_step(
                    prev,
                    next,
                    axis,
                    cross,
                    bands,
                    prev_hashes,
                    next_hashes,
                    rects,
                    step,
                )
            {
                return Some(step);
            }
        }
    }

    // 没有锚点（纯色/低对比/大面积图片）：全扫描签名匹配数。
    let mut best = None;
    let mut best_score = 0u32;
    for step in min_step..=max_step {
        let mut score = 0u32;
        for next_line in 0..lines as u32 - step {
            let prev_line = next_line + step;
            if line_in_bands(prev_line, bands) || line_in_bands(next_line, bands) {
                continue;
            }
            let a = prev_hashes[prev_line as usize];
            if a == next_hashes[next_line as usize] && !signature_is_flat(a) {
                score += 1;
            }
        }
        if score > best_score {
            best_score = score;
            best = Some(step);
        }
    }
    let step = best?;
    if best_score >= 2
        && verify_step(
            prev,
            next,
            axis,
            cross,
            bands,
            prev_hashes,
            next_hashes,
            rects,
            step,
        )
    {
        Some(step)
    } else {
        None
    }
}

fn line_in_bands(line: u32, bands: &[Band]) -> bool {
    bands.iter().any(|band| band.contains(line))
}

/// `a` 的末尾 k 个元素等于 `b` 的前 k 个元素时，返回最大的 k（不超过 `max_k`）。
fn longest_suffix_prefix(a: &[u64], b: &[u64], max_k: usize) -> usize {
    let max_k = max_k.min(a.len()).min(b.len());
    if max_k == 0 {
        return 0;
    }
    let pattern = &b[..max_k];
    let mut pi = vec![0usize; pattern.len()];
    for index in 1..pattern.len() {
        let mut k = pi[index - 1];
        while k > 0 && pattern[index] != pattern[k] {
            k = pi[k - 1];
        }
        if pattern[index] == pattern[k] {
            k += 1;
        }
        pi[index] = k;
    }
    let start = a.len().saturating_sub(max_k);
    let text = &a[start..];
    let mut matched = 0usize;
    let mut full_at_end = false;
    for (position, value) in text.iter().enumerate() {
        while matched > 0 && pattern[matched] != *value {
            matched = pi[matched - 1];
        }
        if pattern[matched] == *value {
            matched += 1;
        }
        if matched == pattern.len() {
            if position + 1 == text.len() {
                full_at_end = true;
            }
            matched = pi[matched - 1];
        }
    }
    if full_at_end { pattern.len() } else { matched }
}

#[allow(clippy::too_many_arguments)]
fn verify_step(
    prev: &FrameView<'_>,
    next: &FrameView<'_>,
    axis: ScrollAxis,
    cross: u32,
    bands: &[Band],
    prev_hashes: &[u64],
    next_hashes: &[u64],
    rects: &[PixelRect],
    step: u32,
) -> bool {
    let lines = prev_hashes.len().min(next_hashes.len());
    if step == 0 || step >= lines as u32 {
        return false;
    }
    let overlap = lines as u32 - step;

    let mut signature_total = 0u32;
    let mut signature_match = 0u32;
    let mut pixel_match = 0u64;
    let mut pixel_total = 0u64;
    for next_line in 0..overlap {
        let prev_line = next_line + step;
        if line_in_bands(prev_line, bands) || line_in_bands(next_line, bands) {
            continue;
        }
        let masked = rects
            .iter()
            .any(|rect| rect.covers_line(prev_line) || rect.covers_line(next_line));
        if !masked
            && (!signature_is_flat(prev_hashes[prev_line as usize])
                || !signature_is_flat(next_hashes[next_line as usize]))
        {
            signature_total += 1;
            if prev_hashes[prev_line as usize] == next_hashes[next_line as usize] {
                signature_match += 1;
            }
        }
        let (matched, total) =
            line_near_ratio(prev, next, axis, prev_line, next_line, cross, rects);
        pixel_match += matched;
        pixel_total += total;
    }
    if pixel_total == 0 {
        return false;
    }
    let pixel_ratio = pixel_match as f32 / pixel_total as f32;
    let signature_ratio = if signature_total > 0 {
        signature_match as f32 / signature_total as f32
    } else {
        1.0
    };
    if signature_total >= 8 {
        // 亚像素滚动会让少量文字行签名变化；但错误步长的签名几乎全不匹配。
        signature_ratio >= 0.60 && pixel_ratio >= 0.85
    } else {
        pixel_ratio >= 0.95
    }
}

const PIXEL_TOLERANCE: u8 = 3;

/// 两行/列的近似像素匹配比例（采样，容忍亚像素抗锯齿差异）。
fn line_near_ratio(
    prev: &FrameView<'_>,
    next: &FrameView<'_>,
    axis: ScrollAxis,
    prev_index: u32,
    next_index: u32,
    cross: u32,
    rects: &[PixelRect],
) -> (u64, u64) {
    let mut matched = 0u64;
    let mut total = 0u64;
    match axis {
        ScrollAxis::Vertical => {
            let a = &prev.row(prev_index)[..cross as usize * 4];
            let b = &next.row(next_index)[..cross as usize * 4];
            for (start, end) in row_segments_union(prev_index, next_index, cross, rects) {
                let mut x = start;
                while x < end {
                    let offset = x as usize * 4;
                    if pixel_diff(&a[offset..offset + 4], &b[offset..offset + 4]) <= PIXEL_TOLERANCE
                    {
                        matched += 1;
                    }
                    total += 1;
                    x += 2;
                }
            }
        }
        ScrollAxis::Horizontal => {
            let mut y = 0;
            while y < cross {
                if pixel_diff(prev.pixel(prev_index, y), next.pixel(next_index, y))
                    <= PIXEL_TOLERANCE
                {
                    matched += 1;
                }
                total += 1;
                y += 2;
            }
        }
    }
    (matched, total)
}

// ── 输出追加 ───────────────────────────────────────────────────────────

/// 把一帧的一行/列追加到输出；`inpaint_rects` 非空时抹掉局部悬浮控件。
fn append_line(
    frame: &FrameView<'_>,
    index: u32,
    axis: ScrollAxis,
    cross: u32,
    inpaint_rects: Option<&[PixelRect]>,
    out: &mut Vec<u8>,
) {
    match axis {
        ScrollAxis::Vertical => {
            let row = &frame.row(index)[..cross as usize * 4];
            if let Some(rects) = inpaint_rects
                && !rects.is_empty()
            {
                let mut line = row.to_vec();
                inpaint_row(&mut line, index, cross, rects, frame);
                out.extend_from_slice(&line);
            } else {
                out.extend_from_slice(row);
            }
        }
        ScrollAxis::Horizontal => {
            for y in 0..cross {
                out.extend_from_slice(frame.pixel(index, y));
            }
        }
    }
}

fn inpaint_row(
    line: &mut [u8],
    index: u32,
    cross: u32,
    rects: &[PixelRect],
    frame: &FrameView<'_>,
) {
    for rect in rects.iter().filter(|rect| rect.covers_line(index)) {
        let start = rect.x.min(cross);
        let end = rect.right().min(cross);
        if end <= start {
            continue;
        }
        let source_x = if start > 0 {
            start - 1
        } else {
            end.min(cross - 1)
        };
        let source = frame.pixel(source_x, index);
        for x in start..end {
            let offset = x as usize * 4;
            line[offset..offset + 4].copy_from_slice(source);
        }
    }
}

// ── 缩放与预览 ─────────────────────────────────────────────────────────

/// 整数倍盒式降采样（标清模式）。`factor = 2` 表示每 2×2 取平均。
pub fn downscale_rgba(
    width: u32,
    height: u32,
    rgba: &[u8],
    factor: u32,
) -> Result<(u32, u32, Vec<u8>), LongCaptureError> {
    let expected = width as usize * height as usize * 4;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err(LongCaptureError::InvalidFrameLength {
            width,
            height,
            len: rgba.len(),
        });
    }
    if factor <= 1 {
        return Ok((width, height, rgba.to_vec()));
    }
    let dst_width = width.div_ceil(factor);
    let dst_height = height.div_ceil(factor);
    let mut out = vec![0u8; dst_width as usize * dst_height as usize * 4];
    let src_stride = width as usize * 4;
    let dst_stride = dst_width as usize * 4;
    for dy in 0..dst_height {
        for dx in 0..dst_width {
            let x0 = dx * factor;
            let y0 = dy * factor;
            let x1 = (x0 + factor).min(width);
            let y1 = (y0 + factor).min(height);
            let mut sums = [0u64; 4];
            let mut count = 0u64;
            for y in y0..y1 {
                for x in x0..x1 {
                    let offset = y as usize * src_stride + x as usize * 4;
                    for channel in 0..4 {
                        sums[channel] += u64::from(rgba[offset + channel]);
                    }
                    count += 1;
                }
            }
            let count = count.max(1);
            let dst = dy as usize * dst_stride + dx as usize * 4;
            for channel in 0..4 {
                out[dst + channel] = (sums[channel] / count) as u8;
            }
        }
    }
    Ok((dst_width, dst_height, out))
}

/// 预览尺寸：长边不超过 `max_dim`，保持宽高比。
pub fn preview_dimensions(width: u32, height: u32, max_dim: u32) -> (u32, u32) {
    if width == 0 || height == 0 || max_dim == 0 {
        return (width.max(1), height.max(1));
    }
    let longest = width.max(height);
    if longest <= max_dim {
        return (width, height);
    }
    let scale = max_dim as f64 / longest as f64;
    let dst_w = ((width as f64 * scale).round() as u32).max(1);
    let dst_h = ((height as f64 * scale).round() as u32).max(1);
    (dst_w, dst_h)
}

/// 双线性缩放，用于生成预览图。只读采样，不修改原图。
pub fn resize_rgba_bilinear(
    width: u32,
    height: u32,
    rgba: &[u8],
    dst_width: u32,
    dst_height: u32,
) -> Result<(u32, u32, Vec<u8>), LongCaptureError> {
    let expected = width as usize * height as usize * 4;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err(LongCaptureError::InvalidFrameLength {
            width,
            height,
            len: rgba.len(),
        });
    }
    let dst_width = dst_width.max(1);
    let dst_height = dst_height.max(1);
    if dst_width == width && dst_height == height {
        return Ok((width, height, rgba.to_vec()));
    }
    let mut out = vec![0u8; dst_width as usize * dst_height as usize * 4];
    let scale_x = width as f64 / dst_width as f64;
    let scale_y = height as f64 / dst_height as f64;
    let stride = width as usize * 4;
    let dst_stride = dst_width as usize * 4;
    for dy in 0..dst_height {
        let sy = (dy as f64 + 0.5) * scale_y - 0.5;
        let y0 = sy.floor().max(0.0) as u32;
        let y1 = (y0 + 1).min(height - 1);
        let fy = (sy - y0 as f64).clamp(0.0, 1.0);
        for dx in 0..dst_width {
            let sx = (dx as f64 + 0.5) * scale_x - 0.5;
            let x0 = sx.floor().max(0.0) as u32;
            let x1 = (x0 + 1).min(width - 1);
            let fx = (sx - x0 as f64).clamp(0.0, 1.0);
            let p00 = &rgba[y0 as usize * stride + x0 as usize * 4..][..4];
            let p10 = &rgba[y0 as usize * stride + x1 as usize * 4..][..4];
            let p01 = &rgba[y1 as usize * stride + x0 as usize * 4..][..4];
            let p11 = &rgba[y1 as usize * stride + x1 as usize * 4..][..4];
            let dst = dy as usize * dst_stride + dx as usize * 4;
            for channel in 0..4 {
                let top = p00[channel] as f64 * (1.0 - fx) + p10[channel] as f64 * fx;
                let bottom = p01[channel] as f64 * (1.0 - fx) + p11[channel] as f64 * fx;
                let value = top * (1.0 - fy) + bottom * fy;
                out[dst + channel] = value.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    Ok((dst_width, dst_height, out))
}

// ── 内部哈希工具 ───────────────────────────────────────────────────────

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET;
    hash_bytes_into(bytes, &mut hash);
    hash
}

fn hash_bytes_into(bytes: &[u8], hash: &mut u64) {
    let mut current = *hash;
    for byte in bytes {
        current ^= u64::from(*byte);
        current = current.wrapping_mul(FNV_PRIME);
    }
    *hash = current;
}

// ── 测试 ───────────────────────────────────────────────────────────────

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
            ..StitchConfig::default()
        })
        .unwrap();
        let first = FrameView::new(2, 4, &full[0..4 * 2 * 4]).unwrap();
        let second = FrameView::new(2, 4, &full[3 * 2 * 4..]).unwrap();
        let first_outcome = session.push(first).unwrap();
        assert_eq!(first_outcome.overlap, None);
        assert_eq!(first_outcome.total_length, 4);
        let second_outcome = session.push(second).unwrap();
        assert_eq!(second_outcome.overlap, Some(1));
        assert_eq!(second_outcome.step, 3);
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
            ..StitchConfig::default()
        })
        .unwrap();
        session.push(frame).unwrap();
        assert_eq!(
            session.push(frame),
            Err(LongCaptureError::FrameBudgetExceeded { max: 1 })
        );

        let mut session = LongCaptureSession::new(StitchConfig {
            axis: ScrollAxis::Vertical,
            min_overlap: 1,
            max_overlap: 4,
            max_frames: 8,
            max_output_bytes: 8,
            ..StitchConfig::default()
        })
        .unwrap();
        assert!(matches!(
            session.push(frame),
            Err(LongCaptureError::MemoryBudgetExceeded { .. })
        ));
    }

    #[test]
    fn rejects_invalid_frame_length() {
        assert!(matches!(
            FrameView::new(2, 2, &[0u8; 15]),
            Err(LongCaptureError::InvalidFrameLength { .. })
        ));
    }

    #[test]
    fn duplicate_frame_reports_no_scroll() {
        let bytes = image(4, &[0, 1, 2, 3]);
        let frame = FrameView::new(4, 4, &bytes).unwrap();
        let mut session = LongCaptureSession::new(StitchConfig::default()).unwrap();
        session.push(frame).unwrap();
        assert_eq!(
            session.push(frame),
            Err(LongCaptureError::NoScroll { index: 1 })
        );
        let stitched = session.finish().unwrap();
        assert_eq!(stitched.rgba, bytes);
    }

    #[test]
    fn longest_suffix_prefix_handles_full_and_partial_matches() {
        assert_eq!(longest_suffix_prefix(&[1, 2, 3], &[1, 2, 3], 3), 3);
        assert_eq!(longest_suffix_prefix(&[9, 1, 2], &[1, 2, 3], 3), 2);
        assert_eq!(longest_suffix_prefix(&[9, 8, 7], &[1, 2, 3], 3), 0);
    }

    #[test]
    fn signatures_ignore_small_antialias_noise() {
        let base = image(32, &[80, 82, 84]);
        let shifted: Vec<u8> = base
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|pixel| {
                let r = pixel[0].saturating_add(2);
                let g = pixel[1].saturating_add(2);
                let b = pixel[2].saturating_add(2);
                [r, g, b, pixel[3]]
            })
            .collect();
        let a = FrameView::new(32, 1, &base[..32 * 4]).unwrap();
        let b = FrameView::new(32, 1, &shifted[..32 * 4]).unwrap();
        let sa = line_signatures(&a, ScrollAxis::Vertical, 32);
        let sb = line_signatures(&b, ScrollAxis::Vertical, 32);
        assert_eq!(sa, sb);
    }

    // ── 合成文档：验证真实滚动、固定栏与悬浮元素 ────────────────────

    struct Doc {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    }

    /// 固定元素用的高对比棋盘格：既有强边缘，又不会和滚动内容混淆。
    fn overlay_pixel(seed: u8, x: u32, y: u32) -> [u8; 4] {
        [
            seed,
            if ((x / 4) + (y / 4)).is_multiple_of(2) {
                0xFF
            } else {
                0x10
            },
            if x % 8 < 4 { 0x20 } else { 0xE0 },
            255,
        ]
    }

    impl Doc {
        fn new(width: u32, height: u32) -> Self {
            let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
            for y in 0..height {
                for x in 0..width {
                    rgba.extend_from_slice(&[
                        (x * 7 + y * 11) as u8,
                        (x * 13 + y * 5) as u8,
                        (x ^ y) as u8,
                        255,
                    ]);
                }
            }
            Self {
                width,
                height,
                rgba,
            }
        }

        fn row(&self, y: u32) -> &[u8] {
            let stride = self.width as usize * 4;
            &self.rgba[y as usize * stride..(y as usize + 1) * stride]
        }

        /// 取文档的一段作为视口，再叠加固定头/脚（整宽）与悬浮按钮（局部）。
        fn frame(
            &self,
            offset: u32,
            viewport: u32,
            header: u32,
            footer: u32,
            floating: Option<PixelRect>,
        ) -> Vec<u8> {
            let stride = self.width as usize * 4;
            let mut rgba = Vec::with_capacity(viewport as usize * stride);
            for y in 0..viewport {
                rgba.extend_from_slice(self.row(offset + y));
            }
            let mut paint = |rect: PixelRect, seed: u8| {
                for y in rect.y..rect.y + rect.height {
                    for x in rect.x..rect.x + rect.width {
                        let offset = y as usize * stride + x as usize * 4;
                        rgba[offset..offset + 4].copy_from_slice(&overlay_pixel(seed, x, y));
                    }
                }
            };
            if header > 0 {
                paint(
                    PixelRect {
                        x: 0,
                        y: 0,
                        width: self.width,
                        height: header,
                    },
                    0xF0,
                );
            }
            if footer > 0 {
                paint(
                    PixelRect {
                        x: 0,
                        y: viewport - footer,
                        width: self.width,
                        height: footer,
                    },
                    0x30,
                );
            }
            if let Some(rect) = floating {
                paint(rect, 0xC0);
            }
            rgba
        }
    }

    #[test]
    fn streaming_session_reconstructs_long_document() {
        let doc = Doc::new(24, 400);
        let viewport = 90u32;
        let mut session = LongCaptureSession::new(StitchConfig {
            min_overlap: 8,
            max_overlap: 80,
            max_frames: 32,
            ..StitchConfig::default()
        })
        .unwrap();

        let step = 63;
        let mut offset = 0;
        while offset + viewport <= doc.height {
            let bytes = doc.frame(offset, viewport, 0, 0, None);
            let view = FrameView::new(doc.width, viewport, &bytes).unwrap();
            session.push(view).unwrap();
            offset += step;
        }
        let stitched = session.finish().unwrap();
        assert_eq!(stitched.width, doc.width);
        // 最后一帧可能没有被采集到文档末尾，但已采集部分必须逐像素一致。
        let expected_height = offset - step + viewport;
        assert_eq!(stitched.height, expected_height);
        assert_eq!(
            &stitched.rgba[..doc.width as usize * expected_height as usize * 4],
            &doc.rgba[..doc.width as usize * expected_height as usize * 4]
        );
    }

    #[test]
    fn sticky_header_footer_and_floating_button_are_not_duplicated() {
        let doc = Doc::new(64, 600);
        let viewport = 120u32;
        let header = 20u32;
        let footer = 16u32;
        let floating = PixelRect {
            x: 40,
            y: 72,
            width: 24,
            height: 24,
        };
        let step = 60u32;
        let mut session = LongCaptureSession::new(StitchConfig {
            min_overlap: 12,
            max_overlap: 100,
            max_frames: 32,
            ..StitchConfig::default()
        })
        .unwrap();

        let mut frames = Vec::new();
        let mut offset = 0;
        while offset + viewport <= doc.height && offset <= 480 {
            let bytes = doc.frame(offset, viewport, header, footer, Some(floating));
            frames.push((offset, bytes));
            offset += step;
        }
        for (_, bytes) in &frames {
            let view = FrameView::new(doc.width, viewport, bytes).unwrap();
            session.push(view).unwrap();
        }
        let stitched = session.finish().unwrap();

        let stride = doc.width as usize * 4;
        // 顶部固定栏只出现一次。
        assert_eq!(
            &stitched.rgba[..header as usize * stride],
            &frames[0].1[..header as usize * stride]
        );
        // 最后一帧的底栏作为长图结尾。
        let last = frames.last().unwrap().1.as_slice();
        let tail_start = stitched.rgba.len() - footer as usize * stride;
        let last_footer_start = last.len() - footer as usize * stride;
        assert_eq!(&stitched.rgba[tail_start..], &last[last_footer_start..]);

        // 悬浮按钮只保留一次：扫描输出里的 24×24 按钮块。
        let mut button = Vec::with_capacity(floating.width as usize * floating.height as usize * 4);
        for y in floating.y..floating.y + floating.height {
            for x in floating.x..floating.x + floating.width {
                button.extend_from_slice(&overlay_pixel(0xC0, x, y));
            }
        }
        let mut hits = 0;
        for y in 0..=stitched.height.saturating_sub(floating.height) {
            for x in 0..=stitched.width.saturating_sub(floating.width) {
                let mut same = true;
                for row in 0..floating.height {
                    let start = ((y + row) as usize * stitched.width as usize + x as usize) * 4;
                    let expected = &button[row as usize * floating.width as usize * 4
                        ..(row as usize + 1) * floating.width as usize * 4];
                    if &stitched.rgba[start..start + floating.width as usize * 4] != expected {
                        same = false;
                        break;
                    }
                }
                if same {
                    hits += 1;
                }
            }
        }
        assert_eq!(hits, 1, "悬浮按钮应只保留首帧那一份");

        // 固定栏与悬浮按钮之外的文档内容必须按顺序出现、无重复。
        let content_start = header as usize * stride;
        let content = &stitched.rgba[content_start..];
        let doc20 = &doc.rgba[header as usize * stride..];
        assert_eq!(
            &content[..52 * stride],
            &doc20[..52 * stride],
            "固定头下方前 52 行应逐像素等于文档 20..72"
        );
        // 悬浮按钮之后的内容整体上移 24 px（被遮挡的文档行无法恢复）。
        let after_button = content_start + 76 * stride;
        let doc_after_button = (header as usize + 76) * stride;
        assert_eq!(
            &stitched.rgba[after_button..after_button + 20 * stride],
            &doc.rgba[doc_after_button..doc_after_button + 20 * stride],
            "悬浮按钮下方的内容应连续、无错位"
        );
    }

    #[test]
    fn coincidental_background_bands_keep_floating_button_and_rows() {
        let width = 64;
        let document_height = 600;
        let mut doc = Doc::new(width, document_height);
        // 每 8 行里有 4 行是纯色背景。步长取 8 的倍数时，这些背景行
        // 在相邻帧的同一屏幕位置逐像素相同，形成贯穿整行的“巧合静态带”。
        // 旧实现会把横跨悬浮按钮的这类带当成固定栏删掉，导致行距被压缩、
        // 悬浮按钮判定被切碎后重复出现。
        for y in 0..document_height {
            if y % 8 < 4 {
                let shade = if (y / 8).is_multiple_of(2) {
                    0xFF
                } else {
                    0xEE
                };
                for x in 0..width {
                    let offset = (y as usize * width as usize + x as usize) * 4;
                    doc.rgba[offset..offset + 4].copy_from_slice(&[shade, shade, shade, 255]);
                }
            }
        }
        let viewport = 128u32;
        let floating = PixelRect {
            x: 40,
            y: 72,
            width: 24,
            height: 24,
        };
        let step = 64u32;
        let mut session = LongCaptureSession::new(StitchConfig {
            min_overlap: 16,
            max_overlap: 112,
            max_frames: 16,
            ..StitchConfig::default()
        })
        .unwrap();

        let mut frames = Vec::new();
        let mut offset = 0;
        while offset + viewport <= document_height && offset <= 448 {
            frames.push(doc.frame(offset, viewport, 0, 0, Some(floating)));
            offset += step;
        }
        for (index, bytes) in frames.iter().enumerate() {
            let view = FrameView::new(width, viewport, bytes).unwrap();
            let outcome = session
                .push(view)
                .unwrap_or_else(|err| panic!("第 {index} 帧拼接失败：{err}"));
            if index > 0 {
                assert_eq!(outcome.step, step, "滚动步长应与文档一致");
            }
        }
        let stitched = session.finish().unwrap();
        let expected_height = (frames.len() as u32 - 1) * step + viewport;
        assert_eq!(
            stitched.height, expected_height,
            "巧合静态带不能被当成固定元素删掉"
        );

        // 悬浮按钮只保留首帧那一份。
        let mut button = Vec::with_capacity(floating.width as usize * floating.height as usize * 4);
        for y in floating.y..floating.y + floating.height {
            for x in floating.x..floating.x + floating.width {
                button.extend_from_slice(&overlay_pixel(0xC0, x, y));
            }
        }
        let mut hits = 0;
        for y in 0..=stitched.height.saturating_sub(floating.height) {
            for x in 0..=stitched.width.saturating_sub(floating.width) {
                let mut same = true;
                for row in 0..floating.height {
                    let start = ((y + row) as usize * stitched.width as usize + x as usize) * 4;
                    let expected = &button[row as usize * floating.width as usize * 4
                        ..(row as usize + 1) * floating.width as usize * 4];
                    if &stitched.rgba[start..start + floating.width as usize * 4] != expected {
                        same = false;
                        break;
                    }
                }
                if same {
                    hits += 1;
                }
            }
        }
        assert_eq!(hits, 1, "悬浮按钮应只保留首帧那一份");

        // 按钮抹除范围（x ≥ 32）之外的内容必须逐像素等于文档，不能因为
        // 巧合静态带被删而错位或丢失。
        let stride = width as usize * 4;
        for y in 0..stitched.height as usize {
            let out = &stitched.rgba[y * stride..(y + 1) * stride];
            let source = &doc.rgba[y * stride..(y + 1) * stride];
            assert_eq!(&out[..32 * 4], &source[..32 * 4], "第 {y} 行左侧内容应连续");
        }
    }

    #[test]
    fn gradient_background_does_not_confuse_scroll_detection() {
        let width = 32;
        let viewport = 80u32;
        let mut doc = Doc::new(width, 320);
        // 覆盖成随内容一起滚动的渐变背景 + 高对比文字行，避免固定元素误判。
        for y in 0..doc.height {
            for x in 0..width {
                let offset = (y as usize * width as usize + x as usize) * 4;
                doc.rgba[offset] = (y * 3) as u8;
                doc.rgba[offset + 1] = (x * 4) as u8;
                doc.rgba[offset + 2] = ((x + y) * 2) as u8;
            }
        }
        let mut session = LongCaptureSession::new(StitchConfig {
            min_overlap: 10,
            max_overlap: 70,
            max_frames: 16,
            ..StitchConfig::default()
        })
        .unwrap();
        let step = 57;
        let mut offset = 0;
        while offset + viewport <= doc.height {
            let rgba = doc.rgba[offset as usize * width as usize * 4
                ..(offset + viewport) as usize * width as usize * 4]
                .to_vec();
            let view = FrameView::new(width, viewport, &rgba).unwrap();
            session.push(view).unwrap();
            offset += step;
        }
        let stitched = session.finish().unwrap();
        let expected_height = offset - step + viewport;
        assert_eq!(stitched.height, expected_height);
        assert_eq!(
            stitched.rgba[..],
            doc.rgba[..width as usize * expected_height as usize * 4]
        );
    }

    #[test]
    fn very_long_document_stays_pixel_exact() {
        let doc = Doc::new(32, 3000);
        let viewport = 240u32;
        let mut session = LongCaptureSession::new(StitchConfig {
            min_overlap: 16,
            max_overlap: 220,
            max_frames: 64,
            ..StitchConfig::default()
        })
        .unwrap();
        let step = 200;
        let mut offset = 0;
        while offset + viewport <= doc.height {
            let bytes = doc.frame(offset, viewport, 0, 0, None);
            let view = FrameView::new(doc.width, viewport, &bytes).unwrap();
            session.push(view).unwrap();
            offset += step;
        }
        let stitched = session.finish().unwrap();
        let expected_height = offset - step + viewport;
        assert_eq!(stitched.height, expected_height);
        assert_eq!(
            stitched.rgba[..],
            doc.rgba[..doc.width as usize * expected_height as usize * 4]
        );
    }

    #[test]
    fn trims_scrollbar_from_output() {
        let bytes = image(10, &[0, 1, 2, 3]);
        let frame = FrameView::new(10, 4, &bytes).unwrap();
        let mut session = LongCaptureSession::new(StitchConfig {
            trim_edge: 4,
            ..StitchConfig::default()
        })
        .unwrap();
        session.push(frame).unwrap();
        let stitched = session.finish().unwrap();
        assert_eq!(stitched.width, 6);
        assert_eq!(stitched.height, 4);
        assert_eq!(stitched.rgba.len(), 6 * 4 * 4);
    }

    #[test]
    fn downscale_averages_blocks() {
        let rgba = vec![
            10, 20, 30, 255, 30, 40, 50, 255, //
            50, 60, 70, 255, 70, 80, 90, 255,
        ];
        let (width, height, out) = downscale_rgba(2, 2, &rgba, 2).unwrap();
        assert_eq!((width, height), (1, 1));
        assert_eq!(out, vec![40, 50, 60, 255]);
    }

    #[test]
    fn preview_dimensions_preserve_aspect() {
        assert_eq!(preview_dimensions(100, 50, 8192), (100, 50));
        assert_eq!(preview_dimensions(1000, 5000, 1000), (200, 1000));
        assert_eq!(preview_dimensions(5000, 1000, 1000), (1000, 200));
    }

    #[test]
    fn bilinear_resize_keeps_corners() {
        let rgba = vec![
            255, 0, 0, 255, 0, 255, 0, 255, //
            0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let (width, height, out) = resize_rgba_bilinear(2, 2, &rgba, 4, 4).unwrap();
        assert_eq!((width, height), (4, 4));
        assert_eq!(&out[..4], &[255, 0, 0, 255]);
        assert_eq!(&out[out.len() - 4..], &[255, 255, 255, 255]);
    }
}
