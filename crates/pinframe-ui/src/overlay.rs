//! 截图覆盖层（M1 预览版）。
//!
//! 职责：把冻结帧铺满虚拟桌面、压暗、画选区，返回用户在 `ScreenSpace` 里选的矩形。
//! 不负责抓屏（`pinframe-win`）与提交（`pinframe-app`），也不做标注（M3）。
//!
//! **渲染后端说明**：M1 用 `softbuffer`（CPU 提交）先把交互与坐标链路跑通。规格书 §8.5 定的是
//! wgpu，换掉时只需重写本文件的 `Compositor::present` 一段；选区/输入/坐标逻辑不受影响。
//! 文字（尺寸标签、工具栏）与放大镜要排版，留到 M2 用 egui 一起做。

use std::num::NonZeroU32;
use std::sync::Arc;

use anyhow::{Context, Result};
use pinframe_platform::CapturedFrame;
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{CursorIcon, Window, WindowLevel};

use pinframe_core::geom::PhysicalRect;

/// 覆盖层要的一块冻结帧。宽高与 origin 都是 `ScreenSpace` 物理像素。
#[derive(Debug, Clone)]
pub struct FrozenFrame {
    pub width: u32,
    pub height: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub rgba: Arc<[u8]>,
    /// 各显示器的 `ScreenSpace` 矩形。`Ctrl+Shift+A` 按光标所在屏选全屏要用（CAP-06）；
    /// 为空时退化为「整块虚拟桌面」，不影响其他功能。
    pub monitors: Vec<PhysicalRect>,
}

impl FrozenFrame {
    pub fn new(width: u32, height: u32, origin_x: i32, origin_y: i32, rgba: Arc<[u8]>) -> Self {
        Self {
            width,
            height,
            origin_x,
            origin_y,
            rgba,
            monitors: Vec::new(),
        }
    }

    /// 带上显示器矩形（CAP-06 的按屏全选需要它）。
    pub fn with_monitors(mut self, monitors: Vec<PhysicalRect>) -> Self {
        self.monitors = monitors;
        self
    }

    pub fn bounds(&self) -> PhysicalRect {
        PhysicalRect::new(self.origin_x, self.origin_y, self.width, self.height)
    }
}

impl From<CapturedFrame> for FrozenFrame {
    fn from(frame: CapturedFrame) -> Self {
        let monitors = frame.monitors.iter().map(|m| m.bounds()).collect();
        Self::new(
            frame.width,
            frame.height,
            frame.origin_x,
            frame.origin_y,
            frame.rgba,
        )
        .with_monitors(monitors)
    }
}

/// 一次覆盖层的结局。`Selected` 里的矩形已经是 `ScreenSpace`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Cancelled,
    Selected(PhysicalRect),
}

/// 未选区的压暗系数（0.45 → 原亮度的 45%），与 §9.2「压暗」一致。
const DIM_PERCENT: u32 = 45;
/// 选区边框宽度（物理像素）。
const BORDER: i32 = 2;
/// 取消线（Esc）用；颜色是产品强调色 `#FF3B30`。
const ACCENT: u32 = 0x00FF_3B30;
const BORDER_COLOR: u32 = 0x00FF_FFFF;
const CROSSHAIR: u32 = 0x0080_8080;
/// 放大镜：光标周围 15×15 像素、8× 放大（§9.2 的 8×8 邻域放大 8× 的落地版）。
const MAG_HALF: i32 = 7;
const MAG_SCALE: i32 = 8;
const MAG_MARGIN: i32 = 16;

