//! 屏幕几何：一律物理像素，原点为虚拟桌面左上角（可为负）。

use std::fmt;

/// 物理像素坐标点。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct PhysicalPoint {
    pub x: i32,
    pub y: i32,
}

impl PhysicalPoint {
    pub const ORIGIN: Self = Self { x: 0, y: 0 };

    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    pub fn offset(self, dx: i32, dy: i32) -> Self {
        Self {
            x: self.x.saturating_add(dx),
            y: self.y.saturating_add(dy),
        }
    }
}

/// 物理像素尺寸。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct PhysicalSize {
    pub width: u32,
    pub height: u32,
}

impl PhysicalSize {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// 物理像素矩形。宽高为 0 视为空矩形。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct PhysicalRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl PhysicalRect {
    pub const ZERO: Self = Self {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    };

    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn from_point_size(origin: PhysicalPoint, size: PhysicalSize) -> Self {
        Self::new(origin.x, origin.y, size.width, size.height)
    }

    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub const fn size(self) -> PhysicalSize {
        PhysicalSize::new(self.width, self.height)
    }

    pub const fn origin(self) -> PhysicalPoint {
        PhysicalPoint::new(self.x, self.y)
    }

    /// 右边界（不含）。饱和处理，避免极端坐标溢出。
    pub fn right(self) -> i32 {
        let width = self.width.min(i32::MAX as u32) as i32;
        self.x.saturating_add(width)
    }

    /// 下边界（不含）。
    pub fn bottom(self) -> i32 {
        let height = self.height.min(i32::MAX as u32) as i32;
        self.y.saturating_add(height)
    }

    /// 半开区间判定：包含左/上边界，不包含右/下边界。
    pub fn contains(self, point: PhysicalPoint) -> bool {
        point.x >= self.x && point.x < self.right() && point.y >= self.y && point.y < self.bottom()
    }

    pub fn contains_rect(self, other: Self) -> bool {
        !other.is_empty()
            && other.x >= self.x
            && other.y >= self.y
            && other.right() <= self.right()
            && other.bottom() <= self.bottom()
    }

    pub fn intersects(self, other: Self) -> bool {
        self.intersection(other).is_some()
    }

    pub fn intersection(self, other: Self) -> Option<Self> {
        if self.is_empty() || other.is_empty() {
            return None;
        }
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        if right <= left || bottom <= top {
            return None;
        }
        Some(Self::new(
            left,
            top,
            (right - left) as u32,
            (bottom - top) as u32,
        ))
    }

    /// 并集。任一为空时返回另一个。
    pub fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let left = self.x.min(other.x);
        let top = self.y.min(other.y);
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        Self::new(left, top, (right - left) as u32, (bottom - top) as u32)
    }

    pub fn offset(self, dx: i32, dy: i32) -> Self {
        Self {
            x: self.x.saturating_add(dx),
            y: self.y.saturating_add(dy),
            ..self
        }
    }

    /// 向内收缩（负值为扩张）。收缩到非正尺寸时返回 `None`。
    pub fn inset(self, amount: i32) -> Option<Self> {
        let amount = i64::from(amount);
        let x = i64::from(self.x) + amount;
        let y = i64::from(self.y) + amount;
        let width = i64::from(self.width) - 2 * amount;
        let height = i64::from(self.height) - 2 * amount;
        if width <= 0 || height <= 0 {
            return None;
        }
        Some(Self {
            x: x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            y: y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            width: width.min(i64::from(u32::MAX)) as u32,
            height: height.min(i64::from(u32::MAX)) as u32,
        })
    }
}

/// 屏幕坐标系里的点（原点 = 主屏左上角，可为负）。规格书 §3.1 的 `ScreenSpace`。
///
/// 用 newtype 而不是裸 `PhysicalPoint`：两个空间混用是多屏 bug 的唯一来源，
/// 让编译器替人检查。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct ScreenPoint(pub PhysicalPoint);

/// 冻结帧坐标系里的点（原点 = 虚拟桌面包围盒左上角，恒非负）。§3.1 的 `FrameSpace`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct FramePoint(pub PhysicalPoint);

impl ScreenPoint {
    pub const fn new(x: i32, y: i32) -> Self {
        Self(PhysicalPoint::new(x, y))
    }

    /// 虚拟桌面包围盒左上角（ScreenSpace）→ 帧内坐标。
    pub fn to_frame(self, origin: PhysicalPoint) -> FramePoint {
        FramePoint(self.0.offset(-origin.x, -origin.y))
    }
}

impl FramePoint {
    pub const fn new(x: i32, y: i32) -> Self {
        Self(PhysicalPoint::new(x, y))
    }

    /// 帧内坐标 → 屏幕坐标。
    pub fn to_screen(self, origin: PhysicalPoint) -> ScreenPoint {
        ScreenPoint(self.0.offset(origin.x, origin.y))
    }
}

/// 矩形版本：`ScreenSpace` → `FrameSpace`。
pub fn screen_rect_to_frame(rect: PhysicalRect, origin: PhysicalPoint) -> PhysicalRect {
    rect.offset(-origin.x, -origin.y)
}

