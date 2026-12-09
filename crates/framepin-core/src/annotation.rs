//! M3 标注引擎：图元、编辑操作、命中测试与 CPU 光栅化（§5.2 / §9.3）。
//!
//! 约束：本模块只处理物理像素与字节，不碰窗口、不碰文件系统。
//! 预览（egui）与导出（tiny-skia）共用同一份几何参数，避免两条路径算出的
//! 形状对不上。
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

/// 9 种标注工具（§5.6 的键位；`Eraser` 是删除工具，不产生图元）。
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
    Eraser,
}

impl Tool {
    /// v1 固定的覆盖层键位（§5.6）。`0` 专属于橡皮擦，不再当线宽减号。
    pub const fn key(self) -> char {
        match self {
            Self::Rect => 'q',
            Self::Ellipse => 'w',
            // 规格书 §5.6：E = 箭头，R = 直线。两者不能互换。
            Self::Arrow => 'e',
            Self::Line => 'r',
            Self::Pen => 't',
            Self::Highlighter => 'y',
            Self::Text => 'u',
            Self::Step => 'i',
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
            Self::Eraser,
        ]
        .into_iter()
        .find(|tool| tool.key() == key)
    }

    pub fn label_zh(self) -> &'static str {
        use crate::i18n::{Key, tr};
        tr(match self {
            Self::Rect => Key::ToolRect,
            Self::Ellipse => Key::ToolEllipse,
            Self::Line => Key::ToolLine,
            Self::Arrow => Key::ToolArrow,
            Self::Pen => Key::ToolPen,
            Self::Highlighter => Key::ToolHighlighter,
            Self::Text => Key::ToolText,
            Self::Step => Key::ToolStep,
            Self::Eraser => Key::ToolEraser,
        })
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