pub fn run(frame: FrozenFrame) -> Result<Outcome> {
    let width = NonZeroU32::new(frame.width).context("冻结帧宽度为 0")?;
    let height = NonZeroU32::new(frame.height).context("冻结帧高度为 0")?;

    let event_loop = EventLoop::new().context("创建覆盖层事件循环失败")?;
    event_loop.set_control_flow(ControlFlow::Wait);

    let autoselect = std::env::var("PINFRAME_OVERLAY_AUTOSELECT")
        .ok()
        .and_then(|spec| parse_autoselect(&spec, frame.bounds()));

    let mut app = Overlay {
        frame,
        size: (width, height),
        compositor: None,
        surface: None,
        window: None,
        cursor: (0, 0),
        selection: None,
        drag: None,
        last_click: None,
        modifiers: winit::keyboard::ModifiersState::empty(),
        outcome: None,
        autoselect,
        opened: std::time::Instant::now(),
        first_frame_logged: false,
        hold: std::time::Duration::from_millis(
            std::env::var("PINFRAME_OVERLAY_HOLD_MS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0),
        ),
    };

    event_loop
        .run_app(&mut app)
        .context("覆盖层事件循环异常退出")?;
    Ok(app.outcome.unwrap_or(Outcome::Cancelled))
}

struct Overlay {
    frame: FrozenFrame,
    size: (NonZeroU32, NonZeroU32),
    compositor: Option<Compositor>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    window: Option<Arc<Window>>,
    cursor: (i32, i32),
    selection: Option<PhysicalRect>,
    drag: Option<Drag>,
    /// 双击判定（时间 + 位置），只在选区内点击时用。
    last_click: Option<(std::time::Instant, (i32, i32))>,
    modifiers: winit::keyboard::ModifiersState,
    outcome: Option<Outcome>,
    /// 自动选区（只给自动化验证用，正常运行时为 `None`）。
    autoselect: Option<PhysicalRect>,
    opened: std::time::Instant,
    /// 首帧打点只打一次（`RUST_LOG=pinframe_ui=debug` 时可见）。
    first_frame_logged: bool,
    /// 自动选区前的停留时间（`PINFRAME_OVERLAY_HOLD_MS`），用于人工看清渲染效果。
    hold: std::time::Duration,
}

impl Overlay {
    fn selection_local(&self) -> Option<PhysicalRect> {
        self.selection
    }

    /// 选中光标所在显示器的整块区域（CAP-06）。显示器信息缺失时退化为整个冻结帧。
    fn select_monitor(&mut self) {
        let screen_point = pinframe_core::geom::PhysicalPoint::new(
            self.frame.origin_x + self.cursor.0,
            self.frame.origin_y + self.cursor.1,
        );
        let target = monitor_containing(&self.frame.monitors, screen_point)
            .and_then(|rect| rect.intersection(self.frame.bounds()))
            .unwrap_or_else(|| self.frame.bounds());
        self.selection = Some(PhysicalRect::new(
            target.x - self.frame.origin_x,
            target.y - self.frame.origin_y,
            target.width,
            target.height,
        ));
    }

    /// 方向键微调整块选区（Shift 步长 10，与 §5.6 一致）。
    fn move_selection(&mut self, dx: i32, dy: i32) {
        if let Some(rect) = self.selection {
            self.selection = Some(clamp_rect(rect.offset(dx, dy), self.size));
        }
    }

    fn selection_screen(&self) -> Option<PhysicalRect> {
        self.selection_local().map(|rect| {
            pinframe_core::geom::frame_rect_to_screen(
                rect,
                pinframe_core::geom::PhysicalPoint::new(self.frame.origin_x, self.frame.origin_y),
            )
        })
    }

    fn finish(&mut self, event_loop: &ActiveEventLoop, outcome: Outcome) {
        self.outcome = Some(outcome);
        event_loop.exit();
    }
}

impl ApplicationHandler for Overlay {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.surface.is_some() {
            return;
        }
        let (width, height) = self.size;
        let attributes = Window::default_attributes()
            .with_title("Pinframe")
            .with_decorations(false)
            .with_resizable(false)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_position(PhysicalPosition::new(
                self.frame.origin_x,
                self.frame.origin_y,
            ))
            .with_inner_size(PhysicalSize::new(width.get(), height.get()));

        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(err) => {
                tracing::error!(%err, "创建覆盖层窗口失败");
                event_loop.exit();
                return;
            }
        };
        window.set_cursor(CursorIcon::Crosshair);
        window.set_cursor_visible(true);

        match softbuffer::Context::new(window.clone())
            .and_then(|context| softbuffer::Surface::new(&context, window.clone()))
        {
            Ok(mut surface) => {
                if let Err(err) = surface.resize(width, height) {
                    tracing::error!(%err, "配置覆盖层 surface 失败");
                }
                self.surface = Some(surface);
                self.compositor = Some(Compositor::new(&self.frame));
                self.window = Some(window.clone());
                window.request_redraw();
            }
            Err(err) => {
                tracing::error!(%err, "创建 softbuffer surface 失败");
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => self.finish(event_loop, Outcome::Cancelled),
            WindowEvent::RedrawRequested => {
                // 先画，再判断自动选区——顺序反了会让调试用的停留期显示一片白。
                let selection = self
                    .autoselect
                    .unwrap_or_else(|| self.selection_local().unwrap_or(PhysicalRect::ZERO));
                let selection = (!selection.is_empty()).then_some(selection);
                if let (Some(compositor), Some(surface)) =
                    (self.compositor.as_ref(), self.surface.as_mut())
                    && let Ok(mut buffer) = surface.buffer_mut()
                {
                    compositor.compose(&mut buffer, selection, self.cursor);
                    if let Err(err) = buffer.present() {
                        tracing::error!(%err, "覆盖层提交帧失败");
                    }
                    if !self.first_frame_logged {
                        self.first_frame_logged = true;
                        tracing::debug!(
                            elapsed_ms = self.opened.elapsed().as_millis() as u64,
                            "覆盖层首帧上屏"
                        );
                    }
                }

                if let Some(rect) = self.autoselect {
                    if self.opened.elapsed() >= self.hold {
                        self.autoselect = None;
                        self.finish(event_loop, Outcome::Selected(rect));
                    } else {
                        self.request_redraw();
                    }
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (
                    clamp(position.x.round() as i64, self.frame.width),
                    clamp(position.y.round() as i64, self.frame.height),
                );
                match self.drag {
                    Some(Drag::Create { anchor }) => {
                        self.selection = Some(rect_from_drag(anchor, self.cursor, self.size));
                    }
                    Some(Drag::Move { grab }) => {
                        if let Some(rect) = self.selection {
                            let moved = rect.offset(self.cursor.0 - grab.0, self.cursor.1 - grab.1);
                            self.selection = Some(clamp_rect(moved, self.size));
                            self.drag = Some(Drag::Move { grab: self.cursor });
                        }
                    }
                    None => {}
                }
                self.request_redraw();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let point = self.cursor;
                match (button, state) {
                    (MouseButton::Left, ElementState::Pressed) => {
                        let inside = self.selection.is_some_and(|rect| {
                            rect.contains(pinframe_core::geom::PhysicalPoint::new(point.0, point.1))
                        });
                        if inside {
                            // 选区内点击：双击直接提交，单击拖动整块。
                            let now = std::time::Instant::now();
                            let double = self.last_click.is_some_and(|(when, at)| {
                                now.duration_since(when) < std::time::Duration::from_millis(400)
                                    && at == point
                            });
                            self.last_click = Some((now, point));
                            if double {
                                if let Some(rect) = self.selection_screen() {
                                    self.finish(event_loop, Outcome::Selected(rect));
                                }
                                return;
                            }
                            self.drag = Some(Drag::Move { grab: point });
                        } else {
                            self.selection = None;
                            self.drag = Some(Drag::Create { anchor: point });
                        }
                    }
                    (MouseButton::Left, ElementState::Released) => {
                        // 松手只结束拖拽：选区留着让用户微调，Enter / 双击才提交（§4.4）。
                        if matches!(self.drag, Some(Drag::Create { .. })) {
                            let tiny = self
                                .selection
                                .is_none_or(|rect| rect.width < 2 || rect.height < 2);
                            if tiny {
                                self.finish(event_loop, Outcome::Cancelled);
                                return;
                            }
                        }
                        self.drag = None;
                    }
                    (MouseButton::Right, ElementState::Pressed) => {
                        self.finish(event_loop, Outcome::Cancelled);
                    }
                    _ => {}
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let pressed = event.state.is_pressed();
                let shift = self.modifiers.shift_key();
                let control = self.modifiers.control_key();
                let step = if shift { 10 } else { 1 };
                match &event.logical_key {
                    Key::Named(NamedKey::Escape) if pressed => {
                        self.finish(event_loop, Outcome::Cancelled);
                    }
                    Key::Named(NamedKey::Enter) if pressed => {
                        if let Some(rect) = self.selection_screen() {
                            self.finish(event_loop, Outcome::Selected(rect));
                        }
                    }
                    Key::Named(NamedKey::Space) => {
                        // 空格按住拖动整块选区（§5.6 / CAP-04）。
                        if pressed {
                            if self.selection.is_some() {
                                self.drag = Some(Drag::Move { grab: self.cursor });
                            }
                        } else if matches!(self.drag, Some(Drag::Move { .. })) {
                            self.drag = None;
                        }
                    }
                    Key::Named(NamedKey::ArrowLeft) if pressed => self.move_selection(-step, 0),
                    Key::Named(NamedKey::ArrowRight) if pressed => self.move_selection(step, 0),
                    Key::Named(NamedKey::ArrowUp) if pressed => self.move_selection(0, -step),
                    Key::Named(NamedKey::ArrowDown) if pressed => self.move_selection(0, step),
                    // Ctrl+C 与 Enter 等价（§5.6 第 1 条：完成并复制）。
                    // `Ctrl+S`（另存为）要文件对话框，随 M5 的 FileDialog 一起做。
                    Key::Character(text)
                        if pressed && control && text.eq_ignore_ascii_case("c") =>
                    {
                        if let Some(rect) = self.selection_screen() {
                            self.finish(event_loop, Outcome::Selected(rect));
                        }
                    }
                    Key::Character(text)
                        if pressed && control && text.eq_ignore_ascii_case("a") =>
                    {
                        if shift {
                            // CAP-06：Ctrl+Shift+A = 光标所在显示器的全屏。
                            self.select_monitor();
                        } else {
                            self.selection =
                                Some(PhysicalRect::new(0, 0, self.frame.width, self.frame.height));
                        }
                        self.request_redraw();
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

impl Overlay {
    fn request_redraw(&self) {
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drag {
    /// 从空处按下，正在拉新选区。
    Create { anchor: (i32, i32) },
    /// 在选区里按下（或按住空格），正在整块平移。
    Move { grab: (i32, i32) },
}

/// 把矩形夹到帧内，尺寸不变（平移时用）。
fn clamp_rect(rect: PhysicalRect, size: (NonZeroU32, NonZeroU32)) -> PhysicalRect {
    let max_x = (size.0.get() as i32 - rect.width as i32).max(0);
    let max_y = (size.1.get() as i32 - rect.height as i32).max(0);
    PhysicalRect::new(
        rect.x.clamp(0, max_x),
        rect.y.clamp(0, max_y),
        rect.width,
        rect.height,
    )
}

/// 命中光标所在的显示器矩形。多屏重叠区域取第一个（枚举顺序已按坐标排序）。
fn monitor_containing(
    monitors: &[PhysicalRect],
    point: pinframe_core::geom::PhysicalPoint,
) -> Option<PhysicalRect> {
    monitors.iter().copied().find(|rect| rect.contains(point))
}

fn clamp(value: i64, limit: u32) -> i32 {
    value.clamp(0, i64::from(limit.saturating_sub(1))) as i32
}

fn rect_from_drag(
    anchor: (i32, i32),
    current: (i32, i32),
    size: (NonZeroU32, NonZeroU32),
) -> PhysicalRect {
    let left = anchor.0.min(current.0).max(0);
    let top = anchor.1.min(current.1).max(0);
    let right = anchor.0.max(current.0).min(size.0.get() as i32 - 1);
    let bottom = anchor.1.max(current.1).min(size.1.get() as i32 - 1);
    let width = (right - left + 1).max(0) as u32;
    let height = (bottom - top + 1).max(0) as u32;
    PhysicalRect::new(left, top, width, height)
}

/// `x,y,w,h` 形式；坐标按 `ScreenSpace` 解释，越界部分会被裁到冻结帧内。
fn parse_autoselect(spec: &str, bounds: PhysicalRect) -> Option<PhysicalRect> {
    let parts: Vec<i64> = spec
        .split(',')
        .map(|part| part.trim().parse::<i64>().ok())
        .collect::<Option<Vec<_>>>()?;
    let [x, y, w, h] = parts.as_slice() else {
        return None;
    };
    if *w <= 0 || *h <= 0 {
        return None;
    }
    let target = PhysicalRect::new(
        *x as i32,
        *y as i32,
        (*w).min(i64::from(u32::MAX)) as u32,
        (*h).min(i64::from(u32::MAX)) as u32,
    );
    bounds.intersection(target)
}

/// 预先把「压暗版」与「原图」都转成 `0RGB`，每帧只做两次整块拷贝。
struct Compositor {
    dim: Vec<u32>,
    bright: Vec<u32>,
    width: i32,
    height: i32,
}

impl Compositor {
    fn new(frame: &FrozenFrame) -> Self {
        let mut dim = Vec::with_capacity((frame.width as usize) * (frame.height as usize));
        let mut bright = Vec::with_capacity(dim.capacity());
        for pixel in frame.rgba.as_chunks::<4>().0 {
            let red = u32::from(pixel[0]);
            let green = u32::from(pixel[1]);
            let blue = u32::from(pixel[2]);
            let color = (red << 16) | (green << 8) | blue;
            bright.push(color);
            let dimmed = |channel: u32| (channel * DIM_PERCENT / 100) & 0xFF;
            dim.push((dimmed(red) << 16) | (dimmed(green) << 8) | dimmed(blue));
        }
        Self {
            dim,
            bright,
            width: frame.width as i32,
            height: frame.height as i32,
        }
    }

    fn compose(&self, out: &mut [u32], selection: Option<PhysicalRect>, cursor: (i32, i32)) {
        if out.len() != self.dim.len() {
            return;
        }
        out.copy_from_slice(&self.dim);

        if let Some(rect) = selection {
            let left = rect.x.clamp(0, self.width) as usize;
            let top = rect.y.clamp(0, self.height) as usize;
            let right = rect.right().clamp(0, self.width) as usize;
            let bottom = rect.bottom().clamp(0, self.height) as usize;
            if right > left && bottom > top {
                for row in top..bottom {
                    let start = row * self.width as usize + left;
                    let end = row * self.width as usize + right;
                    out[start..end].copy_from_slice(&self.bright[start..end]);
                }
                self.draw_border(out, left, top, right, bottom);
            }
        }

        self.draw_crosshair(out, cursor);
        self.draw_magnifier(out, cursor);
    }

    /// 光标旁画放大镜 + 中心格强调。不画文字（坐标/色值要排版，随 M2 的 egui）。
    fn draw_magnifier(&self, out: &mut [u32], cursor: (i32, i32)) {
        let width = self.width;
        let height = self.height;
        if cursor.0 < 0 || cursor.1 < 0 || cursor.0 >= width || cursor.1 >= height {
            return;
        }
        let span = (MAG_HALF * 2 + 1) * MAG_SCALE;
        if width <= span || height <= span {
            return;
        }

        let mut left = cursor.0 + MAG_MARGIN;
        let mut top = cursor.1 + MAG_MARGIN;
        if left + span > width {
            left = cursor.0 - MAG_MARGIN - span;
        }
        if top + span > height {
            top = cursor.1 - MAG_MARGIN - span;
        }
        left = left.clamp(0, width - span);
        top = top.clamp(0, height - span);

        let stride = width as usize;
        for oy in 0..span {
            for ox in 0..span {
                let sx = (cursor.0 - MAG_HALF + ox / MAG_SCALE).clamp(0, width - 1);
                let sy = (cursor.1 - MAG_HALF + oy / MAG_SCALE).clamp(0, height - 1);
                out[(top + oy) as usize * stride + (left + ox) as usize] =
                    self.bright[sy as usize * stride + sx as usize];
            }
        }

        // 中心那一格用强调色，方便对准像素。
        let center_x = left + MAG_HALF * MAG_SCALE;
        let center_y = top + MAG_HALF * MAG_SCALE;
        for oy in 0..MAG_SCALE {
            for ox in 0..MAG_SCALE {
                out[(center_y + oy) as usize * stride + (center_x + ox) as usize] = ACCENT;
            }
        }

        for i in 0..span {
            out[top as usize * stride + (left + i) as usize] = BORDER_COLOR;
            out[(top + span - 1) as usize * stride + (left + i) as usize] = BORDER_COLOR;
            out[(top + i) as usize * stride + left as usize] = BORDER_COLOR;
            out[(top + i) as usize * stride + (left + span - 1) as usize] = BORDER_COLOR;
        }
    }

    fn draw_border(&self, out: &mut [u32], left: usize, top: usize, right: usize, bottom: usize) {
        let width = self.width as usize;
        // 边框不能比选区本身还粗，否则会画到选区外面去（1×1 选区就是这种情况）。
        let inner = ((right - left).min(bottom - top) as i32 / 2).max(1) as usize;
        let thickness = (BORDER as usize).min(inner);
        for offset in 0..thickness {
            let row_top = (top + offset).min(self.height as usize - 1);
            let row_bottom = bottom.saturating_sub(1 + offset);
            for column in left..right {
                out[row_top * width + column] = BORDER_COLOR;
                out[row_bottom * width + column] = BORDER_COLOR;
            }
            let column_left = (left + offset).min(width - 1);
            let column_right = right.saturating_sub(1 + offset);
            for row in top..bottom {
                out[row * width + column_left] = BORDER_COLOR;
                out[row * width + column_right] = BORDER_COLOR;
            }
        }
        // 四个角点染成强调色，方便确认选区边界。
        let corners = [
            (left, top),
            (right.saturating_sub(1), top),
            (left, bottom.saturating_sub(1)),
            (right.saturating_sub(1), bottom.saturating_sub(1)),
        ];
        for (column, row) in corners {
            if column < width && row < self.height as usize {
                out[row * width + column] = ACCENT;
            }
        }
    }

    fn draw_crosshair(&self, out: &mut [u32], cursor: (i32, i32)) {
        let width = self.width as usize;
        let height = self.height as usize;
        if cursor.0 < 0 || cursor.1 < 0 || cursor.0 >= self.width || cursor.1 >= self.height {
            return;
        }
        let column = cursor.0 as usize;
        let row = cursor.1 as usize;
        for y in 0..height {
            out[y * width + column] = CROSSHAIR;
        }
        for x in 0..width {
            out[row * width + x] = CROSSHAIR;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pinframe_core::geom::PhysicalPoint;
    use std::num::NonZeroU32;

    #[test]
    fn drag_rect_normalises_and_clamps() {
        let size = (NonZeroU32::new(100).unwrap(), NonZeroU32::new(50).unwrap());
        assert_eq!(
            rect_from_drag((10, 5), (30, 25), size),
            PhysicalRect::new(10, 5, 21, 21)
        );
        // 反向拖拽同样得到正矩形；越过边界被裁到窗口内。
        assert_eq!(
            rect_from_drag((90, 40), (-10, -10), size),
            PhysicalRect::new(0, 0, 91, 41)
        );
    }

    #[test]
    fn autoselect_is_clipped_to_frame() {
        let bounds = PhysicalRect::new(-1920, 0, 4480, 1440);
        assert_eq!(
            parse_autoselect("-100,0,200,100", bounds),
            Some(PhysicalRect::new(-100, 0, 200, 100))
        );
        assert_eq!(
            parse_autoselect("-2000,0,200,100", bounds),
            Some(PhysicalRect::new(-1920, 0, 120, 100))
        );
        assert_eq!(parse_autoselect("10,10,0,10", bounds), None);
        assert_eq!(parse_autoselect("bad", bounds), None);
    }

    #[test]
    fn compositor_dims_outside_and_keeps_selection_bright() {
        // 2x2 帧：四个像素分别是红、绿、蓝、白。
        let rgba: Vec<u8> = vec![
            255, 0, 0, 255, // (0,0) 红
            0, 255, 0, 255, // (1,0) 绿
            0, 0, 255, 255, // (0,1) 蓝
            255, 255, 255, 255, // (1,1) 白
        ];
        let frame = FrozenFrame::new(2, 2, -2, -2, Arc::from(rgba.into_boxed_slice()));
        let compositor = Compositor::new(&frame);

        let mut out = vec![0u32; 4];
        // 选区只覆盖 (0,0)，其余像素应被压暗。
        compositor.compose(&mut out, Some(PhysicalRect::new(0, 0, 1, 1)), (-1, -1));

        assert_eq!(out[0], ACCENT, "选区左上角被强调色标记，盖住原像素");
        assert_eq!(out[1], 0x0000_7200, "绿色压暗到 45%（255→114）");
        assert_eq!(out[2], 0x0000_0072, "蓝色压暗到 45%");
    }

    #[test]
    fn magnifier_draws_zoomed_block_and_center_marker() {
        // 200×200 的纯色帧，光标在 (50,50)：放大镜盒子应在 (66,66) 起、边长 120。
        let rgba: Vec<u8> = std::iter::repeat_n([10u8, 20, 30, 255], 200 * 200)
            .flatten()
            .collect();
        let frame = FrozenFrame::new(200, 200, 0, 0, Arc::from(rgba.into_boxed_slice()));
        let compositor = Compositor::new(&frame);
        let mut out = vec![0u32; 200 * 200];
        compositor.compose(&mut out, None, (50, 50));

        assert_eq!(out[66 * 200 + 66], BORDER_COLOR, "放大镜左上角是边框");
        assert_eq!(out[68 * 200 + 68], 0x000A_141E, "内部是按 8× 采样的原色");
        // 中心格 = 左/上 + 半窗(7) × 8 = +56
        assert_eq!(out[(66 + 56) * 200 + (66 + 56)], ACCENT, "中心格用强调色");
    }

    #[test]
    fn magnifier_flips_near_edges() {
        let rgba: Vec<u8> = std::iter::repeat_n([1u8, 2, 3, 255], 200 * 200)
            .flatten()
            .collect();
        let frame = FrozenFrame::new(200, 200, 0, 0, Arc::from(rgba.into_boxed_slice()));
        let compositor = Compositor::new(&frame);
        let mut out = vec![0u32; 200 * 200];
        // 右下角光标：盒子应翻到左上方向，且不越界。
        compositor.compose(&mut out, None, (195, 195));
        // 盒子起点 = 195 - 16 - 120 = 59
        assert_eq!(out[59 * 200 + 59], BORDER_COLOR);
    }

    #[test]
    fn monitor_containing_picks_the_right_screen() {
        let monitors = [
            PhysicalRect::new(0, 0, 1920, 1080),
            PhysicalRect::new(-1920, 0, 1920, 1080),
        ];
        let point = |x, y| pinframe_core::geom::PhysicalPoint::new(x, y);
        assert_eq!(
            monitor_containing(&monitors, point(-100, 50)),
            Some(PhysicalRect::new(-1920, 0, 1920, 1080)),
            "副屏在左，负坐标也要命中"
        );
        assert_eq!(
            monitor_containing(&monitors, point(10, 10)),
            Some(PhysicalRect::new(0, 0, 1920, 1080))
        );
        assert_eq!(monitor_containing(&monitors, point(5000, 0)), None);
    }

    #[test]
    fn frozen_frame_from_capture_collects_monitors() {
        let frame = pinframe_platform::CapturedFrame {
            width: 3840,
            height: 1080,
            origin_x: -1920,
            origin_y: 0,
            rgba: Arc::from(vec![0u8; 3840 * 1080 * 4].into_boxed_slice()),
            monitors: vec![
                pinframe_platform::MonitorInfo {
                    id: 1,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale: 1.0,
                    primary: true,
                    name: None,
                },
                pinframe_platform::MonitorInfo {
                    id: 2,
                    x: -1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale: 1.0,
                    primary: false,
                    name: None,
                },
            ],
            backend: pinframe_platform::CaptureBackend::Wgc,
            captured_at: std::time::Instant::now(),
        };
        let frozen = FrozenFrame::from(frame);
        assert_eq!(frozen.monitors.len(), 2);
        assert_eq!(frozen.monitors[1], PhysicalRect::new(-1920, 0, 1920, 1080));
    }

    #[test]
    fn frozen_frame_bounds_are_screen_space() {
        let frame = FrozenFrame::new(4, 2, -100, -50, Arc::from(vec![0u8; 32]));
        assert_eq!(frame.bounds(), PhysicalRect::new(-100, -50, 4, 2));
        let screen = pinframe_core::geom::frame_rect_to_screen(
            PhysicalRect::new(1, 1, 2, 1),
            PhysicalPoint::new(frame.origin_x, frame.origin_y),
        );
        assert_eq!(screen, PhysicalRect::new(-99, -49, 2, 1));
    }
}
