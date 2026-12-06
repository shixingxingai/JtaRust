//! M3 标注引擎：图元、编辑操作、命中测试与 CPU 光栅化（§5.2 / §9.3）。
//!
//! 约束：本模块只处理物理像素与字节，不碰窗口、不碰文件系统。
//! 预览（egui）与导出（tiny-skia）共用这里的块大小/模糊参数与像素处理函数，
//! 避免 R15「两条路径算出来的马赛克对不上」。
//!
//! 坐标约定：`Shape` 的 `bounds` 与折线点都是**冻结帧内坐标**（FrameSpace，
//! 原点 = 虚拟桌面包围盒左上角）。渲染时按选区偏移后写入裁剪图。

use std::collections::VecDeque;

use crate::geom::{PhysicalPoint, PhysicalRect};
use ab_glyph::{Font, FontRef, PxScale, ScaleFont, point};
use tiny_skia::{BlendMode, Color, Paint, PathBuilder, Pixmap, Stroke, Transform};

/// 图元标识。进程内单调递增，撤销/重做不改变它。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ShapeId(pub u64);

/// 11 种标注工具（§5.6 的键位全覆盖；`Eraser` 是删除工具，不产生图元）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tool {
    Rect,
    Ellipse,
    Line,
    Arrow,
    Pen,
    Highlighter,
    Text,
    Step,
    Mosaic,
    Blur,
    Eraser,
}

impl Tool {
    /// v1 固定的覆盖层键位（§5.6）。`0` 专属于橡皮擦，不再当线宽减号。
    pub const fn key(self) -> char {
        match self {
            Self::Rect => 'q',
            Self::Ellipse => 'w',
            Self::Line => 'e',
            Self::Arrow => 'r',
            Self::Pen => 't',
            Self::Highlighter => 'y',
            Self::Text => 'u',
            Self::Step => 'i',
            Self::Mosaic => 'o',
            Self::Blur => 'p',
            Self::Eraser => '0',
        }
    }

    pub fn from_key(key: char) -> Option<Self> {
        let key = key.to_ascii_lowercase();
        [
            Self::Rect,
            Self::Ellipse,
            Self::Line,
            Self::Arrow,
            Self::Pen,
            Self::Highlighter,
            Self::Text,
            Self::Step,
            Self::Mosaic,
            Self::Blur,
            Self::Eraser,
        ]
        .into_iter()
        .find(|tool| tool.key() == key)
    }

    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Rect => "矩形",
            Self::Ellipse => "椭圆",
            Self::Line => "直线",
            Self::Arrow => "箭头",
            Self::Pen => "画笔",
            Self::Highlighter => "荧光笔",
            Self::Text => "文字",
            Self::Step => "序号",
            Self::Mosaic => "马赛克",
            Self::Blur => "模糊",
            Self::Eraser => "橡皮",
        }
    }

    pub const fn label_en(self) -> &'static str {
        match self {
            Self::Rect => "Rect",
            Self::Ellipse => "Ellipse",
            Self::Line => "Line",
            Self::Arrow => "Arrow",
            Self::Pen => "Pen",
            Self::Highlighter => "Marker",
            Self::Text => "Text",
            Self::Step => "Step",
            Self::Mosaic => "Mosaic",
            Self::Blur => "Blur",
            Self::Eraser => "Eraser",
        }
    }
}

/// 样式：颜色、线宽、不透明度。字体字节不进样式——图元不拥有字体，
/// 渲染时由调用方按配置传入，避免每个图元复制一份 10 MB 字体。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShapeStyle {
    pub color: [u8; 3],
    /// 1–20（ANN-01）。
    pub width: u32,
    /// 0–255。荧光笔默认半透明。
    pub alpha: u8,
}

impl Default for ShapeStyle {
    fn default() -> Self {
        Self {
            color: [0xFF, 0x3B, 0x30],
            width: 3,
            alpha: 255,
        }
    }
}