    /// ANN-04：重置序号计数器，下一次序号从 1 开始；已有图元不变。
    pub fn reset_numbering(&mut self) {
        self.numbering = 0;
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

/// 用 `text` 的实际字形包围盒给文字图元定界（无字体时退回粗略估算）。
pub fn text_bounds(font: Option<&[u8]>, text: &str, font_size: f32) -> (u32, u32) {
    let fallback = || {
        let lines = text.lines().count().max(1);
        let max_chars = text
            .lines()
            .map(|line| line.chars().count())
            .max()
            .unwrap_or(0);
        (
            (max_chars as f32 * font_size * 0.75).ceil() as u32,
            (lines as f32 * font_size * 1.25).ceil() as u32,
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
    let mut line_width = 0.0_f32;
    let mut max_width = 0.0_f32;
    let mut lines = 1u32;
    for ch in text.chars() {
        if ch == '\n' {
            max_width = max_width.max(line_width);
            line_width = 0.0;
            lines = lines.saturating_add(1);
            continue;
        }
        line_width += scaled.h_advance(parsed.glyph_id(ch));
    }
    max_width = max_width.max(line_width);
    // 与 `draw_text` 的换行间距保持一致：每行 1.25 倍字号。
    let height = (lines as f32 * font_size * 1.25).ceil();
    (
        (max_width.ceil() as u32).max(1),
        (height.max(scaled.height().ceil()) as u32).max(1),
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

/// 箭头头部几何：tip 在终点，base 是三角形底边中点，left/right 是两翼。
///
/// 预览（egui）与导出（tiny-skia）共用这一份计算，避免两边头部大小/方向不一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArrowHead {
    pub tip: PhysicalPoint,
    pub base: PhysicalPoint,
    pub left: PhysicalPoint,
    pub right: PhysicalPoint,
}

pub fn arrow_head(start: PhysicalPoint, end: PhysicalPoint, width: u32) -> Option<ArrowHead> {
    let dx = (end.x - start.x) as f32;
    let dy = (end.y - start.y) as f32;
    let length = dx.hypot(dy);
    if length < 1.0 {
        return None;
    }
    let unit = (dx / length, dy / length);
    // 头部至少 8px、约线宽的 3 倍；短箭头限制在长度的 50% 内。
    let head = (width.max(1) as f32 * 3.0).max(8.0).min(length * 0.5);
    let wing = head * 0.55;
    let base = PhysicalPoint::new(
        (end.x as f32 - unit.0 * head).round() as i32,
        (end.y as f32 - unit.1 * head).round() as i32,
    );
    let left = PhysicalPoint::new(
        (base.x as f32 - unit.1 * wing).round() as i32,
        (base.y as f32 + unit.0 * wing).round() as i32,
    );
    let right = PhysicalPoint::new(
        (base.x as f32 + unit.1 * wing).round() as i32,
        (base.y as f32 - unit.0 * wing).round() as i32,
    );
    Some(ArrowHead {
        tip: end,
        base,
        left,
        right,
    })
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

/// 提交时按 z 序重放：用 tiny-skia 画矢量图元（§9.3）。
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
    let rgba = base.to_vec();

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
                let map = |point: PhysicalPoint| {
                    tiny_skia::Point::from_xy(
                        point.x as f32 - clip_origin.x as f32,
                        point.y as f32 - clip_origin.y as f32,
                    )
                };
                let head = if matches!(shape.kind, ShapeKind::Arrow { .. }) {
                    arrow_head(start, end, shape.style.width)
                } else {
                    None
                };
                // 线画到三角底边，避免粗线从箭头尖端穿出。
                let line_end = map(head.map_or(end, |head| head.base));
                let from = map(start);
                let mut path = PathBuilder::new();
                path.move_to(from.x, from.y);
                path.line_to(line_end.x, line_end.y);
                if let Some(path) = path.finish() {
                    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                }
                if let Some(head) = head {
                    let tip = map(head.tip);
                    let left = map(head.left);
                    let right = map(head.right);
                    let mut triangle = PathBuilder::new();
                    triangle.move_to(tip.x, tip.y);
                    triangle.line_to(left.x, left.y);
                    triangle.line_to(right.x, right.y);
                    triangle.close();
                    if let Some(triangle) = triangle.finish() {
                        pixmap.fill_path(
                            &triangle,
                            &paint,
                            tiny_skia::FillRule::Winding,
                            Transform::identity(),
                            None,
                        );
                    }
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
        }
    }
    Ok(pixmap.take().to_vec())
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
    fn tool_keys_match_spec_table() {
        // 规格书 §5.6 的映射必须逐项一致：E 是箭头，R 是直线。
        for (key, tool) in [
            ('q', Tool::Rect),
            ('w', Tool::Ellipse),
            ('e', Tool::Arrow),
            ('r', Tool::Line),
            ('t', Tool::Pen),
            ('y', Tool::Highlighter),
            ('u', Tool::Text),
            ('i', Tool::Step),
            ('0', Tool::Eraser),
        ] {
            assert_eq!(Tool::from_key(key), Some(tool), "{key} 应映射到 {tool:?}");
            assert_eq!(tool.key(), key, "{tool:?} 的键位应为 {key}");
        }
    }

    #[test]
    fn all_nine_tools_have_unique_keys() {
        let tools = [
            Tool::Rect,
            Tool::Ellipse,
            Tool::Line,
            Tool::Arrow,
            Tool::Pen,
            Tool::Highlighter,
            Tool::Text,
            Tool::Step,
            Tool::Eraser,
        ];
        let mut keys: Vec<char> = tools.iter().map(|tool| tool.key()).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), 9);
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
    fn step_numbering_can_be_reset() {
        let mut doc = AnnotationDoc::new();
        doc.add(sample_shape(ShapeKind::Step { index: 1 }));
        doc.add(sample_shape(ShapeKind::Step { index: 2 }));
        assert_eq!(doc.numbering(), 2);
        doc.reset_numbering();
        assert_eq!(doc.numbering(), 0);
        doc.add(sample_shape(ShapeKind::Step {
            index: doc.numbering() + 1,
        }));
        assert_eq!(doc.numbering(), 1);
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
        ];
        for tool in tools {
            let shape = shape_from_drag(tool, start, end, style, 7, None, None).unwrap();
            assert!(!shape.bounds.is_empty(), "{tool:?} 应有有效包围盒");
            match (&shape.kind, tool) {
                (ShapeKind::Step { index }, Tool::Step) => assert_eq!(*index, 7),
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
    fn text_bounds_counts_multiple_lines() {
        let one = text_bounds(None, "hello", 18.0);
        let two = text_bounds(None, "hello\nworld", 18.0);
        assert!(
            two.1 >= one.1 * 2 - 2,
            "两行文字高度应约为一行两倍：{:?} vs {:?}",
            one,
            two
        );
        let long = text_bounds(None, "hello world", 18.0);
        assert!(long.0 > one.0, "宽度应按最长行计算");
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
    fn render_is_deterministic_and_png_has_selection_size() {
        let mut doc = AnnotationDoc::new();
        doc.add(sample_shape(ShapeKind::Rect));
        doc.add(Shape {
            id: ShapeId(0),
            kind: ShapeKind::Arrow {
                start: PhysicalPoint::new(2, 2),
                end: PhysicalPoint::new(60, 40),
            },
            style: ShapeStyle::new([0, 128, 255], 5),
            bounds: PhysicalRect::new(2, 2, 60, 40),
        });
        let base = vec![120u8; 64 * 64 * 4];
        let first = render_annotations(&base, 64, 64, PhysicalPoint::ORIGIN, &doc, None).unwrap();
        let second = render_annotations(&base, 64, 64, PhysicalPoint::ORIGIN, &doc, None).unwrap();
        assert_eq!(first, second, "同一文档同一底图必须逐像素确定");

        let png = crate::export::encode_png(64, 64, &first).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(
            u32::from_be_bytes(png[16..20].try_into().unwrap()),
            64,
            "导出宽度 = 选区宽度"
        );
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 64);
    }

    #[test]
    fn random_add_undo_redo_keeps_document_consistent() {
        let mut doc = AnnotationDoc::new();
        let mut seed = 0x1234_5678u64;
        for step in 0..120 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            match seed % 5 {
                0..=2 => {
                    let mut shape = sample_shape(ShapeKind::Rect);
                    shape.bounds = PhysicalRect::new(step % 20, 3, 10, 10);
                    doc.add(shape);
                }
                3 => {
                    doc.undo();
                }
                _ => {
                    doc.redo();
                }
            }
            // 任何时刻图元 ID 唯一，且数量不超过新增次数。
            let mut ids: Vec<ShapeId> = doc.shapes().iter().map(|shape| shape.id).collect();
            ids.sort_unstable();
            ids.dedup();
            assert_eq!(ids.len(), doc.len(), "图元 ID 不能重复");
        }
        // 新操作必须清空重做栈。
        doc.add(sample_shape(ShapeKind::Ellipse));
        assert!(!doc.redo());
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
    fn arrow_head_is_visible_and_points_to_drag_end_in_all_directions() {
        let start = PhysicalPoint::new(50, 50);
        for end in [
            PhysicalPoint::new(150, 50),
            PhysicalPoint::new(50, 150),
            PhysicalPoint::new(-50, 50),
            PhysicalPoint::new(50, -50),
            PhysicalPoint::new(150, 150),
        ] {
            let head = arrow_head(start, end, 3).expect("非零箭头必须有头部");
            assert_eq!(head.tip, end, "箭头尖端必须在拖拽终点");
            let dx = (end.x - start.x) as f32;
            let dy = (end.y - start.y) as f32;
            let len = dx.hypot(dy);
            let ux = dx / len;
            let uy = dy / len;
            // 两翼在线的两侧，且底边中点在线段上、位于终点之前。
            let cross_left =
                ux * (head.left.y - head.base.y) as f32 - uy * (head.left.x - head.base.x) as f32;
            let cross_right =
                ux * (head.right.y - head.base.y) as f32 - uy * (head.right.x - head.base.x) as f32;
            assert!(
                cross_left * cross_right < 0.0,
                "两翼必须在箭头轴线两侧：{head:?}"
            );
            let base_dist = ((head.base.x - start.x) as f32 * ux
                + (head.base.y - start.y) as f32 * uy)
                .hypot(0.0);
            assert!(
                base_dist > 0.0 && base_dist < len,
                "底边必须在线段内部：{head:?}"
            );
            // 宽度 3 时头部至少 8px，保证不会被线宽吞掉。
            let head_len = ((end.x - head.base.x) as f32).hypot((end.y - head.base.y) as f32);
            assert!(head_len >= 7.0, "头部长度过小：{head:?}");
        }
        assert!(arrow_head(start, start, 3).is_none(), "零长度不产生头部");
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