/// 矩形版本：`FrameSpace` → `ScreenSpace`。
pub fn frame_rect_to_screen(rect: PhysicalRect, origin: PhysicalPoint) -> PhysicalRect {
    rect.offset(origin.x, origin.y)
}

impl fmt::Display for PhysicalRect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{},{} {}x{}", self.x, self.y, self.width, self.height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contains_uses_half_open_interval() {
        let rect = PhysicalRect::new(10, 20, 100, 50);
        assert!(rect.contains(PhysicalPoint::new(10, 20)));
        assert!(rect.contains(PhysicalPoint::new(109, 69)));
        assert!(!rect.contains(PhysicalPoint::new(110, 69)));
        assert!(!rect.contains(PhysicalPoint::new(109, 70)));
    }

    #[test]
    fn empty_rect_contains_nothing() {
        let rect = PhysicalRect::new(0, 0, 0, 10);
        assert!(rect.is_empty());
        assert!(!rect.contains(PhysicalPoint::ORIGIN));
    }

    #[test]
    fn intersection_none_when_edges_touch() {
        let a = PhysicalRect::new(0, 0, 10, 10);
        let b = PhysicalRect::new(10, 0, 10, 10);
        assert_eq!(a.intersection(b), None);
        assert!(!a.intersects(b));
    }

    #[test]
    fn intersection_returns_overlap() {
        let a = PhysicalRect::new(0, 0, 10, 10);
        let b = PhysicalRect::new(5, 5, 10, 10);
        assert_eq!(a.intersection(b), Some(PhysicalRect::new(5, 5, 5, 5)));
    }

    #[test]
    fn union_ignores_empty_operand() {
        let a = PhysicalRect::new(-1920, 0, 1920, 1080);
        let empty = PhysicalRect::ZERO;
        assert_eq!(a.union(empty), a);
        assert_eq!(empty.union(a), a);
    }

    #[test]
    fn union_spans_negative_coordinates() {
        let left = PhysicalRect::new(-1920, 0, 1920, 1080);
        let main = PhysicalRect::new(0, 0, 2560, 1440);
        assert_eq!(left.union(main), PhysicalRect::new(-1920, 0, 4480, 1440));
    }

    #[test]
    fn offset_saturates_at_limits() {
        let rect = PhysicalRect::new(i32::MAX - 2, 0, 10, 10);
        assert_eq!(rect.offset(10, 0).x, i32::MAX);
    }

    #[test]
    fn screen_frame_points_roundtrip_with_negative_origin() {
        // 副屏在左：虚拟桌面原点为负，这正是"原点打架"最容易出错的场景。
        let origin = PhysicalPoint::new(-1920, -200);
        for point in [
            ScreenPoint::new(-1920, -200),
            ScreenPoint::new(0, 0),
            ScreenPoint::new(2560, 1440),
        ] {
            let frame = point.to_frame(origin);
            assert_eq!(frame.to_screen(origin), point);
        }
        let frame = ScreenPoint::new(-1920, -200).to_frame(origin);
        assert_eq!(frame, FramePoint::new(0, 0), "包围盒左上角对应帧内 (0,0)");
    }

    #[test]
    fn screen_frame_rects_roundtrip() {
        let origin = PhysicalPoint::new(-1920, 0);
        let screen_rect = PhysicalRect::new(-1000, 100, 800, 600);
        let frame = screen_rect_to_frame(screen_rect, origin);
        assert_eq!(frame, PhysicalRect::new(920, 100, 800, 600));
        assert_eq!(frame_rect_to_screen(frame, origin), screen_rect);
    }

    #[test]
    fn rect_accessors_and_containment() {
        let rect = PhysicalRect::new(10, 20, 100, 50);
        assert_eq!(rect.size(), PhysicalSize::new(100, 50));
        assert_eq!(rect.origin(), PhysicalPoint::new(10, 20));
        assert_eq!(
            PhysicalRect::from_point_size(PhysicalPoint::ORIGIN, rect.size()),
            PhysicalRect::new(0, 0, 100, 50)
        );
        assert!(rect.contains_rect(PhysicalRect::new(20, 30, 10, 10)));
        assert!(!rect.contains_rect(PhysicalRect::new(20, 30, 200, 10)));
        assert!(!rect.contains_rect(PhysicalRect::ZERO), "空矩形不算被包含");
    }

    #[test]
    fn display_matches_spec_format() {
        assert_eq!(
            PhysicalRect::new(-12, 34, 640, 480).to_string(),
            "-12,34 640x480"
        );
    }

    #[test]
    fn inset_collapses_to_none() {
        let rect = PhysicalRect::new(0, 0, 10, 10);
        assert_eq!(rect.inset(5), None);
        assert_eq!(rect.inset(4), Some(PhysicalRect::new(4, 4, 2, 2)));
        assert_eq!(rect.inset(-5), Some(PhysicalRect::new(-5, -5, 20, 20)));
    }
}