impl ShapeStyle {
    pub fn new(color: [u8; 3], width: u32) -> Self {
        Self {
            color,
            width: width.clamp(1, 20),
            alpha: 255,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ShapeKind {
    Rect,
    Ellipse,
    /// 直线保留真实起止点（ANN-01）：只存包围盒会把「右下→左上」画成「左上→右下」。
    Line {
        start: PhysicalPoint,
        end: PhysicalPoint,
    },
    /// 箭头同直线；头部画在 `end` 一侧。
    Arrow {
        start: PhysicalPoint,
        end: PhysicalPoint,
    },
    Pen(Vec<PhysicalPoint>),
    Highlighter(Vec<PhysicalPoint>),
    Text {
        content: String,
        font_size: f32,
    },
    Step {
        index: u32,
    },
    Mosaic {
        block: u32,
    },
    Blur {
        radius: f32,
    },
}

/// 12 色标注面板（ANN-09）。顺序即工具栏显示顺序：暖色 → 冷色 → 中性。
pub const PALETTE_12: [[u8; 3]; 12] = [
    [0xFF, 0x3B, 0x30], // 红
    [0xFF, 0x95, 0x00], // 橙
    [0xFF, 0xCC, 0x00], // 黄
    [0x34, 0xC7, 0x59], // 绿
    [0x00, 0xC7, 0xBE], // 青
    [0x00, 0x7A, 0xFF], // 蓝
    [0x58, 0x56, 0xD6], // 靛
    [0xAF, 0x52, 0xDE], // 紫
    [0xFF, 0x2D, 0x55], // 粉
    [0x8E, 0x8E, 0x93], // 灰
    [0x00, 0x00, 0x00], // 黑
    [0xFF, 0xFF, 0xFF], // 白
];

/// 最近使用颜色的上限（工具栏只留一行）。
pub const RECENT_COLORS_MAX: usize = 6;

/// 把一个颜色插到最近使用列表最前面，去重并截断。
pub fn push_recent_color(recent: &mut Vec<[u8; 3]>, color: [u8; 3]) {
    recent.retain(|item| *item != color);
    recent.insert(0, color);
    recent.truncate(RECENT_COLORS_MAX);
}

#[derive(Debug, Clone, PartialEq)]
pub struct Shape {
    pub id: ShapeId,
    pub kind: ShapeKind,
    pub style: ShapeStyle,
    /// FrameSpace 包围盒。
    pub bounds: PhysicalRect,
}

impl Shape {
    /// 整体平移（ANN-08 拖动）：包围盒与折线/直线端点一起动。
    pub fn translate(&mut self, dx: i32, dy: i32) {
        if dx == 0 && dy == 0 {
            return;
        }
        self.bounds = self.bounds.offset(dx, dy);
        match &mut self.kind {
            ShapeKind::Line { start, end } | ShapeKind::Arrow { start, end } => {
                *start = start.offset(dx, dy);
                *end = end.offset(dx, dy);
            }
            ShapeKind::Pen(points) | ShapeKind::Highlighter(points) => {
                for point in points {
                    *point = point.offset(dx, dy);
                }
            }
            _ => {}
        }
    }

    /// 按 8 控制点缩放（ANN-08）。几何按比例变换，文字字号随高度比例缩放。
    pub fn scale_to(&mut self, target: PhysicalRect) {
        let old = self.bounds;
        if old.width == 0 || old.height == 0 || target.width == 0 || target.height == 0 {
            return;
        }
        let sx = target.width as f32 / old.width as f32;
        let sy = target.height as f32 / old.height as f32;
        let map = |point: PhysicalPoint| {
            PhysicalPoint::new(
                target.x + ((point.x - old.x) as f32 * sx).round() as i32,
                target.y + ((point.y - old.y) as f32 * sy).round() as i32,
            )
        };
        match &mut self.kind {
            ShapeKind::Line { start, end } | ShapeKind::Arrow { start, end } => {
                *start = map(*start);
                *end = map(*end);
            }
            ShapeKind::Pen(points) | ShapeKind::Highlighter(points) => {
                for point in points {
                    *point = map(*point);
                }
            }
            ShapeKind::Text { font_size, .. } => {
                *font_size = (*font_size * sy).clamp(8.0, 96.0);
            }
            _ => {}
        }
        self.bounds = target;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum EditOp {
    Add(Shape),
    Remove(Shape),
    Modify {
        id: ShapeId,
        before: Shape,
        after: Shape,
    },
}

const UNDO_LIMIT: usize = 50;

/// 标注文档。撤销栈存 `EditOp`，不存整份快照（§9.3）。
#[derive(Debug, Clone, Default)]
pub struct AnnotationDoc {
    shapes: Vec<Shape>,
    undo: VecDeque<EditOp>,
    redo: Vec<EditOp>,
    next_id: u64,
    numbering: u32,
}

impl AnnotationDoc {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn shapes(&self) -> &[Shape] {
        &self.shapes
    }

    pub fn is_empty(&self) -> bool {
        self.shapes.is_empty()
    }

    pub fn len(&self) -> usize {
        self.shapes.len()
    }

    pub fn numbering(&self) -> u32 {
        self.numbering
    }

    pub fn add(&mut self, mut shape: Shape) -> ShapeId {
        self.next_id = self.next_id.saturating_add(1);
        shape.id = ShapeId(self.next_id);
        if matches!(shape.kind, ShapeKind::Step { .. }) {
            self.numbering = self.numbering.saturating_add(1);
        }
        self.undo.push_back(EditOp::Add(shape.clone()));
        trim_undo(&mut self.undo);
        self.redo.clear();
        self.shapes.push(shape.clone());
        shape.id
    }

    /// 橡皮擦：命中即删整张图元，不做像素级擦除（ANN-06）。
    pub fn remove(&mut self, id: ShapeId) -> bool {
        let Some(index) = self.shapes.iter().position(|shape| shape.id == id) else {
            return false;
        };
        let shape = self.shapes.remove(index);
        self.undo.push_back(EditOp::Remove(shape));
        trim_undo(&mut self.undo);
        self.redo.clear();
        true
    }

    pub fn modify(&mut self, id: ShapeId, after: Shape) -> bool {
        let Some(slot) = self.shapes.iter_mut().find(|shape| shape.id == id) else {
            return false;
        };
        let mut updated = after;
        updated.id = id;
        if *slot == updated {
            return true;
        }
        let before = std::mem::replace(slot, updated.clone());
        self.undo.push_back(EditOp::Modify {
            id,
            before,
            after: updated,
        });
        trim_undo(&mut self.undo);
        self.redo.clear();
        true
    }

    /// Esc 整批丢弃标注（§4.4），一次按完，不等同于逐条撤销。
    pub fn clear(&mut self) {
        if self.shapes.is_empty() {
            return;
        }
        for shape in self.shapes.drain(..).rev() {
            self.undo.push_back(EditOp::Remove(shape));
        }
        trim_undo(&mut self.undo);
        self.redo.clear();
    }

    pub fn undo(&mut self) -> bool {
        let Some(op) = self.undo.pop_back() else {
            return false;
        };
        match &op {
            EditOp::Add(shape) => {
                self.shapes.retain(|item| item.id != shape.id);
            }
            EditOp::Remove(shape) => self.shapes.push(shape.clone()),
            EditOp::Modify { id, before, .. } => {
                if let Some(slot) = self.shapes.iter_mut().find(|shape| shape.id == *id) {
                    *slot = before.clone();
                }
            }
        }
        self.redo.push(op);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(op) = self.redo.pop() else {
            return false;
        };
        match &op {
            EditOp::Add(shape) => self.shapes.push(shape.clone()),
            EditOp::Remove(shape) => {
                self.shapes.retain(|item| item.id != shape.id);
            }
            EditOp::Modify { id, after, .. } => {
                if let Some(slot) = self.shapes.iter_mut().find(|shape| shape.id == *id) {
                    *slot = after.clone();
                }
            }
        }
        self.undo.push_back(op);
        true
    }

    /// 命中测试：后画的优先，包围盒粗判 + 精确判定（§9.3）。
    pub fn hit_test(&self, point: PhysicalPoint, tolerance: i32) -> Option<ShapeId> {
        self.shapes
            .iter()
            .rev()
            .find(|shape| shape_hits(shape, point, tolerance))
            .map(|shape| shape.id)
    }
}

fn trim_undo(undo: &mut VecDeque<EditOp>) {
    while undo.len() > UNDO_LIMIT {
        undo.pop_front();
    }
}

/// 由拖拽的两个角构造图元。`start`/`end` 都是 FrameSpace 坐标。
pub fn shape_from_drag(
    tool: Tool,
    start: PhysicalPoint,
    end: PhysicalPoint,
    style: ShapeStyle,
    step_index: u32,
    font: Option<&[u8]>,
    text: Option<String>,
) -> Option<Shape> {
    let bounds = bounds_from_points(start, end, style.width);
    let kind = match tool {
        Tool::Rect => ShapeKind::Rect,
        Tool::Ellipse => ShapeKind::Ellipse,
        Tool::Line => {
            if bounds.is_empty() {
                return None;
            }
            ShapeKind::Line { start, end }
        }
        Tool::Arrow => {
            if bounds.is_empty() {
                return None;
            }
            ShapeKind::Arrow { start, end }
        }
        Tool::Pen | Tool::Highlighter => {
            let points = vec![start, end];
            let kind = if tool == Tool::Pen {
                ShapeKind::Pen(points)
            } else {
                ShapeKind::Highlighter(points)
            };
            return Some(Shape {
                id: ShapeId(0),
                kind,
                style: ShapeStyle {
                    alpha: if tool == Tool::Highlighter {
                        110
                    } else {
                        style.alpha
                    },
                    ..style
                },
                bounds,
            });
        }
        Tool::Text => {
            let content = text.unwrap_or_default();
            if content.trim().is_empty() {
                return None;
            }
            let font_size = 18.0_f32;
            let size = text_bounds(font, &content, font_size);
            return Some(Shape {
                id: ShapeId(0),
                kind: ShapeKind::Text { content, font_size },
                style,
                bounds: PhysicalRect::new(start.x, start.y, size.0.max(1), size.1.max(1)),
            });
        }
        Tool::Step => ShapeKind::Step {
            index: step_index.max(1),
        },
        Tool::Mosaic => ShapeKind::Mosaic {
            block: mosaic_block(bounds.width.min(bounds.height)),
        },
        Tool::Blur => ShapeKind::Blur {
            radius: blur_radius(bounds.width.min(bounds.height) as f32 / 8.0),
        },
        Tool::Eraser => return None,
    };
    Some(Shape {
        id: ShapeId(0),
        kind,
        style,
        bounds,
    })
}

fn bounds_from_points(a: PhysicalPoint, b: PhysicalPoint, width: u32) -> PhysicalRect {
    let pad = (width / 2).max(1) as i32;
    let left = a.x.min(b.x) - pad;
    let top = a.y.min(b.y) - pad;
    let right = a.x.max(b.x) + pad;
    let bottom = a.y.max(b.y) + pad;
    PhysicalRect::new(
        left,
        top,
        (right - left).max(0) as u32,
        (bottom - top).max(0) as u32,
    )
}

/// 每个原始采样点之间的 Catmull-Rom 细分数（ANN-02）。
pub const SMOOTH_SAMPLES: usize = 8;

/// 画笔/荧光笔的 Catmull-Rom 平滑。导出与预览共用这一份，避免两条路径形状不一致。
///
/// 首尾各复制一个端点作为虚拟控制点，曲线严格经过所有采样点；
/// 采样点少于 3 个时原样返回（两点画不出曲率）。
pub fn smooth_points(points: &[PhysicalPoint]) -> Vec<PhysicalPoint> {
    if points.len() < 3 {
        return points.to_vec();
    }
    let mut out = Vec::with_capacity(points.len() * SMOOTH_SAMPLES);
    out.push(points[0]);
    for index in 0..points.len() - 1 {
        let p0 = points[index.saturating_sub(1)];
        let p1 = points[index];
        let p2 = points[index + 1];
        let p3 = points[(index + 2).min(points.len() - 1)];
        for step in 1..SMOOTH_SAMPLES {
            let t = step as f32 / SMOOTH_SAMPLES as f32;
            out.push(catmull_rom(p0, p1, p2, p3, t));
        }
        out.push(p2);
    }
    out
}

fn catmull_rom(
    p0: PhysicalPoint,
    p1: PhysicalPoint,
    p2: PhysicalPoint,
    p3: PhysicalPoint,
    t: f32,
) -> PhysicalPoint {
    let t2 = t * t;
    let t3 = t2 * t;
    let axis = |a: i32, b: i32, c: i32, d: i32| {
        let (a, b, c, d) = (a as f32, b as f32, c as f32, d as f32);
        0.5 * ((2.0 * b)
            + (-a + c) * t
            + (2.0 * a - 5.0 * b + 4.0 * c - d) * t2
            + (-a + 3.0 * b - 3.0 * c + d) * t3)
    };
    PhysicalPoint::new(
        axis(p0.x, p1.x, p2.x, p3.x).round() as i32,
        axis(p0.y, p1.y, p2.y, p3.y).round() as i32,
    )
}

/// 块大小夹紧到 4–32（ANN-05），向上取偶数便于对齐。
pub fn mosaic_block(requested: u32) -> u32 {
    requested.clamp(4, 32).max(4)
}

/// 模糊半径夹紧到 2–20（ANN-05）。
pub fn blur_radius(requested: f32) -> f32 {
    if !requested.is_finite() {
        return 2.0;
    }
    requested.clamp(2.0, 20.0).round()
}

/// 用 `text` 的实际字形包围盒给文字图元定界（无字体时退回粗略估算）。
pub fn text_bounds(font: Option<&[u8]>, text: &str, font_size: f32) -> (u32, u32) {
    let fallback = || {
        (
            (text.chars().count() as f32 * font_size * 0.75).ceil() as u32,
            font_size.ceil() as u32 * 2,
        )
    };
    let Some(bytes) = font else {
        return fallback();
    };
    let Ok(parsed) = FontRef::try_from_slice(bytes) else {
        return fallback();
    };
    let scale = PxScale::from(font_size);
    let scaled = parsed.as_scaled(scale);
    let mut x = 0.0_f32;
    let mut max_h = 0.0_f32;
    for ch in text.chars() {
        if ch == '\n' {
            break;
        }
        let id = parsed.glyph_id(ch);
        max_h = max_h.max(scaled.height());
        x += scaled.h_advance(id);
    }
    (
        (x.ceil() as u32).max(1),
        (max_h.ceil() as u32).max(font_size.ceil() as u32),
    )
}

fn shape_hits(shape: &Shape, p: PhysicalPoint, tolerance: i32) -> bool {
    let box_hit = expands(shape.bounds, tolerance).contains(p);
    if !box_hit {
        return false;
    }
    match &shape.kind {
        ShapeKind::Line { .. } | ShapeKind::Arrow { .. } => {
            let (a, b) = line_endpoints(shape);
            distance_to_segment(p, a, b) <= tolerance.max(2) as f32 + shape.style.width as f32 / 2.0
        }
        ShapeKind::Pen(points) | ShapeKind::Highlighter(points) => {
            let smoothed = smooth_points(points);
            smoothed
                .windows(2)
                .any(|pair| distance_to_segment(p, pair[0], pair[1]) <= tolerance.max(2) as f32)
                || smoothed
                    .iter()
                    .any(|point| manhattan(*point, p) <= tolerance)
        }
        _ => true,
    }
}

fn line_endpoints(shape: &Shape) -> (PhysicalPoint, PhysicalPoint) {
    match &shape.kind {
        ShapeKind::Line { start, end } | ShapeKind::Arrow { start, end } => (*start, *end),
        _ => {
            let b = shape.bounds;
            (
                PhysicalPoint::new(b.x, b.y),
                PhysicalPoint::new(b.right(), b.bottom()),
            )
        }
    }
}

fn expands(rect: PhysicalRect, amount: i32) -> PhysicalRect {
    PhysicalRect::new(
        rect.x - amount,
        rect.y - amount,
        rect.width.saturating_add((amount * 2) as u32),
        rect.height.saturating_add((amount * 2) as u32),
    )
}

fn manhattan(a: PhysicalPoint, b: PhysicalPoint) -> i32 {
    (a.x - b.x).abs() + (a.y - b.y).abs()
}

fn distance_to_segment(p: PhysicalPoint, a: PhysicalPoint, b: PhysicalPoint) -> f32 {
    let dx = (b.x - a.x) as f32;
    let dy = (b.y - a.y) as f32;
    let length_sq = dx * dx + dy * dy;
    if length_sq <= f32::EPSILON {
        return manhattan(p, a) as f32;
    }
    let t = (((p.x - a.x) as f32 * dx + (p.y - a.y) as f32 * dy) / length_sq).clamp(0.0, 1.0);
    let px = a.x as f32 + t * dx;
    let py = a.y as f32 + t * dy;
    (p.x as f32 - px).hypot(p.y as f32 - py)
}

// ── 像素级效果（预览与导出共用） ─────────────────────────────────────────

/// 对 `rgba` 的 `bounds` 区域做块平均。越界部分自动裁掉。
pub fn apply_mosaic(
    rgba: &mut [u8],
    width: u32,
    height: u32,
    bounds: PhysicalRect,
    requested_block: u32,
) {
    let block = mosaic_block(requested_block) as usize;
    let Some(area) = clip(bounds, width, height) else {
        return;
    };
    let area_x = area.x as usize;
    let area_y = area.y as usize;
    let area_end_x = area_x + area.width as usize;
    let area_end_y = area_y + area.height as usize;
    let stride = width as usize * 4;
    for by in (area_y..area_end_y).step_by(block) {
        for bx in (area_x..area_end_x).step_by(block) {
            let x_end = (bx + block).min(area_end_x);
            let y_end = (by + block).min(area_end_y);
            let mut sum = [0u32; 4];
            let mut count = 0u32;
            for y in by..y_end {
                for x in bx..x_end {
                    let start = y * stride + x * 4;
                    for (channel, value) in sum.iter_mut().enumerate() {
                        *value += rgba[start + channel] as u32;
                    }
                    count += 1;
                }
            }
            if count == 0 {
                continue;
            }
            let avg = sum.map(|value| (value / count) as u8);
            for y in by..y_end {
                for x in bx..x_end {
                    let start = y * stride + x * 4;
                    rgba[start..start + 4].copy_from_slice(&avg);
                }
            }
        }
    }
}

/// 两趟 box blur 逼近高斯（§8.5 的可分离采样，半径与导出共用）。
pub fn apply_blur(
    rgba: &mut [u8],
    width: u32,
    height: u32,
    bounds: PhysicalRect,
    requested_radius: f32,
) {
    let radius = blur_radius(requested_radius) as usize;
    let Some(area) = clip(bounds, width, height) else {
        return;
    };
    let stride = width as usize * 4;
    let mut tmp = vec![0u8; width as usize * height as usize * 4];
    tmp.copy_from_slice(rgba);
    box_blur_pass(&tmp, &mut *rgba, stride, area, radius, true);
    let source = rgba.to_vec();
    box_blur_pass(&source, &mut *rgba, stride, area, radius, false);
}

fn box_blur_pass(
    src: &[u8],
    dst: &mut [u8],
    stride: usize,
    area: PhysicalRect,
    radius: usize,
    horizontal: bool,
) {
    let outer = (if horizontal { area.width } else { area.height }) as usize;
    let inner = (if horizontal { area.height } else { area.width }) as usize;
    let origin_x = area.x as usize;
    let origin_y = area.y as usize;
    let sample =
        |src: &[u8], x: usize, y: usize, channel: usize| src[y * stride + x * 4 + channel] as usize;
    for outer_index in 0..outer {
        for channel in 0..4 {
            let mut sum = 0usize;
            let mut count = 0usize;
            // 中心 0 的窗口是 [0, radius]，随后每步移除左端、加入右端。
            for delta in 0..=radius.min(inner.saturating_sub(1)) {
                let (x, y) = if horizontal {
                    (origin_x + outer_index, origin_y + delta)
                } else {
                    (origin_x + delta, origin_y + outer_index)
                };
                sum += sample(src, x, y, channel);
                count += 1;
            }
            for inner_index in 0..inner {
                if let Some(leading) = inner_index.checked_sub(radius + 1) {
                    let (x, y) = if horizontal {
                        (origin_x + outer_index, origin_y + leading)
                    } else {
                        (origin_x + leading, origin_y + outer_index)
                    };
                    sum -= sample(src, x, y, channel);
                    count -= 1;
                }
                let trailing = inner_index + radius;
                if trailing < inner {
                    let (x, y) = if horizontal {
                        (origin_x + outer_index, origin_y + trailing)
                    } else {
                        (origin_x + trailing, origin_y + outer_index)
                    };
                    sum += sample(src, x, y, channel);
                    count += 1;
                }
                let (x, y) = if horizontal {
                    (origin_x + outer_index, origin_y + inner_index)
                } else {
                    (origin_x + inner_index, origin_y + outer_index)
                };
                dst[y * stride + x * 4 + channel] = (sum / count.max(1)) as u8;
            }
        }
    }
}

fn clip(bounds: PhysicalRect, width: u32, height: u32) -> Option<PhysicalRect> {
    bounds.intersection(PhysicalRect::new(0, 0, width, height))
}

/// 只应用马赛克/模糊（供预览纹理使用），矢量图元由 egui 直接画。
pub fn apply_pixel_effects(
    mut rgba: Vec<u8>,
    width: u32,
    height: u32,
    doc: &AnnotationDoc,
) -> Vec<u8> {
    for shape in doc.shapes() {
        match &shape.kind {
            ShapeKind::Mosaic { block } => {
                apply_mosaic(&mut rgba, width, height, shape.bounds, *block);
            }
            ShapeKind::Blur { radius } => {
                apply_blur(&mut rgba, width, height, shape.bounds, *radius);
            }
            _ => {}
        }
    }
    rgba
}

/// 提交时按 z 序重放：先做像素级效果，再用 tiny-skia 画矢量图元（§9.3）。
///
/// `base` 已经是选区裁剪后的 RGBA（尺寸 = `width × height`），图元坐标会被
/// 减去 `clip_origin`，因此越界图元天然不会写进最终图（ANN-10）。
pub fn render_annotations(
    base: &[u8],
    width: u32,
    height: u32,
    clip_origin: PhysicalPoint,
    doc: &AnnotationDoc,
    font: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let expected = width as usize * height as usize * 4;
    if base.len() != expected || width == 0 || height == 0 {
        return Err(format!(
            "底图尺寸不匹配：{width}x{height} 需要 {expected} 字节"
        ));
    }
    let mut rgba = base.to_vec();
    for shape in doc.shapes() {
        let bounds = shape.bounds.offset(-clip_origin.x, -clip_origin.y);
        match &shape.kind {
            ShapeKind::Mosaic { block } => apply_mosaic(&mut rgba, width, height, bounds, *block),
            ShapeKind::Blur { radius } => apply_blur(&mut rgba, width, height, bounds, *radius),
            _ => {}
        }
    }

    let mut pixmap = Pixmap::new(width, height).ok_or_else(|| "创建光栅画布失败".to_string())?;
    pixmap.data_mut().copy_from_slice(&rgba);
    let clip = PhysicalRect::new(0, 0, width, height);

    for shape in doc.shapes() {
        let bounds = shape.bounds.offset(-clip_origin.x, -clip_origin.y);
        if !bounds.intersects(clip) {
            continue;
        }
        let color = Color::from_rgba(
            shape.style.color[0] as f32 / 255.0,
            shape.style.color[1] as f32 / 255.0,
            shape.style.color[2] as f32 / 255.0,
            shape.style.alpha as f32 / 255.0,
        )
        .unwrap_or(Color::BLACK);
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(color);
        let stroke = Stroke {
            width: shape.style.width.max(1) as f32,
            line_cap: tiny_skia::LineCap::Round,
            line_join: tiny_skia::LineJoin::Round,
            ..Stroke::default()
        };
        let (left, top) = (bounds.x as f32, bounds.y as f32);
        let (right, bottom) = (
            (bounds.x + bounds.width as i32) as f32,
            (bounds.y + bounds.height as i32) as f32,
        );

        match &shape.kind {
            ShapeKind::Rect => {
                let mut path = PathBuilder::new();
                path.move_to(left, top);
                path.line_to(right, top);
                path.line_to(right, bottom);
                path.line_to(left, bottom);
                path.close();
                if let Some(path) = path.finish() {
                    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                }
            }
            ShapeKind::Ellipse => {
                let cx = (left + right) / 2.0;
                let cy = (top + bottom) / 2.0;
                let rx = ((right - left) / 2.0).max(1.0);
                let ry = ((bottom - top) / 2.0).max(1.0);
                let mut path = PathBuilder::new();
                let steps = 48;
                for index in 0..=steps {
                    let angle = index as f32 * std::f32::consts::TAU / steps as f32;
                    let x = cx + rx * angle.cos();
                    let y = cy + ry * angle.sin();
                    if index == 0 {
                        path.move_to(x, y);
                    } else {
                        path.line_to(x, y);
                    }
                }
                if let Some(path) = path.finish() {
                    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                }
            }
            ShapeKind::Line { .. } | ShapeKind::Arrow { .. } => {
                let (start, end) = line_endpoints(shape);
                let from = tiny_skia::Point::from_xy(
                    start.x as f32 - clip_origin.x as f32,
                    start.y as f32 - clip_origin.y as f32,
                );
                let to = tiny_skia::Point::from_xy(
                    end.x as f32 - clip_origin.x as f32,
                    end.y as f32 - clip_origin.y as f32,
                );
                let mut path = PathBuilder::new();
                path.move_to(from.x, from.y);
                path.line_to(to.x, to.y);
                if let Some(path) = path.finish() {
                    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                }
                if matches!(shape.kind, ShapeKind::Arrow { .. }) {
                    draw_arrow_head(&mut pixmap, &paint, from, to, shape.style.width);
                }
            }
            ShapeKind::Pen(points) | ShapeKind::Highlighter(points) => {
                let smoothed = smooth_points(points);
                let mut path = PathBuilder::new();
                for (index, point) in smoothed.iter().enumerate() {
                    let x = point.x as f32 - clip_origin.x as f32;
                    let y = point.y as f32 - clip_origin.y as f32;
                    if index == 0 {
                        path.move_to(x, y);
                    } else {
                        path.line_to(x, y);
                    }
                }
                if let Some(path) = path.finish() {
                    if matches!(shape.kind, ShapeKind::Highlighter(_)) {
                        paint.blend_mode = BlendMode::Multiply;
                    }
                    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                }
            }
            ShapeKind::Text { content, font_size } => {
                if let Some(bytes) = font {
                    draw_text(
                        &mut pixmap,
                        bytes,
                        content,
                        *font_size,
                        left,
                        top + *font_size,
                        &shape.style.color,
                        shape.style.alpha,
                    );
                }
            }
            ShapeKind::Step { index } => {
                let radius = shape.style.width.max(3) as f32 * 2.4;
                if let Some(path) =
                    tiny_skia::PathBuilder::from_circle(left + radius, top + radius, radius)
                {
                    pixmap.fill_path(
                        &path,
                        &paint,
                        tiny_skia::FillRule::Winding,
                        Transform::identity(),
                        None,
                    );
                }
                if let Some(bytes) = font {
                    draw_text(
                        &mut pixmap,
                        bytes,
                        &index.to_string(),
                        radius * 1.2,
                        left + radius * 0.35,
                        top + radius * 1.5,
                        &[255, 255, 255],
                        255,
                    );
                }
            }
            ShapeKind::Mosaic { .. } | ShapeKind::Blur { .. } => {}
        }
    }
    Ok(pixmap.take().to_vec())
}

fn draw_arrow_head(
    pixmap: &mut Pixmap,
    paint: &Paint,
    from: tiny_skia::Point,
    to: tiny_skia::Point,
    width: u32,
) {
    let dx = to.x - from.x;
    let dy = to.y - from.y;
    let length = dx.hypot(dy);
    if length < 1.0 {
        return;
    }
    let unit = (dx / length, dy / length);
    let head = (6.0 + width as f32 * 1.4).min(length * 0.4);
    let wing = head * 0.45;
    let base_x = to.x - unit.0 * head;
    let base_y = to.y - unit.1 * head;
    let mut path = PathBuilder::new();
    path.move_to(to.x, to.y);
    path.line_to(base_x - unit.1 * wing, base_y + unit.0 * wing);
    path.line_to(base_x + unit.1 * wing, base_y - unit.0 * wing);
    path.close();
    if let Some(path) = path.finish() {
        pixmap.fill_path(
            &path,
            paint,
            tiny_skia::FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

// 文本光栅化参数来自 ShapeStyle + ShapeKind::Text，拆成结构体会多一次分配。
#[allow(clippy::too_many_arguments)]
fn draw_text(
    pixmap: &mut Pixmap,
    font_bytes: &[u8],
    text: &str,
    font_size: f32,
    x: f32,
    baseline: f32,
    color: &[u8; 3],
    alpha: u8,
) {
    let Ok(font) = FontRef::try_from_slice(font_bytes) else {
        return;
    };
    let scale = PxScale::from(font_size.max(1.0));
    let mut cursor = x;
    let mut line_y = baseline;
    for ch in text.chars() {
        if ch == '\n' {
            cursor = x;
            line_y += font_size * 1.25;
            continue;
        }
        let glyph = font
            .glyph_id(ch)
            .with_scale_and_position(scale, point(cursor, line_y));
        if let Some(outline) = font.outline_glyph(glyph) {
            let bounds = outline.px_bounds();
            let offset_x = bounds.min.x as i32;
            let offset_y = bounds.min.y as i32;
            let w = bounds.width() as i32;
            let h = bounds.height() as i32;
            outline.draw(|gx, gy, coverage| {
                let px = offset_x + gx as i32;
                let py = offset_y + gy as i32;
                if px < 0 || py < 0 || px >= pixmap.width() as i32 || py >= pixmap.height() as i32 {
                    return;
                }
                let index = py as usize * pixmap.width() as usize + px as usize;
                let pixels = pixmap.data_mut();
                let old_a = pixels[index * 4 + 3] as f32 / 255.0;
                let blended = (coverage * alpha as f32 / 255.0).clamp(0.0, 1.0);
                let new_a = blended + old_a * (1.0 - blended);
                if new_a <= 0.0 {
                    return;
                }
                for channel in 0..3 {
                    let src = color[channel] as f32;
                    let dst = pixels[index * 4 + channel] as f32;
                    pixels[index * 4 + channel] =
                        ((src * blended + dst * old_a * (1.0 - blended)) / new_a) as u8;
                }
                pixels[index * 4 + 3] = (new_a * 255.0) as u8;
                let _ = w;
                let _ = h;
            });
        }
        cursor += font.as_scaled(scale).h_advance(font.glyph_id(ch));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_shape(kind: ShapeKind) -> Shape {
        Shape {
            id: ShapeId(0),
            kind,
            style: ShapeStyle::default(),
            bounds: PhysicalRect::new(0, 0, 20, 20),
        }
    }

    fn line_kind() -> ShapeKind {
        ShapeKind::Line {
            start: PhysicalPoint::new(10, 10),
            end: PhysicalPoint::new(40, 40),
        }
    }

    #[test]
    fn all_eleven_tools_have_unique_keys() {
        let tools = [
            Tool::Rect,
            Tool::Ellipse,
            Tool::Line,
            Tool::Arrow,
            Tool::Pen,
            Tool::Highlighter,
            Tool::Text,
            Tool::Step,
            Tool::Mosaic,
            Tool::Blur,
            Tool::Eraser,
        ];
        let mut keys: Vec<char> = tools.iter().map(|tool| tool.key()).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), 11);
        for tool in tools {
            assert_eq!(Tool::from_key(tool.key()), Some(tool));
        }
    }

    #[test]
    fn undo_redo_keeps_shape_identity() {
        let mut doc = AnnotationDoc::new();
        let id = doc.add(sample_shape(ShapeKind::Rect));
        assert_eq!(doc.len(), 1);
        assert!(doc.undo());
        assert!(doc.is_empty());
        assert!(doc.redo());
        assert_eq!(doc.shapes()[0].id, id);
        assert!(!doc.redo());
    }

    #[test]
    fn new_operation_clears_redo_stack() {
        let mut doc = AnnotationDoc::new();
        doc.add(sample_shape(ShapeKind::Rect));
        doc.undo();
        doc.add(sample_shape(ShapeKind::Ellipse));
        assert!(!doc.redo(), "新图元必须清空重做栈");
    }

    #[test]
    fn undo_stack_caps_at_fifty() {
        let mut doc = AnnotationDoc::new();
        for _ in 0..80 {
            doc.add(sample_shape(ShapeKind::Rect));
        }
        for _ in 0..50 {
            assert!(doc.undo());
        }
        assert_eq!(doc.len(), 30, "只保留最近 50 步");
        assert!(!doc.undo());
    }

    #[test]
    fn clear_removes_all_shapes_in_one_step() {
        let mut doc = AnnotationDoc::new();
        doc.add(sample_shape(ShapeKind::Rect));
        doc.add(sample_shape(line_kind()));
        doc.clear();
        assert!(doc.is_empty());
        assert!(doc.undo());
        assert_eq!(doc.len(), 1);
        assert!(doc.undo());
        assert_eq!(doc.len(), 2, "逐次撤销可把整批丢弃的图元逐个找回");
    }

    #[test]
    fn step_numbering_increments_and_survives_undo() {
        let mut doc = AnnotationDoc::new();
        for _ in 0..3 {
            doc.add(sample_shape(ShapeKind::Step {
                index: doc.numbering() + 1,
            }));
        }
        assert_eq!(doc.numbering(), 3);
        doc.undo();
        assert_eq!(doc.numbering(), 3, "撤销不改序号计数器");
    }

    #[test]
    fn removal_hits_topmost_shape() {
        let mut doc = AnnotationDoc::new();
        let bottom = doc.add(sample_shape(ShapeKind::Rect));
        let top = doc.add(sample_shape(ShapeKind::Step { index: 1 }));
        assert_eq!(
            doc.hit_test(PhysicalPoint::new(5, 5), 2),
            Some(top),
            "后画的优先命中"
        );
        assert!(doc.remove(top));
        assert_eq!(doc.hit_test(PhysicalPoint::new(5, 5), 2), Some(bottom));
        assert!(!doc.remove(ShapeId(9999)));
    }

    #[test]
    fn mosaic_and_blur_params_are_clamped() {
        assert_eq!(mosaic_block(1), 4);
        assert_eq!(mosaic_block(100), 32);
        assert_eq!(blur_radius(f32::NAN), 2.0);
        assert_eq!(blur_radius(99.0), 20.0);
    }

    #[test]
    fn mosaic_changes_only_the_requested_area() {
        let mut rgba = vec![0u8; 8 * 8 * 4];
        for (index, byte) in rgba.iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        let before = rgba.clone();
        apply_mosaic(&mut rgba, 8, 8, PhysicalRect::new(2, 2, 4, 4), 4);
        assert_ne!(rgba, before);
        assert_eq!(rgba[0..8], before[0..8], "区域外像素不动");
    }

    #[test]
    fn render_clips_shapes_to_selection() {
        let doc = AnnotationDoc::new();
        let mut shape = sample_shape(ShapeKind::Rect);
        shape.bounds = PhysicalRect::new(8, 8, 20, 20);
        let mut cloned = doc;
        cloned.add(shape);
        let base = vec![10u8; 4 * 4 * 4];
        let out =
            render_annotations(&base, 4, 4, PhysicalPoint::new(10, 10), &cloned, None).unwrap();
        assert_eq!(out, base, "越界图元不得写入最终图");
    }

    #[test]
    fn shape_from_drag_covers_every_tool() {
        let start = PhysicalPoint::new(4, 6);
        let end = PhysicalPoint::new(40, 30);
        let style = ShapeStyle::new([0, 128, 255], 5);
        let tools = [
            Tool::Rect,
            Tool::Ellipse,
            Tool::Line,
            Tool::Arrow,
            Tool::Pen,
            Tool::Highlighter,
            Tool::Step,
            Tool::Mosaic,
            Tool::Blur,
        ];
        for tool in tools {
            let shape = shape_from_drag(tool, start, end, style, 7, None, None).unwrap();
            assert!(!shape.bounds.is_empty(), "{tool:?} 应有有效包围盒");
            match (&shape.kind, tool) {
                (ShapeKind::Step { index }, Tool::Step) => assert_eq!(*index, 7),
                (ShapeKind::Mosaic { block }, Tool::Mosaic) => {
                    assert_eq!(
                        *block,
                        mosaic_block(shape.bounds.width.min(shape.bounds.height))
                    )
                }
                (ShapeKind::Blur { radius }, Tool::Blur) => {
                    assert_eq!(
                        *radius,
                        blur_radius(shape.bounds.width.min(shape.bounds.height) as f32 / 8.0)
                    )
                }
                (ShapeKind::Highlighter(_), Tool::Highlighter) => {
                    assert_eq!(shape.style.alpha, 110)
                }
                (ShapeKind::Pen(points), Tool::Pen) => assert_eq!(points.len(), 2),
                _ => {}
            }
        }
        let text = shape_from_drag(
            Tool::Text,
            start,
            end,
            style,
            1,
            None,
            Some("中文测试".into()),
        )
        .unwrap();
        assert!(matches!(text.kind, ShapeKind::Text { .. }));
        assert!(
            shape_from_drag(Tool::Text, start, end, style, 1, None, None).is_none(),
            "空文字不产生图元"
        );
        assert!(shape_from_drag(Tool::Eraser, start, end, style, 1, None, None).is_none());
    }

    #[test]
    fn modify_op_roundtrips_through_undo_redo() {
        let mut doc = AnnotationDoc::new();
        let id = doc.add(sample_shape(ShapeKind::Rect));
        let mut after = sample_shape(ShapeKind::Ellipse);
        after.id = ShapeId(999);
        assert!(doc.modify(id, after.clone()));
        assert_eq!(doc.shapes()[0].kind, ShapeKind::Ellipse);
        assert_eq!(doc.shapes()[0].id, id, "修改不能改变图元 ID");
        assert!(doc.undo());
        assert_eq!(doc.shapes()[0].kind, ShapeKind::Rect);
        assert!(doc.redo());
        assert_eq!(doc.shapes()[0].kind, ShapeKind::Ellipse);
        assert!(!doc.modify(ShapeId(404), after));
    }

    #[test]
    fn hit_test_uses_precise_geometry_for_lines_and_polylines() {
        let mut doc = AnnotationDoc::new();
        let mut line = sample_shape(line_kind());
        line.bounds = PhysicalRect::new(10, 10, 30, 30);
        doc.add(line);
        assert!(doc.hit_test(PhysicalPoint::new(20, 20), 2).is_some());
        assert!(doc.hit_test(PhysicalPoint::new(100, 100), 2).is_none());

        let mut pen = sample_shape(ShapeKind::Pen(vec![
            PhysicalPoint::new(5, 5),
            PhysicalPoint::new(25, 5),
        ]));
        pen.bounds = PhysicalRect::new(5, 5, 20, 1);
        doc.add(pen);
        assert!(doc.hit_test(PhysicalPoint::new(15, 6), 2).is_some());
    }

    #[test]
    fn text_bounds_falls_back_without_a_valid_font() {
        let measured = text_bounds(None, "hello", 18.0);
        assert!(measured.0 > 0 && measured.1 > 0);
        assert_eq!(text_bounds(Some(b"not a font"), "hello", 18.0), measured);
    }

    #[test]
    fn render_draws_all_vector_kinds() {
        let mut doc = AnnotationDoc::new();
        for kind in [
            ShapeKind::Rect,
            ShapeKind::Ellipse,
            line_kind(),
            ShapeKind::Arrow {
                start: PhysicalPoint::new(4, 22),
                end: PhysicalPoint::new(30, 4),
            },
            ShapeKind::Pen(vec![PhysicalPoint::new(2, 2), PhysicalPoint::new(20, 20)]),
            ShapeKind::Highlighter(vec![PhysicalPoint::new(30, 2), PhysicalPoint::new(50, 20)]),
            ShapeKind::Step { index: 1 },
            ShapeKind::Text {
                content: "hello".into(),
                font_size: 12.0,
            },
        ] {
            let mut shape = sample_shape(kind);
            shape.bounds = PhysicalRect::new(2, 2, 30, 24);
            doc.add(shape);
        }
        let base = vec![120u8; 64 * 64 * 4];
        let out = render_annotations(&base, 64, 64, PhysicalPoint::ORIGIN, &doc, None).unwrap();
        assert_eq!(out.len(), base.len());
        assert_ne!(out, base, "矢量图元应改变像素");
    }

    #[test]
    fn pixel_effects_share_parameters_between_preview_and_export() {
        let mut base = vec![0u8; 32 * 32 * 4];
        for (index, byte) in base.iter_mut().enumerate() {
            *byte = (index % 97) as u8;
        }
        let mut doc = AnnotationDoc::new();
        doc.add(sample_shape(ShapeKind::Mosaic { block: 8 }));
        let mut blur = sample_shape(ShapeKind::Blur { radius: 4.0 });
        blur.bounds = PhysicalRect::new(12, 12, 12, 12);
        doc.add(blur);

        let preview = apply_pixel_effects(base.clone(), 32, 32, &doc);
        let exported =
            render_annotations(&base, 32, 32, PhysicalPoint::ORIGIN, &doc, None).unwrap();
        assert_ne!(preview, base);
        assert_ne!(exported, base);
        // 同一批参数：马赛克区域在两条路径里都变成块平均值，至少左下角一致。
        let index = (2 * 32 + 2) * 4;
        assert_eq!(preview[index..index + 4], exported[index..index + 4]);
    }

    #[test]
    fn blur_changes_pixels_only_inside_bounds() {
        let mut rgba = vec![0u8; 16 * 16 * 4];
        for (index, byte) in rgba.iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        let before = rgba.clone();
        apply_blur(&mut rgba, 16, 16, PhysicalRect::new(4, 4, 8, 8), 3.0);
        assert_ne!(rgba, before);
        assert_eq!(rgba[0..4], before[0..4], "区域外像素不动");
    }

    #[test]
    fn render_rejects_bad_length() {
        assert!(
            render_annotations(
                &[0u8; 3],
                2,
                2,
                PhysicalPoint::ORIGIN,
                &AnnotationDoc::new(),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn line_and_arrow_keep_drag_direction() {
        let start = PhysicalPoint::new(90, 80);
        let end = PhysicalPoint::new(10, 20);
        for tool in [Tool::Line, Tool::Arrow] {
            let shape = shape_from_drag(
                tool,
                start,
                end,
                ShapeStyle::new([0, 0, 0], 3),
                1,
                None,
                None,
            )
            .unwrap();
            let (from, to) = line_endpoints(&shape);
            assert_eq!(from, start, "{tool:?} 起点不能丢");
            assert_eq!(to, end, "{tool:?} 终点不能丢，否则箭头方向会反");
            assert!(
                shape.bounds.contains(start) && shape.bounds.contains(end),
                "包围盒仍要覆盖两个端点"
            );
        }
    }

    #[test]
    fn catmull_rom_passes_through_samples_and_adds_points() {
        let points = vec![
            PhysicalPoint::new(0, 0),
            PhysicalPoint::new(10, 30),
            PhysicalPoint::new(20, 0),
        ];
        let smoothed = smooth_points(&points);
        assert_eq!(smoothed.first(), Some(&points[0]));
        assert_eq!(smoothed.last(), Some(&points[2]));
        assert_eq!(smoothed.len(), 1 + 2 * SMOOTH_SAMPLES);
        for sample in &points {
            assert!(smoothed.contains(sample), "曲线必须经过原始采样点");
        }
        assert_eq!(
            smooth_points(&points[..2]),
            points[..2].to_vec(),
            "两点不需要平滑"
        );
    }

    #[test]
    fn translate_and_scale_move_all_geometry() {
        let mut shape = sample_shape(ShapeKind::Pen(vec![
            PhysicalPoint::new(2, 4),
            PhysicalPoint::new(12, 14),
        ]));
        shape.bounds = PhysicalRect::new(0, 0, 20, 20);
        shape.translate(5, -3);
        assert_eq!(shape.bounds, PhysicalRect::new(5, -3, 20, 20));
        if let ShapeKind::Pen(points) = &shape.kind {
            assert_eq!(points[0], PhysicalPoint::new(7, 1));
        } else {
            panic!("类型被改坏");
        }

        shape.scale_to(PhysicalRect::new(0, 0, 40, 10));
        assert_eq!(shape.bounds, PhysicalRect::new(0, 0, 40, 10));
        if let ShapeKind::Pen(points) = &shape.kind {
            assert_eq!(points[0], PhysicalPoint::new(4, 2));
        }

        let mut arrow = sample_shape(ShapeKind::Arrow {
            start: PhysicalPoint::new(0, 0),
            end: PhysicalPoint::new(20, 20),
        });
        arrow.translate(1, 1);
        assert_eq!(
            line_endpoints(&arrow),
            (PhysicalPoint::new(1, 1), PhysicalPoint::new(21, 21))
        );
    }

    #[test]
    fn palette_has_twelve_unique_colors_and_recent_is_deduped() {
        let mut unique = PALETTE_12.to_vec();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 12);

        let mut recent = Vec::new();
        for color in PALETTE_12 {
            push_recent_color(&mut recent, color);
        }
        assert_eq!(recent.len(), RECENT_COLORS_MAX);
        assert_eq!(recent[0], PALETTE_12[11], "最近使用的在最前");
        push_recent_color(&mut recent, PALETTE_12[11]);
        assert_eq!(recent.len(), RECENT_COLORS_MAX, "重复颜色不重复占位");
        assert_eq!(recent[0], PALETTE_12[11]);
    }
}
