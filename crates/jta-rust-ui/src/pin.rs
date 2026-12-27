//! M4 贴图窗口（§5.4 / §9.4）。
//!
//! 每张贴图 = 一个 winit 窗口 + 离屏 wgpu 渲染目标（共享覆盖层预热的 Device/Queue）。
//! 透明度在离屏渲染中以预乘 alpha 计算，读回 BGRA 后经 `PinWindowHost::present_layered`
//! 由平台层 `UpdateLayeredWindow` 做像素级分层合成（Windows 10 不依赖交换链 alpha 模式）；
//! 穿透、置顶、显隐全部通过 `PinWindowHost` 回调到平台层，UI 不碰原生句柄。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use egui::{Color32, FontId, Rect, TextureOptions, pos2, vec2};
use jta_rust_core::geom::{PhysicalPoint, PhysicalRect};
use jta_rust_core::i18n::{Key as I18nKey, tr};
use jta_rust_platform::RawImage;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Window, WindowId, WindowLevel};

use crate::overlay;

/// 阴影/描边的透明外边距（物理像素）。窗口始终比图片大这一圈，
/// 阴影才不会被 CentralPanel 裁掉（PIN-10）；关闭阴影时这圈保持透明，不改变几何。
pub const SHADOW_MARGIN: i32 = 6;
/// 穿透状态下的切回热区（PIN-08）：左上角 24×24。
pub const HOTSPOT: i32 = 24;
/// 位置持久化的防抖时间，避免滚轮缩放时每帧写盘。
const PERSIST_DEBOUNCE: Duration = Duration::from_millis(400);

/// 图片在给定缩放/旋转下的显示尺寸（物理像素），不含外边距。
pub fn display_size(image: &RawImage, scale: f32, rotation: Rotation) -> (u32, u32) {
    let base_w = (image.width as f32 * scale).round().max(1.0) as u32;
    let base_h = (image.height as f32 * scale).round().max(1.0) as u32;
    if rotation.swapped() {
        (base_h, base_w)
    } else {
        (base_w, base_h)
    }
}

/// 计算贴图窗口的屏幕矩形（含阴影外边距）。
///
/// `placement.x/y` 是**图片内容**左上角；窗口在四周外扩 [`SHADOW_MARGIN`]，
/// 因此图片原点 = 窗口原点 + 外边距。这里只把图片本身夹回虚拟桌面，
/// 窗口允许溢出桌面：若连窗口一起夹，贴边选区会被内推 6 px，
/// 与覆盖层里看到的选区位置不一致。
pub fn window_rect(
    desktop: PhysicalRect,
    image_w: u32,
    image_h: u32,
    placement: &PinPlacement,
) -> PhysicalRect {
    let margin = SHADOW_MARGIN;
    let width = image_w + (margin * 2) as u32;
    let height = image_h + (margin * 2) as u32;
    let max_x = (desktop.right() - image_w as i32).max(desktop.x);
    let max_y = (desktop.bottom() - image_h as i32).max(desktop.y);
    let image_x = placement.x.clamp(desktop.x, max_x);
    let image_y = placement.y.clamp(desktop.y, max_y);
    PhysicalRect::new(image_x - margin, image_y - margin, width, height)
}

/// 贴图工具条的复制/保存动作回调。
pub type ImageSink = Arc<dyn Fn(&RawImage) + Send + Sync>;

/// 平台侧窗口控制。默认空实现让纯逻辑测试不需要真实窗口。
pub trait PinWindowHost: Send + Sync {
    /// `pixels` 用于 app 侧按总像素预算记账，窗口销毁时在 `detached` 里扣回。
    fn attach(
        &self,
        _key: u64,
        _pixels: u64,
        _handle: RawWindowHandle,
    ) -> std::result::Result<(), String> {
        Ok(())
    }
    fn set_click_through(&self, _key: u64, _on: bool) {}
    fn set_always_on_top(&self, _key: u64, _on: bool) {}
    fn set_cloaked(&self, _key: u64, _on: bool) {}
    /// 点击贴图时提升到置顶层的最上面（PIN-11）；不抢焦点。
    fn raise(&self, _key: u64) {}
    /// 全局光标位置（ScreenSpace），穿透热区轮询用（PIN-08）。
    fn cursor_position(&self) -> Option<(i32, i32)> {
        None
    }
    /// 位置/缩放/透明度/旋转变化后持久化（PIN-04）。
    fn persist(&self, _key: u64, _placement: PinPlacement) {}
    /// 单次 `SetWindowPos` 同时设置位置与尺寸；返回 `false` 时调用方回退 winit API。
    fn set_bounds(&self, _key: u64, _x: i32, _y: i32, _width: u32, _height: u32) -> bool {
        false
    }
    /// 窗口已销毁：释放预算、从 app 的贴图表里移除。
    fn detached(&self, _key: u64) {}
    /// 贴图窗口显示后回调：winit 的 `set_visible(true)` 会用缓存的 flags 重写
    /// `GWL_EXSTYLE`（带回 `WS_EX_APPWINDOW`、冲掉 `TOOLWINDOW/NOACTIVATE`），
    /// 平台层在显示后只写回样式位，避免任务栏按钮闪现与点击抢焦点。
    fn after_show(&self, _key: u64) {}
    /// 分层窗口逐像素呈现：传入紧凑预乘 BGRA 像素与目标外框矩形，平台层原子更新
    /// 位置、尺寸和画面；`show` 为 true 时在像素写入后显示窗口。返回是否成功上屏。
    fn present_layered(&self, _key: u64, _rect: PhysicalRect, _bgra: &[u8], _show: bool) -> bool {
        false
    }
}

#[derive(Clone, Default)]
pub struct PinOptions {
    pub font: Option<&'static [u8]>,
    /// 0 或 >1 时按 1.0 处理。
    pub opacity: f32,
    pub shadow: bool,
    /// 每格滚轮的缩放比例（§9.6 `pin.scale_step`，默认 0.1 表示 10%）。
    pub scale_step: f32,
    pub host: Option<Arc<dyn PinWindowHost>>,
    /// 悬停工具条的复制/保存动作，由 app 提供（UI 不碰剪贴板与文件系统）。
    pub copy: Option<ImageSink>,
    pub save: Option<ImageSink>,
}

/// 贴图旋转（PIN-07）：只改 UV 与窗口尺寸，不重采样，保证像素不糊。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rotation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl Rotation {
    pub const fn next(self) -> Self {
        match self {
            Self::Deg0 => Self::Deg90,
            Self::Deg90 => Self::Deg180,
            Self::Deg180 => Self::Deg270,
            Self::Deg270 => Self::Deg0,
        }
    }

    pub const fn degrees(self) -> u16 {
        match self {
            Self::Deg0 => 0,
            Self::Deg90 => 90,
            Self::Deg180 => 180,
            Self::Deg270 => 270,
        }
    }

    pub const fn from_degrees(value: u16) -> Self {
        match value % 360 {
            90 => Self::Deg90,
            180 => Self::Deg180,
            270 => Self::Deg270,
            _ => Self::Deg0,
        }
    }

    /// 90/270 时宽高互换。
    pub const fn swapped(self) -> bool {
        matches!(self, Self::Deg90 | Self::Deg270)
    }

    /// egui `Image` 的 UV 矩形：绕中心旋转，不重采样。
    pub fn uv(self) -> egui::Rect {
        let (min, max) = match self {
            Self::Deg0 => ((0.0, 0.0), (1.0, 1.0)),
            Self::Deg90 => ((0.0, 1.0), (1.0, 0.0)),
            Self::Deg180 => ((1.0, 1.0), (0.0, 0.0)),
            Self::Deg270 => ((1.0, 0.0), (0.0, 1.0)),
        };
        egui::Rect::from_min_max(pos2(min.0, min.1), pos2(max.0, max.1))
    }
}

