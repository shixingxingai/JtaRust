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
}

impl FrozenFrame {
    pub fn new(width: u32, height: u32, origin_x: i32, origin_y: i32, rgba: Arc<[u8]>) -> Self {
        Self {
            width,
            height,
            origin_x,
            origin_y,
            rgba,
        }
    }

    pub fn bounds(&self) -> PhysicalRect {
        PhysicalRect::new(self.origin_x, self.origin_y, self.width, self.height)
    }
}

impl From<CapturedFrame> for FrozenFrame {
    fn from(frame: CapturedFrame) -> Self {
        Self::new(
            frame.width,
            frame.height,
            frame.origin_x,
            frame.origin_y,
            frame.rgba,
        )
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
        anchor: None,
        current: None,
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
    anchor: Option<(i32, i32)>,
    current: Option<(i32, i32)>,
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
        let anchor = self.anchor?;
        let current = self.current?;
        rect_from_drag(anchor, current, self.size)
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
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (
                    clamp(position.x.round() as i64, self.frame.width),
                    clamp(position.y.round() as i64, self.frame.height),
                );
                if self.anchor.is_some() {
                    self.current = Some(self.cursor);
                }
                self.request_redraw();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let point = self.cursor;
                match (button, state) {
                    (MouseButton::Left, ElementState::Pressed) => {
                        self.anchor = Some(point);
                        self.current = Some(point);
                    }
                    (MouseButton::Left, ElementState::Released) => {
                        self.anchor = None;
                        match self.selection_screen() {
                            // §4.4：空选区（< 2×2）等同取消。
                            Some(rect) if rect.width >= 2 && rect.height >= 2 => {
                                self.finish(event_loop, Outcome::Selected(rect));
                            }
                            _ => self.finish(event_loop, Outcome::Cancelled),
                        }
                    }
                    (MouseButton::Right, ElementState::Pressed) => {
                        self.finish(event_loop, Outcome::Cancelled);
                    }
                    _ => {}
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state.is_pressed() => {
                if matches!(&event.logical_key, Key::Named(NamedKey::Escape)) {
                    self.finish(event_loop, Outcome::Cancelled);
                } else if matches!(&event.logical_key, Key::Named(NamedKey::Enter))
                    && let Some(rect) = self.selection_screen()
                {
                    self.finish(event_loop, Outcome::Selected(rect));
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

fn clamp(value: i64, limit: u32) -> i32 {
    value.clamp(0, i64::from(limit.saturating_sub(1))) as i32
}

fn rect_from_drag(
    anchor: (i32, i32),
    current: (i32, i32),
    size: (NonZeroU32, NonZeroU32),
) -> Option<PhysicalRect> {
    let left = anchor.0.min(current.0).max(0);
    let top = anchor.1.min(current.1).max(0);
    let right = anchor.0.max(current.0).min(size.0.get() as i32 - 1);
    let bottom = anchor.1.max(current.1).min(size.1.get() as i32 - 1);
    let width = (right - left + 1).max(0) as u32;
    let height = (bottom - top + 1).max(0) as u32;
    Some(PhysicalRect::new(left, top, width, height))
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
            Some(PhysicalRect::new(10, 5, 21, 21))
        );
        // 反向拖拽同样得到正矩形；越过边界被裁到窗口内。
        assert_eq!(
            rect_from_drag((90, 40), (-10, -10), size),
            Some(PhysicalRect::new(0, 0, 91, 41))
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