/// 贴图几何（ScreenSpace 物理像素），用于位置持久化（PIN-04 / §9.4）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PinPlacement {
    /// 图片区域左上角（不含阴影外边距）。
    pub x: i32,
    pub y: i32,
    pub scale: f32,
    pub opacity: f32,
    pub rotation: Rotation,
    /// 阴影强度 0–1（PIN-10）。
    pub shadow: f32,
    /// 所属显示器；恢复时优先按它保持相对偏移（§3.2-3）。
    pub monitor_id: Option<u32>,
}

impl PinPlacement {
    pub fn new(x: i32, y: i32) -> Self {
        Self {
            x,
            y,
            scale: 1.0,
            opacity: 1.0,
            rotation: Rotation::Deg0,
            shadow: 1.0,
            monitor_id: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PinImage {
    pub image: RawImage,
    /// ScreenSpace 物理坐标；空则放在虚拟桌面左上附近。
    pub position: Option<PhysicalPoint>,
    /// 同一张图上次的位置/缩放/透明度/旋转（PIN-04）。
    pub placement: Option<PinPlacement>,
    /// 新建贴图时所在显示器（用于首次持久化，§9.4）。
    pub monitor_id: Option<u32>,
    /// 持久化键（图片内容哈希），由 app 计算。
    pub persist_key: Option<u64>,
}

impl From<RawImage> for PinImage {
    fn from(image: RawImage) -> Self {
        Self {
            image,
            position: None,
            placement: None,
            monitor_id: None,
            persist_key: None,
        }
    }
}

/// 按总像素预算限流，而不是按张数（§9.4）。
pub fn budget_allows(
    existing_windows: usize,
    existing_pixels: u64,
    image: &RawImage,
    max_windows: usize,
    max_megapixels: u32,
) -> bool {
    if existing_windows >= max_windows || max_windows == 0 {
        return false;
    }
    let added = image.width as u64 * image.height as u64;
    let budget = max_megapixels as u64 * 1_000_000;
    existing_pixels.saturating_add(added) <= budget
}

pub fn image_pixels(image: &RawImage) -> u64 {
    image.width as u64 * image.height as u64
}

/// `copy_texture_to_buffer` 的每行字节数：按 wgpu 要求的 256 字节对齐向上取整。
fn layered_bytes_per_row(width: u32) -> u64 {
    let row = u64::from(width.max(1)) * 4;
    let align = u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    row.div_ceil(align) * align
}

pub fn run_pins(images: Vec<PinImage>, options: PinOptions) -> Result<()> {
    if images.is_empty() {
        return Ok(());
    }
    let event_loop = EventLoop::new().context("创建贴图事件循环失败")?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = PinApp::new(options);
    app.pending = images;
    event_loop
        .run_app(&mut app)
        .context("贴图事件循环异常退出")?;
    Ok(())
}

pub(crate) struct PinApp {
    pending: Vec<PinImage>,
    options: PinOptions,
    pins: Vec<Pin>,
    by_window: HashMap<WindowId, usize>,
    keys: HashMap<WindowId, u64>,
    focused: Option<WindowId>,
    /// 最近一次被提升到置顶层最前面的贴图。点击同一张时不重复 SetWindowPos，
    /// 避免透明分层窗口反复重组导致整屏闪烁。
    last_raised: Option<WindowId>,
    next_key: u64,
    /// 覆盖层刚关闭时，Windows 可能把同一个 Esc 再投给新获得焦点的贴图窗口；
    /// 在这段时间内忽略 Esc，避免「取消截图顺手关掉一张贴图」。
    esc_blocked_until: Instant,
    /// 新贴图首帧真正上屏后的回调（截图「贴图」路径用于让覆盖层再隐藏）。
    first_present: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 只对这批新增贴图中的第一张触发回调，避免已有贴图的重绘误触发。
    first_present_key: Option<u64>,
    first_present_sent: bool,
}

impl PinApp {
    pub(crate) fn new(options: PinOptions) -> Self {
        Self {
            pending: Vec::new(),
            options,
            pins: Vec::new(),
            by_window: HashMap::new(),
            keys: HashMap::new(),
            focused: None,
            last_raised: None,
            next_key: 1,
            esc_blocked_until: Instant::now(),
            first_present: None,
            first_present_key: None,
            first_present_sent: false,
        }
    }

    /// 下一批贴图首帧上屏后通知调用方；只在本次追加的贴图里触发一次。
    pub(crate) fn set_first_present_callback(&mut self, callback: Arc<dyn Fn() + Send + Sync>) {
        self.first_present = Some(callback);
        self.first_present_key = Some(self.next_key);
        self.first_present_sent = false;
    }

    /// 覆盖层关闭后调用：短暂屏蔽 Esc，避免同一个按键穿透到贴图窗口。
    pub(crate) fn suppress_escape_for(&mut self, window: Duration) {
        self.esc_blocked_until = Instant::now() + window;
    }

    fn index_of(&self, id: WindowId) -> Option<usize> {
        self.by_window.get(&id).copied()
    }

    fn remove(&mut self, id: WindowId) -> bool {
        let Some(index) = self.index_of(id) else {
            return self.pins.is_empty();
        };
        let pin = self.pins.remove(index);
        pin.window.set_visible(false);
        let key = self.keys.remove(&id);
        if let Some(key) = key
            && let Some(host) = self.options.host.as_ref()
        {
            host.detached(key);
        }
        tracing::debug!(?key, remaining = self.pins.len(), "贴图窗口已移除");
        self.by_window.remove(&id);
        if self.focused == Some(id) {
            self.focused = None;
        }
        if self.last_raised == Some(id) {
            self.last_raised = None;
        }
        // 索引变了，重建映射。
        self.by_window.clear();
        for (new_index, pin) in self.pins.iter().enumerate() {
            self.by_window.insert(pin.window.id(), new_index);
        }
        self.pins.is_empty()
    }

    /// 在已有贴图之上追加（热键可能在窗口已存在时再贴一张）。
    pub(crate) fn add(&mut self, event_loop: &ActiveEventLoop, images: Vec<PinImage>) {
        self.pending.extend(images);
        self.create_pending(event_loop);
    }

    pub(crate) fn contains(&self, id: WindowId) -> bool {
        self.by_window.contains_key(&id)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pins.is_empty() && self.pending.is_empty()
    }

    pub(crate) fn create_pending(&mut self, event_loop: &ActiveEventLoop) {
        if self.pending.is_empty() {
            return;
        }
        let desktop = desktop_bounds(event_loop);
        let images = std::mem::take(&mut self.pending);
        for item in images {
            let pixels = image_pixels(&item.image);
            let placement = item.placement.unwrap_or_else(|| {
                let fallback = item
                    .position
                    .unwrap_or(PhysicalPoint::new(desktop.x + 80, desktop.y + 80));
                PinPlacement {
                    x: fallback.x,
                    y: fallback.y,
                    scale: 1.0,
                    opacity: self.options.opacity,
                    rotation: Rotation::Deg0,
                    shadow: if self.options.shadow { 1.0 } else { 0.0 },
                    monitor_id: item.monitor_id,
                }
            });
            let scale = placement.scale.clamp(0.1, 8.0);
            let (image_w, image_h) = display_size(&item.image, scale, placement.rotation);
            let geometry = PinPlacement { scale, ..placement };
            let rect = window_rect(desktop, image_w, image_h, &geometry);
            let (x, y, width, height) = (rect.x, rect.y, rect.width, rect.height);
            let attributes = Window::default_attributes()
                .with_title("JtaRust")
                .with_decorations(false)
                .with_resizable(false)
                // 透明由平台层 WS_EX_LAYERED + UpdateLayeredWindow 逐像素合成；
                // 不开 winit transparent（它会启用 DWM blur-behind 并影响分层像素）。
                .with_transparent(false)
                .with_window_level(WindowLevel::AlwaysOnTop)
                // 先隐藏创建：离屏首帧写入分层位图后再由平台层 ShowWindow 显示。
                .with_visible(false)
                .with_position(PhysicalPosition::new(x, y))
                .with_inner_size(PhysicalSize::new(width, height));
            let Ok(window) = event_loop.create_window(attributes) else {
                tracing::warn!("创建贴图窗口失败");
                continue;
            };
            let window = Arc::new(window);
            window.set_cursor(CursorIcon::Default);
            let key = self.next_key;
            self.next_key += 1;
            if let Some(host) = self.options.host.as_ref()
                && let Ok(handle) = window.window_handle()
            {
                match host.attach(key, pixels, handle.as_raw()) {
                    Ok(()) => {
                        // 置顶属性已由 `WindowLevel::AlwaysOnTop` 在创建时写入，
                        // 这里不再重复 SetWindowPos(HWND_TOPMOST)，避免额外 z 序重组。
                        // 贴图默认不进任务栏/Alt-Tab、不抢焦点（PIN-03），样式位由平台层写。
                    }
                    Err(err) => tracing::debug!(%err, "贴图窗口句柄绑定失败"),
                }
            }
            let mut pin = match Pin::new(
                key,
                window.clone(),
                item.image,
                PhysicalRect::new(x, y, width, height),
                placement,
                item.persist_key,
                &self.options,
            ) {
                Ok(pin) => pin,
                Err(err) => {
                    tracing::warn!(%err, "贴图窗口初始化失败");
                    if let Some(host) = self.options.host.as_ref() {
                        host.detached(key);
                    }
                    continue;
                }
            };
            // 隐藏窗口内先渲染离屏首帧并写入分层位图，成功上屏后平台层直接显示。
            // 不在失败时强行 set_visible(true)，避免把空白窗口映射出来造成白/黑闪。
            pin.pending_show = true;
            pin.render();
            if pin.pending_show {
                pin.render();
            }
            if pin.pending_show {
                pin.window.request_redraw();
            }
            let id = window.id();
            self.by_window.insert(id, self.pins.len());
            self.keys.insert(id, key);
            self.pins.push(pin);
            let index = self.pins.len() - 1;
            // 首帧已由平台层写入并显示（且平台层已 flush DWM），可立即触发交接回调，
            // 不依赖之后是否还会收到 RedrawRequested。
            self.maybe_notify_first_present(index, id);
            // 新窗口刚创建时是置顶层最后一员，后续点击它不必再提升。
            self.last_raised = Some(id);
        }
    }

    /// 只在本次新增批次的第一张贴图首次上屏后回调一次（与已有贴图的重绘隔离）。
    fn maybe_notify_first_present(&mut self, index: usize, window_id: WindowId) {
        let is_new_pin = self.first_present_key == self.keys.get(&window_id).copied();
        if !self.first_present_sent && is_new_pin && self.pins[index].presented_once {
            self.first_present_sent = true;
            if let Some(callback) = self.first_present.take() {
                callback();
            }
        }
    }

    /// 返回 `true` 表示最后一张贴图已关闭，调用方可以释放这个 view。
    pub(crate) fn handle_event(&mut self, window_id: WindowId, event: WindowEvent) -> bool {
        let Some(index) = self.index_of(window_id) else {
            return self.pins.is_empty();
        };
        let consumed = self.pins[index].forward_to_egui(&event);
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => {
                tracing::debug!(?window_id, ?event, "贴图窗口收到关闭事件");
                self.remove(window_id);
            }
            WindowEvent::Resized(raw_size) if raw_size.width > 0 && raw_size.height > 0 => {
                let pin = &mut self.pins[index];
                // 以窗口实际客户区为准：事件可能因缓冲而滞后（DPI 切换后我们已拉回矩形）。
                let actual = pin.window.inner_size();
                let size = if actual.width > 0 && actual.height > 0 {
                    actual
                } else {
                    raw_size
                };
                pin.resize(size.width, size.height);
                // DPI 切换时 winit 会把窗口挪到 OS 建议位置；贴图几何只认 rect，
                // 这里同步拉回（不需要时立即返回，不触发重绘）。
                pin.ensure_bounds();
            }
            WindowEvent::ScaleFactorChanged {
                mut inner_size_writer,
                ..
            } => {
                // winit 默认按 DPI 比重改窗口物理尺寸，贴图会被算大发糊。
                // 贴图按物理像素显示：保持 rect 尺寸不变，只让 egui 的
                // pixels_per_point 随事件更新（物理坐标布局不变）。
                let pin = &mut self.pins[index];
                let target = PhysicalSize::new(pin.rect.width.max(1), pin.rect.height.max(1));
                let _ = inner_size_writer.request_inner_size(target);
                // 事件在拖拽期间会被 winit 缓冲，此时 writer 已失效、winit 已按
                // DPI 改过窗口：直接同步拉回目标矩形，随后到达的 Resized 按实际尺寸忽略。
                pin.ensure_bounds();
                pin.window.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                self.pins[index].render();
                self.maybe_notify_first_present(index, window_id);
                if self.pins[index].close_requested {
                    self.pins[index].flush_persist(true);
                    self.remove(window_id);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.focused = Some(window_id);
                let pin = &mut self.pins[index];
                // `CursorMoved.position` 是相对窗口左上角的物理坐标；窗口一旦跟着
                // 鼠标移动，这个局部坐标会被“抵消”，直接用它会越拖越慢。拖拽时换算成
                // 屏幕坐标再求增量。
                let local = (position.x.round() as i32, position.y.round() as i32);
                let was_hover = pin.hover;
                pin.cursor = local;
                pin.hover = true;
                if let Some(grab) = pin.drag {
                    let global = (pin.rect.x + local.0, pin.rect.y + local.1);
                    let dx = global.0 - grab.0;
                    let dy = global.1 - grab.1;
                    let moved = pin.rect.offset(dx, dy);
                    // 分层窗口移动不重绘像素：单次 SetWindowPos(SWP_NOREDRAW) 由 DWM 直接平移位图。
                    let applied = pin.host.as_ref().is_some_and(|host| {
                        host.set_bounds(pin.key, moved.x, moved.y, moved.width, moved.height)
                    });
                    if !applied {
                        pin.window
                            .set_outer_position(PhysicalPosition::new(moved.x, moved.y));
                    }
                    pin.rect = moved;
                    pin.drag = Some(global);
                    pin.mark_dirty();
                }
                // 指针移动本身不需要重画静态图片；只有从外部进入时才需要
                // 把悬停工具条画出来。工具条按钮的 hover 由 egui 自己请求重绘。
                if !was_hover {
                    pin.window.request_redraw();
                }
            }
            WindowEvent::CursorLeft { .. } => {
                let pin = &mut self.pins[index];
                pin.hover = false;
                pin.pointer_over_toolbar = false;
                pin.toolbar_rect = None;
                pin.window.request_redraw();
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.pins[index].modifiers = modifiers.state();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                tracing::trace!(
                    ?window_id,
                    ?state,
                    ?button,
                    consumed,
                    click_through = self.pins[index].click_through,
                    "贴图鼠标按键"
                );
                if consumed {
                    return false;
                }
                self.focused = Some(window_id);
                let mut should_remove = false;
                let pin = &mut self.pins[index];
                if matches!(state, ElementState::Pressed)
                    && matches!(button, MouseButton::Left)
                    && self.last_raised != Some(window_id)
                {
                    // 只对左键选择提升层级，且同一张已置顶时不重复 SetWindowPos；
                    // 不 SetForegroundWindow（不抢焦点，§5.4）。
                    tracing::trace!(?window_id, "贴图提升 z 序");
                    if let Some(host) = self.options.host.as_ref() {
                        host.raise(pin.key);
                    }
                    self.last_raised = Some(window_id);
                }
                match (button, state) {
                    (MouseButton::Left, ElementState::Pressed) => {
                        let now = Instant::now();
                        let double = pin
                            .last_click
                            .is_some_and(|when| now.duration_since(when).as_millis() < 400);
                        pin.last_click = Some(now);
                        if double {
                            pin.click_through = !pin.click_through;
                            pin.hotspot_armed = false;
                            if let Some(host) = self.options.host.as_ref() {
                                host.set_click_through(pin.key, pin.click_through);
                            }
                            pin.window.set_cursor(if pin.click_through {
                                CursorIcon::Default
                            } else {
                                CursorIcon::Grab
                            });
                        } else if !pin.click_through {
                            pin.drag = Some((pin.rect.x + pin.cursor.0, pin.rect.y + pin.cursor.1));
                            pin.window.set_cursor(CursorIcon::Grabbing);
                        }
                    }
                    (MouseButton::Left, ElementState::Released) => {
                        pin.drag = None;
                        pin.flush_persist(true);
                        if !pin.click_through {
                            pin.window.set_cursor(CursorIcon::Grab);
                        }
                    }
                    (MouseButton::Right, ElementState::Pressed) => {
                        should_remove = true;
                    }
                    _ => {}
                }
                if should_remove {
                    self.remove(window_id);
                    return self.pins.is_empty();
                }
                pin.window.request_redraw();
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let pin = &mut self.pins[index];
                let steps = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y,
                    MouseScrollDelta::PixelDelta(position) => (position.y / 20.0) as f32,
                };
                let mut rendered = false;
                if pin.modifiers.control_key() {
                    pin.opacity = (pin.opacity + steps * 0.05).clamp(0.1, 1.0);
                    pin.mark_dirty();
                } else if pin.modifiers.alt_key() {
                    // Alt+滚轮连续调整阴影强度（PIN-10），0 即关闭。
                    pin.shadow_strength = (pin.shadow_strength + steps * 0.1).clamp(0.0, 1.0);
                    pin.mark_dirty();
                } else {
                    let step =
                        if self.options.scale_step.is_finite() && self.options.scale_step > 0.0 {
                            self.options.scale_step.clamp(0.01, 0.5)
                        } else {
                            0.1
                        };
                    let old = pin.scale;
                    pin.scale = (pin.scale * (1.0 + step).powf(steps)).clamp(0.1, 8.0);
                    if (pin.scale - old).abs() > f32::EPSILON {
                        pin.zoom_at = Some(Instant::now());
                        pin.resize_around_cursor(old);
                        // 边界已原子改完：在本次事件内立刻 configure + present，
                        // 不等下一轮 RedrawRequested，DWM 不会合成到拉伸的旧帧。
                        pin.render();
                        rendered = true;
                    }
                }
                if !rendered {
                    pin.window.request_redraw();
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state.is_pressed() => {
                let shift = self.pins[index].modifiers.shift_key();
                // 缩放/旋转已经在事件内同步渲染，避免再排队一次多余整窗重绘。
                let mut rendered = false;
                match &event.logical_key {
                    Key::Named(NamedKey::Escape) => {
                        if Instant::now() < self.esc_blocked_until {
                            tracing::debug!(?window_id, "忽略覆盖层关闭瞬间的 Esc");
                            return self.pins.is_empty();
                        }
                        tracing::debug!(?window_id, shift, "贴图窗口收到 Esc");
                        if shift {
                            let ids: Vec<WindowId> = self.by_window.keys().copied().collect();
                            for id in ids {
                                self.remove(id);
                            }
                        } else {
                            self.remove(window_id);
                        }
                    }
                    Key::Character(text) => match text.as_str() {
                        "+" | "=" => {
                            let pin = &mut self.pins[index];
                            let before = pin.scale;
                            pin.scale_by(1.1);
                            if (pin.scale - before).abs() > f32::EPSILON {
                                pin.render();
                                rendered = true;
                            }
                        }
                        "-" | "_" => {
                            let pin = &mut self.pins[index];
                            let before = pin.scale;
                            pin.scale_by(1.0 / 1.1);
                            if (pin.scale - before).abs() > f32::EPSILON {
                                pin.render();
                                rendered = true;
                            }
                        }
                        "r" | "R" => {
                            let pin = &mut self.pins[index];
                            pin.rotate();
                            pin.render();
                            rendered = true;
                        }
                        "[" => {
                            let pin = &mut self.pins[index];
                            pin.opacity = (pin.opacity - 0.05).clamp(0.1, 1.0);
                            pin.mark_dirty();
                        }
                        "]" => {
                            let pin = &mut self.pins[index];
                            pin.opacity = (pin.opacity + 0.05).clamp(0.1, 1.0);
                            pin.mark_dirty();
                        }
                        _ => {}
                    },
                    _ => {}
                }
                if !rendered && let Some(pin) = self.pins.get_mut(index) {
                    pin.window.request_redraw();
                }
            }
            _ => {}
        }
        self.pins.is_empty()
    }

    pub(crate) fn needs_poll(&self) -> bool {
        self.pins
            .iter()
            .any(|pin| pin.click_through || pin.hotspot_armed || pin.dirty_since.is_some())
    }

    pub(crate) fn tick(&mut self) {
        // 只重绘真正请求了 repaint 的贴图。之前任一贴图请求重绘会唤醒全部贴图，
        // 多张透明置顶层同时重绘会在屏幕上形成可见闪烁。
        for pin in &self.pins {
            if pin.egui.has_requested_repaint() {
                pin.window.request_redraw();
            }
        }
        for pin in &mut self.pins {
            pin.flush_persist(false);
        }
        // 穿透后窗口收不到鼠标，只能轮询全局光标：进入左上 24×24 热区就临时恢复交互（PIN-08）。
        let cursor = self
            .options
            .host
            .as_ref()
            .and_then(|host| host.cursor_position());
        let Some((cx, cy)) = cursor else {
            return;
        };
        for pin in &mut self.pins {
            if pin.click_through {
                let hot = cx >= pin.rect.x
                    && cx < pin.rect.x + HOTSPOT
                    && cy >= pin.rect.y
                    && cy < pin.rect.y + HOTSPOT;
                if hot {
                    pin.click_through = false;
                    pin.hotspot_armed = true;
                    if let Some(host) = pin.host.as_ref() {
                        host.set_click_through(pin.key, false);
                    }
                    pin.window.set_cursor(CursorIcon::Grab);
                    pin.window.request_redraw();
                }
            } else if pin.hotspot_armed && !pin.rect.contains(PhysicalPoint::new(cx, cy)) {
                pin.hotspot_armed = false;
                pin.click_through = true;
                if let Some(host) = pin.host.as_ref() {
                    host.set_click_through(pin.key, true);
                }
                pin.window.set_cursor(CursorIcon::Default);
                // 离开热区后恢复穿透：重绘一帧把左上角 24×24 热区提示清掉。
                pin.window.request_redraw();
            }
        }
    }
}

/// CLI `--pin` 的适配器：单事件循环跑到最后一张贴图关闭。
impl ApplicationHandler for PinApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.create_pending(event_loop);
        if self.pins.is_empty() {
            event_loop.exit();
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self.handle_event(window_id, event) {
            event_loop.exit();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.pins.is_empty() {
            event_loop.exit();
            return;
        }
        self.tick();
    }
}

struct Pin {
    key: u64,
    window: Arc<Window>,
    image: RawImage,
    rect: PhysicalRect,
    monitor_id: Option<u32>,
    scale: f32,
    opacity: f32,
    rotation: Rotation,
    shadow_strength: f32,
    click_through: bool,
    /// 穿透时鼠标进入左上热区后临时关闭穿透，离开窗口再恢复（PIN-08）。
    hotspot_armed: bool,
    hover: bool,
    /// 上一次指针是否落在工具条矩形内（points）。只有在工具条上/进出工具条的
    /// 那一次移动才需要整窗重绘，静态图片上的指针移动不再触发 present。
    pointer_over_toolbar: bool,
    /// 最近一帧画出的工具条矩形（points）；未显示工具条时为 None。
    toolbar_rect: Option<Rect>,
    /// 最近一次鼠标位置（窗口局部物理坐标）。
    cursor: (i32, i32),
    /// 拖拽起点（屏幕物理坐标）；窗口移动时局部坐标会被抵消，必须用屏幕坐标求增量。
    drag: Option<(i32, i32)>,
    last_click: Option<Instant>,
    zoom_at: Option<Instant>,
    modifiers: ModifiersState,
    /// 位置/缩放/透明度/旋转变化后待持久化的时间点（PIN-04）。
    dirty_since: Option<Instant>,
    persist_key: Option<u64>,
    close_requested: bool,
    egui: egui::Context,
    egui_state: egui_winit::State,
    /// 离屏渲染目标（非 sRGB BGRA，egui 输出精确 sRGB 编码的预乘像素）与读回缓冲。
    /// 不直接给窗口建交换链，避免 Windows 上 `DXGI_ALPHA_MODE_IGNORE` 的黑边/黑底问题。
    target: Option<wgpu::Texture>,
    target_view: Option<wgpu::TextureView>,
    target_size: (u32, u32),
    readback: Option<wgpu::Buffer>,
    readback_stride: u32,
    layered_bgra: Vec<u8>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    renderer: egui_wgpu::Renderer,
    texture: egui::TextureHandle,
    /// 连续离屏读回/GPU 失败次数；达到 3 次后重建设备资源。
    gpu_errors: u32,
    /// 首次上屏前的连续呈现失败次数；达到上限后关闭窗口释放预算，避免隐形占位。
    present_failures: u8,
    rebuild_pending: bool,
    /// 首帧写入分层位图前保持隐藏，像素上屏后再显示（消除贴图创建白闪/黑闪）。
    pending_show: bool,
    /// 是否至少成功呈现过一层像素帧。
    presented_once: bool,
    host: Option<Arc<dyn PinWindowHost>>,
    copy: Option<ImageSink>,
    save: Option<ImageSink>,
    font: Option<&'static [u8]>,
}

impl Pin {
    fn new(
        key: u64,
        window: Arc<Window>,
        image: RawImage,
        rect: PhysicalRect,
        placement: PinPlacement,
        persist_key: Option<u64>,
        options: &PinOptions,
    ) -> Result<Self> {
        let gpu = overlay::shared_gpu().context("贴图初始化共享 GPU 失败")?;
        let device = gpu.device;
        let queue = gpu.queue;
        let info = gpu.adapter.get_info();
        let format = wgpu::TextureFormat::Bgra8Unorm;
        // 像素级透明交给平台层分层窗口合成，不依赖 surface alpha_modes（实测 Win11/Win10
        // 的 Vulkan/DX12 交换链常只给 Opaque）。打印诊断信息便于核对显卡与后端差异。
        tracing::info!(
            key,
            backend = ?info.backend,
            adapter = %info.name,
            offscreen_format = ?format,
            presentation = "layered_premultiplied_bgra",
            "贴图使用离屏预乘渲染 + 分层窗口像素合成"
        );

        let egui = egui::Context::default();
        if let Some(font) = options.font {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "system-cjk".to_owned(),
                Arc::new(egui::FontData::from_static(font)),
            );
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts
                    .families
                    .entry(family)
                    .or_default()
                    .push("system-cjk".to_owned());
            }
            egui.set_fonts(fonts);
        }
        let egui_state = egui_winit::State::new(
            egui.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(8192),
        );
        // 先给 Context 注入 max_texture_side，否则大图会撞上 egui 默认的 2048。
        let _ = egui.run(
            egui::RawInput {
                max_texture_side: Some(8192),
                ..Default::default()
            },
            |_| {},
        );
        let pixels = egui::ColorImage::from_rgba_unmultiplied(
            [image.width as usize, image.height as usize],
            &image.rgba,
        );
        let texture = egui.load_texture(
            "jta-rust-pin",
            pixels,
            // 固定线性过滤：不随 scale 跨过 100% 重建纹理/重传像素，消除阈值处的跳变与卡顿。
            TextureOptions {
                magnification: egui::TextureFilter::Linear,
                minification: egui::TextureFilter::Linear,
                ..Default::default()
            },
        );
        let renderer = egui_wgpu::Renderer::new(&device, format, None, 1, false);
        Ok(Self {
            key,
            window,
            image,
            rect,
            monitor_id: placement.monitor_id,
            scale: placement.scale.clamp(0.1, 8.0),
            opacity: placement.opacity.clamp(0.1, 1.0),
            rotation: placement.rotation,
            shadow_strength: if options.shadow {
                placement.shadow.clamp(0.0, 1.0)
            } else {
                0.0
            },
            click_through: false,
            hotspot_armed: false,
            hover: false,
            pointer_over_toolbar: false,
            toolbar_rect: None,
            cursor: (0, 0),
            drag: None,
            last_click: None,
            zoom_at: None,
            modifiers: ModifiersState::empty(),
            dirty_since: None,
            persist_key,
            close_requested: false,
            egui,
            egui_state,
            target: None,
            target_view: None,
            target_size: (0, 0),
            readback: None,
            readback_stride: 0,
            layered_bgra: Vec::new(),
            device,
            queue,
            renderer,
            texture,
            gpu_errors: 0,
            present_failures: 0,
            rebuild_pending: false,
            pending_show: false,
            presented_once: false,
            host: options.host.clone(),
            copy: options.copy.clone(),
            save: options.save.clone(),
            font: options.font,
        })
    }

    fn image_origin(&self) -> (i32, i32) {
        (self.rect.x + SHADOW_MARGIN, self.rect.y + SHADOW_MARGIN)
    }

    fn image_size(&self) -> (u32, u32) {
        display_size(&self.image, self.scale, self.rotation)
    }

    fn placement(&self) -> PinPlacement {
        let (x, y) = self.image_origin();
        PinPlacement {
            x,
            y,
            scale: self.scale,
            opacity: self.opacity,
            rotation: self.rotation,
            shadow: self.shadow_strength,
            monitor_id: self.monitor_id,
        }
    }

    fn mark_dirty(&mut self) {
        self.dirty_since = Some(Instant::now());
    }

    fn flush_persist(&mut self, force: bool) {
        let Some(key) = self.persist_key else {
            return;
        };
        let due = self
            .dirty_since
            .is_some_and(|since| since.elapsed() >= PERSIST_DEBOUNCE);
        if !force && !due {
            return;
        }
        if self.dirty_since.take().is_some()
            && let Some(host) = self.host.as_ref()
        {
            host.persist(key, self.placement());
        }
    }

    /// 按图片区域左上角计算窗口矩形。分层窗口由 `present_layered` 在同一次
    /// `UpdateLayeredWindow` 里原子提交位置、尺寸与新像素，这里不提前改窗口外框，
    /// 避免「先挪窗、下一帧才换像素」造成的拉伸/错位中间帧。
    fn place_image(&mut self, image_x: i32, image_y: i32) {
        let (image_w, image_h) = self.image_size();
        let width = image_w + (SHADOW_MARGIN * 2) as u32;
        let height = image_h + (SHADOW_MARGIN * 2) as u32;
        let x = image_x - SHADOW_MARGIN;
        let y = image_y - SHADOW_MARGIN;
        self.rect = PhysicalRect::new(x, y, width, height);
    }

    fn resize_around_cursor(&mut self, old_scale: f32) {
        let ratio = self.scale / old_scale;
        let (old_x, old_y) = self.image_origin();
        let screen_x = self.rect.x + self.cursor.0;
        let screen_y = self.rect.y + self.cursor.1;
        let image_x = screen_x - ((screen_x - old_x) as f32 * ratio).round() as i32;
        let image_y = screen_y - ((screen_y - old_y) as f32 * ratio).round() as i32;
        self.place_image(image_x, image_y);
        self.zoom_at = Some(Instant::now());
        self.mark_dirty();
    }

    fn scale_by(&mut self, factor: f32) {
        let old = self.scale;
        self.scale = (self.scale * factor).clamp(0.1, 8.0);
        if (self.scale - old).abs() > f32::EPSILON {
            self.resize_around_cursor(old);
        }
    }

    /// 90° 旋转：保持图片中心不动，只换 UV 与窗口尺寸（PIN-07）。
    fn rotate(&mut self) {
        let (x, y) = self.image_origin();
        let (w, h) = self.image_size();
        let center_x = x + w as i32 / 2;
        let center_y = y + h as i32 / 2;
        self.rotation = self.rotation.next();
        let (new_w, new_h) = self.image_size();
        self.place_image(center_x - new_w as i32 / 2, center_y - new_h as i32 / 2);
        self.zoom_at = Some(Instant::now());
        self.mark_dirty();
    }

    fn resize(&mut self, width: u32, height: u32) {
        if self.rect.width == width && self.rect.height == height {
            // 分层呈现自身更新尺寸触发的 Resized 回声：矩形已是最新，不重复重绘。
            return;
        }
        self.rect.width = width;
        self.rect.height = height;
        self.window.request_redraw();
    }

    /// 把窗口拉回 `rect` 记录的位置与尺寸（DPI 切换后 winit 会按 OS 建议挪窗/改尺寸）。
    /// 已经一致时零开销返回。修正走单次 `SetWindowPos`，不产生多余重绘。
    fn ensure_bounds(&mut self) {
        let width = self.rect.width.max(1);
        let height = self.rect.height.max(1);
        let pos_ok = self
            .window
            .outer_position()
            .ok()
            .is_some_and(|pos| pos.x == self.rect.x && pos.y == self.rect.y);
        let size_ok = self.window.inner_size() == PhysicalSize::new(width, height);
        if pos_ok && size_ok {
            return;
        }
        let applied = self
            .host
            .as_ref()
            .is_some_and(|host| host.set_bounds(self.key, self.rect.x, self.rect.y, width, height));
        if !applied {
            if !pos_ok {
                self.window
                    .set_outer_position(PhysicalPosition::new(self.rect.x, self.rect.y));
            }
            if !size_ok {
                let _ = self
                    .window
                    .request_inner_size(PhysicalSize::new(width, height));
            }
        }
        if !size_ok {
            self.window.request_redraw();
        }
    }

    /// 离屏目标纹理与读回缓冲只在像素尺寸变化（或上次读回异常被释放）时重建。
    fn ensure_target_size(&mut self) {
        let width = self.rect.width.max(1);
        let height = self.rect.height.max(1);
        let needed_stride = layered_bytes_per_row(width);
        if self.target.is_some()
            && self.readback.is_some()
            && self.target_size == (width, height)
            && u64::from(self.readback_stride) == needed_stride
        {
            return;
        }
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("jta-rust-pin-offscreen"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("jta-rust-pin-readback"),
            size: needed_stride * u64::from(height),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.target = Some(texture);
        self.target_view = Some(view);
        self.target_size = (width, height);
        self.readback = Some(readback);
        self.readback_stride = needed_stride as u32;
    }

    /// 等待并读取离屏 BGRA 像素到紧凑 Vec（去掉 256 字节行对齐填充）。
    /// 失败/超时返回 false，由调用方释放旧 readback 缓冲，避免下次 map 触发已映射断言。
    fn copy_readback_to_bgra(&mut self, width: u32, height: u32) -> bool {
        let Some(buffer) = self.readback.as_ref() else {
            return false;
        };
        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let outcome = loop {
            let _ = self.device.poll(wgpu::Maintain::Poll);
            if let Ok(result) = rx.try_recv() {
                break Some(result);
            }
            if Instant::now() >= deadline {
                break None;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        match outcome {
            Some(Ok(())) => {
                {
                    let mapped = slice.get_mapped_range();
                    let row_bytes = width as usize * 4;
                    let stride = self.readback_stride as usize;
                    self.layered_bgra.resize(row_bytes * height as usize, 0);
                    for row in 0..height as usize {
                        let src = row * stride;
                        let dst = row * row_bytes;
                        self.layered_bgra[dst..dst + row_bytes]
                            .copy_from_slice(&mapped[src..src + row_bytes]);
                    }
                    drop(mapped);
                }
                buffer.unmap();
                true
            }
            Some(Err(err)) => {
                tracing::warn!(key = self.key, %err, "贴图离屏读回 map 失败");
                false
            }
            None => {
                tracing::warn!(key = self.key, "贴图离屏读回 map 超时");
                false
            }
        }
    }

    fn note_gpu_failure(&mut self) {
        self.gpu_errors = self.gpu_errors.saturating_add(1);
        if self.gpu_errors >= 3 {
            self.rebuild_pending = true;
            self.gpu_errors = 0;
        }
    }

    fn forward_to_egui(&mut self, event: &WindowEvent) -> bool {
        // `RedrawRequested` 不能再喂给 egui：egui-winit 对它固定返回
        // `repaint = true`，会让 `request_redraw` 在 RedrawRequested 内部
        // 再次触发，形成永久重绘循环。
        if matches!(event, WindowEvent::RedrawRequested) {
            return false;
        }
        let response = self.egui_state.on_window_event(self.window.as_ref(), event);
        // 静态图片不因指针移动而重绘；只有指针在工具条上（或刚从工具条移出，
        // 需要清掉按钮 hover）时才放行重绘。egui-winit 对所有 CursorMoved 固定
        // 返回 repaint=true，不能只靠 response.repaint 判断。
        let wants_repaint = response.repaint
            && match event {
                WindowEvent::CursorMoved { position, .. } => {
                    self.hover && !self.click_through && self.track_toolbar_pointer(*position)
                }
                _ => true,
            };
        if wants_repaint {
            self.window.request_redraw();
        }
        response.consumed
    }

    /// 更新「指针是否在工具条上」，返回本次移动是否需要重绘：
    /// 进入、在工具条内移动、移出工具条各放行一次；在图片上的普通移动返回 false。
    fn track_toolbar_pointer(&mut self, position: PhysicalPosition<f64>) -> bool {
        let inside = self
            .toolbar_rect
            .is_some_and(|rect| rect.contains(self.to_points(position)));
        let was_inside = self.pointer_over_toolbar;
        self.pointer_over_toolbar = inside;
        inside || was_inside
    }

    fn to_points(&self, position: PhysicalPosition<f64>) -> egui::Pos2 {
        let ppp = self.egui.pixels_per_point().max(0.1);
        pos2(position.x as f32 / ppp, position.y as f32 / ppp)
    }

    fn rebuild_gpu(&mut self) {
        let Some(gpu) = overlay::recreate_gpu() else {
            return;
        };
        let format = wgpu::TextureFormat::Bgra8Unorm;
        // 离屏目标与读回缓冲绑在旧 device 上，置空后由 ensure_target_size 在新 device 上重建。
        self.target = None;
        self.target_view = None;
        self.target_size = (0, 0);
        self.readback = None;
        self.readback_stride = 0;

        self.egui = egui::Context::default();
        if let Some(font) = self.font {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "system-cjk".to_owned(),
                Arc::new(egui::FontData::from_static(font)),
            );
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts
                    .families
                    .entry(family)
                    .or_default()
                    .push("system-cjk".to_owned());
            }
            self.egui.set_fonts(fonts);
        }
        let max_side = gpu.device.limits().max_texture_dimension_2d;
        let egui_state = egui_winit::State::new(
            self.egui.clone(),
            egui::ViewportId::ROOT,
            self.window.as_ref(),
            Some(self.window.scale_factor() as f32),
            self.window.theme(),
            Some(max_side as usize),
        );
        let pixels = egui::ColorImage::from_rgba_unmultiplied(
            [self.image.width as usize, self.image.height as usize],
            &self.image.rgba,
        );
        let texture = self.egui.load_texture(
            "jta-rust-pin",
            pixels,
            TextureOptions {
                magnification: egui::TextureFilter::Linear,
                minification: egui::TextureFilter::Linear,
                ..Default::default()
            },
        );
        self.renderer = egui_wgpu::Renderer::new(&gpu.device, format, None, 1, false);
        self.device = gpu.device;
        self.queue = gpu.queue;
        self.egui_state = egui_state;
        self.texture = texture;
        self.gpu_errors = 0;
        self.rebuild_pending = false;
        tracing::warn!(key = self.key, "贴图 GPU 已重建（离屏渲染资源）");
        self.window.request_redraw();
    }

    fn render(&mut self) {
        // §6.3：贴图渲染 panic 不能带走整个进程。
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.render_inner())).is_err() {
            tracing::error!(key = self.key, "贴图渲染发生 panic，已拦截");
            // panic 可能发生在映射期间：丢弃旧读回缓冲，防止下次 map 命中“已映射”断言。
            self.readback = None;
            self.note_render_failure(false);
        }
    }

    fn note_render_failure(&mut self, gpu_error: bool) {
        if gpu_error {
            self.note_gpu_failure();
            self.readback = None;
        }
        self.present_failures = self.present_failures.saturating_add(1);
        if self.pending_show && self.present_failures >= 4 {
            tracing::error!(key = self.key, "贴图首帧多次呈现失败，关闭窗口并释放预算");
            self.close_requested = true;
        }
        self.window.request_redraw();
    }

    fn render_inner(&mut self) {
        if self.close_requested {
            return;
        }
        if self.rebuild_pending {
            self.rebuild_gpu();
            return;
        }
        let raw_input = self.egui_state.take_egui_input(self.window.as_ref());
        let ctx = self.egui.clone();
        let output = ctx.run(raw_input, |ctx| self.paint(ctx));
        self.egui_state
            .handle_platform_output(self.window.as_ref(), output.platform_output);
        // paint 里的旋转只改了 self.rect；在这里按最新尺寸对齐离屏目标，
        // 随后用同一次 UpdateLayeredWindow 原子提交新位置、新尺寸与新像素。
        self.ensure_target_size();
        let width = self.target_size.0;
        let height = self.target_size.1;
        let pixels_per_point = output.pixels_per_point;
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [width, height],
            pixels_per_point,
        };
        for (id, delta) in &output.textures_delta.set {
            self.renderer
                .update_texture(&self.device, &self.queue, *id, delta);
        }
        let jobs = ctx.tessellate(output.shapes, pixels_per_point);
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("jta-rust-pin"),
            });
        self.renderer
            .update_buffers(&self.device, &self.queue, &mut encoder, &jobs, &screen);
        let (Some(view), Some(target), Some(readback)) = (
            self.target_view.as_ref(),
            self.target.as_ref(),
            self.readback.as_ref(),
        ) else {
            self.note_render_failure(true);
            return;
        };
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("jta-rust-pin"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                })
                .forget_lifetime();
            self.renderer.render(&mut pass, &jobs, &screen);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.readback_stride),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(Some(encoder.finish()));
        for id in &output.textures_delta.free {
            self.renderer.free_texture(id);
        }

        if !self.copy_readback_to_bgra(width, height) {
            self.note_render_failure(true);
            return;
        }
        self.gpu_errors = 0;

        let show = self.pending_show;
        let rect = self.rect;
        let presented = self
            .host
            .as_ref()
            .is_some_and(|host| host.present_layered(self.key, rect, &self.layered_bgra, show));
        if !presented {
            self.note_render_failure(false);
            return;
        }
        self.present_failures = 0;
        self.presented_once = true;
        if self.pending_show {
            self.pending_show = false;
            if let Some(host) = self.host.as_ref() {
                host.after_show(self.key);
            }
            // 分层位图已写入并由平台层显示（且已 flush DWM）：不再调用 set_visible 或额外
            // request_redraw，避免 winit 重写 GWL_EXSTYLE 和多刷一帧。
        }
    }

    fn paint(&mut self, ctx: &egui::Context) {
        let ppp = ctx.pixels_per_point();
        let width = self.rect.width as f32 / ppp;
        let height = self.rect.height as f32 / ppp;
        // 窗口永远比图片大一圈外边距，阴影/描边才不会被 CentralPanel 裁掉（PIN-10）。
        let margin = SHADOW_MARGIN as f32 / ppp;
        let image = Rect::from_min_max(pos2(margin, margin), pos2(width - margin, height - margin));
        let opacity = self.opacity.clamp(0.1, 1.0);
        let mut copy = false;
        let mut save = false;
        let mut close = false;
        let mut toggle_through = false;
        let mut rotate = false;
        let mut delta_opacity = 0.0_f32;

        // 直接画在背景层：不要用 CentralPanel。CentralPanel 会注册一个覆盖整窗的
        // 交互层，egui-winit 因此在任何位置都会把鼠标按下标记为 consumed，贴图就拖不动了。
        let painter = ctx.layer_painter(egui::LayerId::background());

        if self.shadow_strength > 0.0 {
            painter.rect_filled(
                image.expand(3.0),
                4.0,
                Color32::from_rgba_premultiplied(
                    0,
                    0,
                    0,
                    (70.0 * opacity * self.shadow_strength) as u8,
                ),
            );
        }
        painter.image(
            self.texture.id(),
            image,
            self.rotation.uv(),
            // 未预乘白色 + alpha；egui 会转成预乘，避免 alpha 与 RGB 不一致导致发亮。
            Color32::from_rgba_unmultiplied(255, 255, 255, (255.0 * opacity) as u8),
        );
        painter.rect_stroke(
            image,
            0.0,
            egui::Stroke::new(
                1.0_f32,
                Color32::from_rgba_premultiplied(255, 255, 255, 180),
            ),
            egui::StrokeKind::Inside,
        );
        if self.click_through {
            // 24×24 切回热区（PIN-08）：穿透时唯一可点的地方。
            let hot = Rect::from_min_size(pos2(0.0, 0.0), vec2(24.0, 24.0));
            painter.rect_filled(hot, 4.0, Color32::from_rgba_premultiplied(0, 0, 0, 90));
            painter.text(
                hot.center(),
                egui::Align2::CENTER_CENTER,
                "↖",
                FontId::proportional(13.0),
                Color32::WHITE,
            );
        }
        if self
            .zoom_at
            .is_some_and(|at| at.elapsed().as_millis() < 800)
        {
            let text = format!("{}%", (self.scale * 100.0).round() as u32);
            let galley = painter.layout_no_wrap(text, FontId::proportional(14.0), Color32::WHITE);
            let size = galley.size();
            let origin = pos2((width - size.x) / 2.0, 4.0);
            painter.rect_filled(
                Rect::from_min_size(origin, size).expand(4.0),
                4.0,
                Color32::from_rgba_premultiplied(0, 0, 0, 180),
            );
            painter.galley(origin, galley, Color32::WHITE);
        }

        if self.hover && !self.click_through {
            let area = egui::Area::new(egui::Id::new(("pin-toolbar", self.key)))
                .fixed_pos(pos2(6.0, (height - 30.0).max(0.0)))
                .order(egui::Order::Foreground)
                .movable(false)
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style())
                        .inner_margin(egui::Margin::symmetric(4, 2))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if ui.button(tr(I18nKey::PinCopy)).clicked() {
                                    copy = true;
                                }
                                if ui.button(tr(I18nKey::PinSave)).clicked() {
                                    save = true;
                                }
                                if ui.button(tr(I18nKey::PinThrough)).clicked() {
                                    toggle_through = true;
                                }
                                if ui.button(tr(I18nKey::PinRotate)).clicked() {
                                    rotate = true;
                                }
                                if ui.button("-").clicked() {
                                    delta_opacity -= 0.05;
                                }
                                if ui.button("+").clicked() {
                                    delta_opacity += 0.05;
                                }
                                if ui.button(tr(I18nKey::PinClose)).clicked() {
                                    close = true;
                                }
                            });
                        });
                });
            // 记下本帧工具条矩形，供 CursorMoved 判断是否落在工具条上。
            self.toolbar_rect = Some(area.response.rect);
        } else {
            self.toolbar_rect = None;
            self.pointer_over_toolbar = false;
        }

        if delta_opacity != 0.0 {
            let next = (self.opacity + delta_opacity).clamp(0.1, 1.0);
            self.opacity = next;
            self.zoom_at = Some(Instant::now());
            self.mark_dirty();
        }
        if rotate {
            self.rotate();
        }
        if copy && let Some(callback) = self.copy.as_ref() {
            callback(&self.image);
        }
        if save && let Some(callback) = self.save.as_ref() {
            callback(&self.image);
        }
        if toggle_through {
            self.click_through = !self.click_through;
            self.hotspot_armed = false;
            if let Some(host) = self.host.as_ref() {
                host.set_click_through(self.key, self.click_through);
            }
        }
        if close {
            // 关闭必须真正销毁窗口并回收预算（PIN-09 / PIN-11），不能只隐藏。
            self.close_requested = true;
            self.window.request_redraw();
        }
    }
}

pub(crate) fn gpu_for(
    window: &Window,
) -> Result<(wgpu::Instance, wgpu::Adapter, wgpu::Device, wgpu::Queue)> {
    if let Some(gpu) = overlay::shared_gpu() {
        return Ok((
            gpu.instance.clone(),
            gpu.adapter.clone(),
            gpu.device.clone(),
            gpu.queue.clone(),
        ));
    }
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        ..Default::default()
    });
    let surface = instance
        .create_surface(window)
        .context("创建临时 surface 失败")?;
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: Some(&surface),
        force_fallback_adapter: false,
    }))
    .context("找不到贴图可用的 GPU 适配器")?;
    let (device, queue) = pollster::block_on(adapter.request_device(
        &wgpu::DeviceDescriptor {
            label: Some("jta-rust-pin"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
        },
        None,
    ))
    .context("创建贴图 GPU 设备失败")?;
    Ok((instance, adapter, device, queue))
}

fn desktop_bounds(event_loop: &ActiveEventLoop) -> PhysicalRect {
    let mut bounds: Option<PhysicalRect> = None;
    for monitor in event_loop.available_monitors() {
        let position = monitor.position();
        let size = monitor.size();
        let rect = PhysicalRect::new(position.x, position.y, size.width, size.height);
        bounds = Some(bounds.map_or(rect, |current| current.union(rect)));
    }
    // 没有显示器时给一个安全回退，正常路径不会走到这里。
    bounds.unwrap_or_else(|| PhysicalRect::new(0, 0, 1920, 1080))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(w: u32, h: u32) -> RawImage {
        RawImage::from_rgba(w, h, vec![255; w as usize * h as usize * 4]).unwrap()
    }

    #[test]
    fn budget_counts_pixels_not_windows() {
        let small = image(100, 100);
        assert!(budget_allows(0, 0, &small, 64, 64));
        // 64 MP 预算：3 张 8K 会被拒绝；0.1 MP 的小图不受张数以外的限制。
        assert!(!budget_allows(2, 132_710_400, &image(3840, 2160), 64, 64));
        assert!(!budget_allows(64, 0, &small, 64, 64));
    }

    #[test]
    fn budget_rejects_when_max_windows_is_zero() {
        assert!(!budget_allows(0, 0, &image(16, 16), 0, 64));
    }

    #[test]
    fn rotation_cycles_and_swaps_display_size() {
        let img = image(400, 200);
        assert_eq!(display_size(&img, 1.0, Rotation::Deg0), (400, 200));
        assert_eq!(display_size(&img, 1.0, Rotation::Deg90), (200, 400));
        assert_eq!(display_size(&img, 1.0, Rotation::Deg180), (400, 200));
        assert_eq!(display_size(&img, 1.0, Rotation::Deg270), (200, 400));
        assert_eq!(display_size(&img, 2.0, Rotation::Deg90), (400, 800));

        let mut rotation = Rotation::Deg0;
        for expected in [90, 180, 270, 0] {
            rotation = rotation.next();
            assert_eq!(rotation.degrees(), expected);
        }
        assert_eq!(Rotation::from_degrees(450), Rotation::Deg90);
        assert_eq!(Rotation::from_degrees(123), Rotation::Deg0);
    }

    #[test]
    fn window_rect_keeps_image_origin_exactly() {
        let desktop = PhysicalRect::new(0, 0, 1920, 1080);
        let placement = PinPlacement::new(100, 200);
        let rect = window_rect(desktop, 400, 300, &placement);
        assert_eq!(rect, PhysicalRect::new(94, 194, 412, 312));
        assert_eq!(
            (rect.x + SHADOW_MARGIN, rect.y + SHADOW_MARGIN),
            (100, 200),
            "窗口原点必须由图片原点回推，不能引入任何额外偏移"
        );
    }

    #[test]
    fn window_rect_does_not_push_selection_inward_at_screen_edges() {
        let desktop = PhysicalRect::new(0, 0, 1920, 1080);
        // 贴边选区：窗口（含透明阴影边距）可以溢出桌面，但图片必须仍然从 0,0 开始。
        let rect = window_rect(desktop, 400, 300, &PinPlacement::new(0, 0));
        assert_eq!(rect.x, -SHADOW_MARGIN);
        assert_eq!(rect.y, -SHADOW_MARGIN);
        assert_eq!((rect.x + SHADOW_MARGIN, rect.y + SHADOW_MARGIN), (0, 0));
    }

    #[test]
    fn window_rect_clamps_restored_offscreen_placement_at_image_level() {
        let desktop = PhysicalRect::new(0, 0, 1920, 1080);
        let rect = window_rect(desktop, 400, 300, &PinPlacement::new(5000, -100));
        assert_eq!((rect.x + SHADOW_MARGIN, rect.y + SHADOW_MARGIN), (1520, 0));
    }

    #[test]
    fn placement_keeps_image_geometry_outside_the_shadow_margin() {
        let img = image(100, 50);
        let placement = PinPlacement {
            x: 10,
            y: 20,
            scale: 1.5,
            opacity: 0.8,
            rotation: Rotation::Deg90,
            shadow: 1.0,
            monitor_id: None,
        };
        let (w, h) = display_size(&img, placement.scale, placement.rotation);
        assert_eq!((w, h), (75, 150));
        // 窗口尺寸 = 图片 + 两侧外边距；图片原点由外边距回推，不能把阴影算进图片。
        assert_eq!(w + (SHADOW_MARGIN * 2) as u32, 87);
        assert_eq!(placement.x - SHADOW_MARGIN, 4);
    }

    #[test]
    fn layered_bytes_per_row_aligns_to_256_without_overflow() {
        assert_eq!(layered_bytes_per_row(1), 256);
        assert_eq!(layered_bytes_per_row(64), 256);
        assert_eq!(layered_bytes_per_row(65), 512);
        assert_eq!(layered_bytes_per_row(1920), 7680);
        assert_eq!(layered_bytes_per_row(0), 256);
        assert!(layered_bytes_per_row(65535) >= 65535 * 4);
    }
}
