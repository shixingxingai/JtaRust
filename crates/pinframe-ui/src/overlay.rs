//! 截图覆盖层（M2：wgpu + egui）。
//!
//! 职责：把冻结帧铺满虚拟桌面、压暗、画选区与放大镜、显示尺寸/色值标签与工具栏，
//! 返回用户在 `ScreenSpace` 里选的矩形（或「另存为」请求）。
//! 不负责抓屏（`pinframe-win`）、不负责落盘（`pinframe-app`），也不做标注（M3）。
//!
//! **渲染链路**（§8.5）：wgpu surface + `egui_wgpu::Renderer`。冻结帧作为一张纹理铺满，
//! 压暗 / 边框 / 准星 / 放大镜 / 文字全部由 egui 绘制——M3 的马赛克、模糊等 shader 再以
//! 自定义 `egui_wgpu::Callback` 接入，不需要换渲染框架。
//!
//! 文字依赖字体：默认 egui 字体不含中文，`pinframe-app` 会把系统字体（SimHei）传进来；
//! 拿不到时工具栏退回英文，功能不受影响。

use std::num::NonZeroU32;
use std::sync::Arc;

use anyhow::{Context, Result};
use egui::{Color32, FontId, Rect, TextureOptions, pos2, vec2};
use pinframe_platform::CapturedFrame;
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{CursorIcon, Window, WindowLevel};

use pinframe_core::geom::{PhysicalPoint, PhysicalRect};

/// 覆盖层可配置项。字体为空时用英文标签，不让中文变豆腐块。
#[derive(Debug, Default, Clone)]
pub struct OverlayOptions {
    /// TrueType 字体字节（`pinframe-app` 从系统字体读取）。
    /// 用 `Arc` 是为了多帧共享一份 10 MB 的字体，不重复拷贝。
    pub font: Option<Arc<[u8]>>,
}

/// 覆盖层要的一块冻结帧。宽高与 origin 都是 `ScreenSpace` 物理像素。
#[derive(Debug, Clone)]
pub struct FrozenFrame {
    pub width: u32,
    pub height: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub rgba: Arc<[u8]>,
    /// 各显示器的 `ScreenSpace` 矩形。`Ctrl+Shift+A` 按光标所在屏选全屏要用（CAP-06）；
    /// 为空时退化为「整块虚拟桌面」。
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

    pub fn with_monitors(mut self, monitors: Vec<PhysicalRect>) -> Self {
        self.monitors = monitors;
        self
    }

    pub fn bounds(&self) -> PhysicalRect {
        PhysicalRect::new(self.origin_x, self.origin_y, self.width, self.height)
    }

    /// 取帧内某个物理像素的颜色（`FrameSpace`，越界返回 `None`）。
    pub fn pixel_at(&self, x: i32, y: i32) -> Option<Color32> {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return None;
        }
        let start = (y as usize * self.width as usize + x as usize) * 4;
        let pixel = self.rgba.get(start..start + 4)?;
        Some(Color32::from_rgb(pixel[0], pixel[1], pixel[2]))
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

/// 一次覆盖层的结局。矩形都是 `ScreenSpace`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Cancelled,
    /// 复制到剪贴板。
    Selected(PhysicalRect),
    /// 另存为（OUT-02）：由调用方决定目录与编码格式。
    Save(PhysicalRect),
}

/// 未选区压暗：黑色 55% 不透明度等价于原亮度 45%（§9.2）。
const DIM_ALPHA: u8 = 140;
/// 选区边框宽度（物理像素）。
const BORDER: i32 = 2;
/// 产品强调色 `#FF3B30`。
const ACCENT: Color32 = Color32::from_rgb(0xFF, 0x3B, 0x30);
const BORDER_COLOR: Color32 = Color32::WHITE;
/// 准星用中性灰（预乘 alpha），深色桌面上也能看见。
const CROSSHAIR_COLOR: Color32 = Color32::from_rgba_premultiplied(110, 110, 110, 110);
const LABEL_BG: Color32 = Color32::from_rgba_premultiplied(0, 0, 0, 180);
const LABEL_FONT_SIZE: f32 = 13.0;
const TOOLBAR_MARGIN: i32 = 8;
/// 工具栏估算尺寸（逻辑点）。实际尺寸由 egui 布局决定，定位用估算值 + 之后钳制。
const TOOLBAR_ESTIMATE: (f32, f32) = (210.0, 36.0);
/// 放大镜：光标周围 15×15 像素、8× 放大（§9.2 的 8×8 邻域放大 8× 的落地版）。
const MAG_HALF: i32 = 7;
const MAG_SCALE: i32 = 8;
const MAG_MARGIN: i32 = 16;
const MAG_SPAN: i32 = (MAG_HALF * 2 + 1) * MAG_SCALE;

/// 进程级 GPU 上下文。适配器枚举实测 260~270 ms（DX12），绝不能落在热键路径上：
/// GUI 启动时 `prewarm_gpu()`，第一次截图直接复用（§9.1 的预创建思路）。
struct GpuContext {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
}

fn shared_gpu() -> Option<&'static GpuContext> {
    static GPU: std::sync::OnceLock<Option<GpuContext>> = std::sync::OnceLock::new();
    GPU.get_or_init(|| {
        let started = std::time::Instant::now();
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            ..Default::default()
        });
        // 这里没有 surface 可比对，先要一个高性能适配器；真正建 surface 时再校验格式。
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
        }))?;
        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("pinframe-overlay"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                memory_hints: wgpu::MemoryHints::default(),
            },
            None,
        ))
        .ok()?;
        tracing::debug!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            "wgpu 设备预热完成"
        );
        Some(GpuContext {
            instance,
            adapter,
            device,
            queue,
        })
    })
    .as_ref()
}

/// 后台预热 GPU（适配器 + 设备 ≈ 270 ms）。GUI 启动时调用；失败不影响功能，
/// 只是第一次截图会现场付这笔钱。
pub fn prewarm_gpu() {
    let spawned = std::thread::Builder::new()
        .name("pinframe-gpu-warm".into())
        .spawn(|| {
            let _ = shared_gpu();
        });
    if let Err(err) = spawned {
        tracing::debug!(%err, "无法创建 GPU 预热线程");
    }
}

pub fn run(frame: FrozenFrame, options: OverlayOptions) -> Result<Outcome> {
    let width = NonZeroU32::new(frame.width).context("冻结帧宽度为 0")?;
    let height = NonZeroU32::new(frame.height).context("冻结帧高度为 0")?;

    let event_loop = EventLoop::new().context("创建覆盖层事件循环失败")?;
    event_loop.set_control_flow(ControlFlow::Wait);

    let autoselect = std::env::var("PINFRAME_OVERLAY_AUTOSELECT")
        .ok()
        .and_then(|spec| parse_autoselect(&spec, frame.bounds()));

    let mut app = Overlay {
        frame,
        options,
        size: (width, height),
        window: None,
        surface: None,
        device: None,
        queue: None,
        config: None,
        renderer: None,
        egui: egui::Context::default(),
        egui_state: None,
        texture: None,
        cursor: (0, 0),
        selection: None,
        drag: None,
        last_click: None,
        modifiers: winit::keyboard::ModifiersState::empty(),
        outcome: None,
        autoselect,
        autosave: std::env::var_os("PINFRAME_OVERLAY_AUTOSAVE").is_some(),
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
    options: OverlayOptions,
    size: (NonZeroU32, NonZeroU32),
    window: Option<Arc<Window>>,
    surface: Option<wgpu::Surface<'static>>,
    device: Option<wgpu::Device>,
    queue: Option<wgpu::Queue>,
    config: Option<wgpu::SurfaceConfiguration>,
    renderer: Option<egui_wgpu::Renderer>,
    egui: egui::Context,
    egui_state: Option<egui_winit::State>,
    texture: Option<egui::TextureHandle>,
    cursor: (i32, i32),
    selection: Option<PhysicalRect>,
    drag: Option<Drag>,
    /// 双击判定（时间 + 位置），只在选区内点击时用。
    last_click: Option<(std::time::Instant, (i32, i32))>,
    modifiers: winit::keyboard::ModifiersState,
    outcome: Option<Outcome>,
    /// 自动选区（只给自动化验证用，正常运行时为 `None`）。
    autoselect: Option<PhysicalRect>,
    /// 自动选区后直接走「另存为」（`PINFRAME_OVERLAY_AUTOSAVE`，用于无人值守验证 OUT-02）。
    autosave: bool,
    opened: std::time::Instant,
    first_frame_logged: bool,
    /// 自动选区前的停留时间（`PINFRAME_OVERLAY_HOLD_MS`），用于人工确认渲染效果。
    hold: std::time::Duration,
}

impl ApplicationHandler for Overlay {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let attributes = Window::default_attributes()
            .with_title("Pinframe")
            .with_decorations(false)
            .with_resizable(false)
            .with_transparent(false)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_position(PhysicalPosition::new(
                self.frame.origin_x,
                self.frame.origin_y,
            ))
            .with_inner_size(PhysicalSize::new(self.frame.width, self.frame.height));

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

        if let Err(err) = self.init_gpu(&window) {
            tracing::error!(%err, "初始化覆盖层 GPU 失败");
            event_loop.exit();
            return;
        }

        self.window = Some(window.clone());
        window.request_redraw();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        // egui 先吃事件：点在工具栏上时不能再当成「拉选区」。
        let consumed = self.forward_to_egui(&event);

        match event {
            WindowEvent::CloseRequested => self.finish(event_loop, Outcome::Cancelled),
            WindowEvent::Resized(size) if size.width > 0 && size.height > 0 => {
                self.resize(size.width, size.height);
            }
            WindowEvent::RedrawRequested => {
                // 先画，再判断自动选区——顺序反了会让调试用的停留期显示一片白。
                self.render();

                if self.outcome.is_some() {
                    event_loop.exit();
                    return;
                }
                if let Some(rect) = self.autoselect {
                    if self.opened.elapsed() >= self.hold {
                        self.autoselect = None;
                        let outcome = if self.autosave {
                            Outcome::Save(rect)
                        } else {
                            Outcome::Selected(rect)
                        };
                        self.finish(event_loop, outcome);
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
            WindowEvent::MouseInput { state, button, .. } if !consumed => {
                let point = self.cursor;
                match (button, state) {
                    (MouseButton::Left, ElementState::Pressed) => {
                        let inside = self.selection.is_some_and(|rect| {
                            rect.contains(PhysicalPoint::new(point.0, point.1))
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
            WindowEvent::KeyboardInput { event, .. } if !consumed => {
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
                    Key::Character(text) if pressed && control => {
                        let text = text.to_ascii_lowercase();
                        match text.as_str() {
                            // Ctrl+C 与 Enter 等价（§5.6）。
                            "c" => {
                                if let Some(rect) = self.selection_screen() {
                                    self.finish(event_loop, Outcome::Selected(rect));
                                }
                            }
                            // Ctrl+S 另存为（OUT-02）。
                            "s" => {
                                if let Some(rect) = self.selection_screen() {
                                    self.finish(event_loop, Outcome::Save(rect));
                                }
                            }
                            "a" if shift => self.select_monitor(),
                            // Ctrl+A：整个虚拟桌面（CAP-06 的等价入口）。
                            "a" => {
                                self.selection = Some(PhysicalRect::new(
                                    0,
                                    0,
                                    self.frame.width,
                                    self.frame.height,
                                ));
                            }
                            _ => {}
                        }
                        self.request_redraw();
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.outcome.is_some() {
            event_loop.exit();
            return;
        }
        // 只在 egui 真的要下一帧时重绘（悬停动画等），别把覆盖层做成 60fps 常亮。
        if self.egui.has_requested_repaint()
            && let Some(window) = self.window.as_ref()
        {
            window.request_redraw();
        }
    }
}

impl Overlay {
    fn init_gpu(&mut self, window: &Arc<Window>) -> Result<()> {
        let phase = std::time::Instant::now();
        // 预热过就直接复用；否则现场初始化（CLI 一次性进程会走这条）。
        let shared = shared_gpu();
        let (instance, adapter, device, queue) = match shared {
            Some(gpu) => (
                gpu.instance.clone(),
                gpu.adapter.clone(),
                gpu.device.clone(),
                gpu.queue.clone(),
            ),
            None => {
                let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
                    backends: wgpu::Backends::PRIMARY,
                    ..Default::default()
                });
                let temp_surface = instance
                    .create_surface(window.clone())
                    .context("创建 wgpu surface 失败")?;
                let adapter =
                    pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                        power_preference: wgpu::PowerPreference::HighPerformance,
                        compatible_surface: Some(&temp_surface),
                        force_fallback_adapter: false,
                    }))
                    .context("找不到可用的 GPU 适配器")?;
                let (device, queue) = pollster::block_on(adapter.request_device(
                    &wgpu::DeviceDescriptor {
                        label: Some("pinframe-overlay"),
                        required_features: wgpu::Features::empty(),
                        required_limits: wgpu::Limits::default(),
                        memory_hints: wgpu::MemoryHints::default(),
                    },
                    None,
                ))
                .context("创建 wgpu 设备失败")?;
                (instance, adapter, device, queue)
            }
        };
        let surface = instance
            .create_surface(window.clone())
            .context("创建 wgpu surface 失败")?;
        let prepare_ms = phase.elapsed().as_millis() as u64;
        let phase = std::time::Instant::now();

        let caps = surface.get_capabilities(&adapter);
        if caps.formats.is_empty() {
            return Err(anyhow::anyhow!("适配器不支持该窗口 surface（无可用格式）"));
        }
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|format| format.is_srgb())
            .unwrap_or(caps.formats[0]);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: self.frame.width,
            height: self.frame.height,
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            // 2 buffer：三屏 4K 时 swapchain 显存要留在 §1.4 的瞬时峰值预算内（§9.1）。
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &config);

        self.renderer = Some(egui_wgpu::Renderer::new(&device, format, None, 1, false));
        self.egui_state = Some(egui_winit::State::new(
            self.egui.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(8192),
        ));
        self.surface = Some(surface);
        self.device = Some(device);
        self.queue = Some(queue);
        self.config = Some(config);

        let setup_ms = phase.elapsed().as_millis() as u64;
        let phase = std::time::Instant::now();
        self.install_fonts();
        let fonts_ms = phase.elapsed().as_millis() as u64;
        let phase = std::time::Instant::now();
        self.upload_frame_texture()?;
        tracing::debug!(
            prepare_ms,
            setup_ms,
            fonts_ms,
            texture_ms = phase.elapsed().as_millis() as u64,
            "覆盖层 GPU 初始化分阶段"
        );
        Ok(())
    }

    fn install_fonts(&self) {
        let Some(font) = self.options.font.as_ref() else {
            return;
        };
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "system-cjk".to_owned(),
            Arc::new(egui::FontData::from_owned(font.to_vec())),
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

    fn upload_frame_texture(&mut self) -> Result<()> {
        let image = egui::ColorImage::from_rgba_unmultiplied(
            [self.frame.width as usize, self.frame.height as usize],
            &self.frame.rgba,
        );
        // 放大镜要最近的像素，不能插值；缩小时用线性避免摩尔纹。
        self.texture = Some(self.egui.load_texture(
            "pinframe-frozen",
            image,
            TextureOptions {
                magnification: egui::TextureFilter::Nearest,
                minification: egui::TextureFilter::Linear,
                ..Default::default()
            },
        ));
        Ok(())
    }

    fn resize(&mut self, width: u32, height: u32) {
        if let (Some(config), Some(surface), Some(device)) = (
            self.config.as_mut(),
            self.surface.as_ref(),
            self.device.as_ref(),
        ) {
            config.width = width;
            config.height = height;
            surface.configure(device, config);
        }
    }

    /// 把事件先给 egui；返回 `true` 表示被消费（点在工具栏 / 输入框上）。
    fn forward_to_egui(&mut self, event: &WindowEvent) -> bool {
        let (Some(state), Some(window)) = (self.egui_state.as_mut(), self.window.as_ref()) else {
            return false;
        };
        let response = state.on_window_event(window.as_ref(), event);
        if response.repaint {
            window.request_redraw();
        }
        response.consumed
    }

    fn selection_local(&self) -> Option<PhysicalRect> {
        self.selection
    }

    /// 方向键微调整块选区（Shift 步长 10，与 §5.6 一致）。
    fn move_selection(&mut self, dx: i32, dy: i32) {
        if let Some(rect) = self.selection {
            self.selection = Some(clamp_rect(rect.offset(dx, dy), self.size));
        }
    }

    /// 选中光标所在显示器的整块区域（CAP-06）。显示器信息缺失时退化为整个冻结帧。
    fn select_monitor(&mut self) {
        let screen_point = PhysicalPoint::new(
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

    fn selection_screen(&self) -> Option<PhysicalRect> {
        let local = self.selection_local()?;
        Some(PhysicalRect::new(
            local.x + self.frame.origin_x,
            local.y + self.frame.origin_y,
            local.width,
            local.height,
        ))
    }

    fn request_redraw(&self) {
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn finish(&mut self, event_loop: &ActiveEventLoop, outcome: Outcome) {
        self.outcome = Some(outcome);
        event_loop.exit();
    }

    // ── 渲染 ─────────────────────────────────────────────────────────────

    fn render(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let raw_input = match self.egui_state.as_mut() {
            Some(state) => state.take_egui_input(window.as_ref()),
            None => return,
        };
        // 先跑 egui：paint 需要 &mut self，不能同时持有 device/renderer 的借用。
        let ctx = self.egui.clone();
        let output = ctx.run(raw_input, |ctx| self.paint(ctx));

        if let Some(state) = self.egui_state.as_mut() {
            state.handle_platform_output(window.as_ref(), output.platform_output);
        }

        let (Some(surface), Some(device), Some(queue), Some(renderer)) = (
            self.surface.as_ref(),
            self.device.as_ref(),
            self.queue.as_ref(),
            self.renderer.as_mut(),
        ) else {
            return;
        };

        let pixels_per_point = output.pixels_per_point;
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.frame.width, self.frame.height],
            pixels_per_point,
        };
        for (id, delta) in &output.textures_delta.set {
            renderer.update_texture(device, queue, *id, delta);
        }
        let paint_jobs = ctx.tessellate(output.shapes, pixels_per_point);

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("pinframe-overlay"),
        });
        renderer.update_buffers(device, queue, &mut encoder, &paint_jobs, &screen);

        let frame = match surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                if let Some(config) = self.config.as_ref() {
                    surface.configure(device, config);
                }
                return;
            }
            Err(err) => {
                tracing::debug!(%err, "覆盖层取 surface 纹理失败");
                return;
            }
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("pinframe-overlay"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                })
                .forget_lifetime();
            renderer.render(&mut pass, &paint_jobs, &screen);
        }
        queue.submit(Some(encoder.finish()));
        frame.present();

        if !self.first_frame_logged {
            self.first_frame_logged = true;
            tracing::debug!(
                elapsed_ms = self.opened.elapsed().as_millis() as u64,
                pixels_per_point,
                "覆盖层首帧上屏"
            );
        }
    }

    /// egui 绘制：图像 → 压暗 → 选区 → 准星 → 放大镜 → 标签 → 工具栏。
    fn paint(&mut self, ctx: &egui::Context) {
        let ppp = ctx.pixels_per_point();
        let to_pt = |value: f32| value / ppp;
        let frame_w = self.frame.width as f32 / ppp;
        let frame_h = self.frame.height as f32 / ppp;
        let screen = Rect::from_min_size(pos2(0.0, 0.0), vec2(frame_w, frame_h));

        let selection = self.autoselect.or(self.selection);
        let selection_pt = selection.map(|rect| {
            Rect::from_min_size(
                pos2(to_pt(rect.x as f32), to_pt(rect.y as f32)),
                vec2(to_pt(rect.width as f32), to_pt(rect.height as f32)),
            )
        });

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| {
                let painter = ui.painter().clone();
                if let Some(texture) = self.texture.as_ref() {
                    painter.image(
                        texture.id(),
                        screen,
                        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                }

                let dim = Color32::from_rgba_premultiplied(0, 0, 0, DIM_ALPHA);
                match selection_pt {
                    Some(sel) => {
                        let sel = sel.intersect(screen);
                        for rect in [
                            Rect::from_min_max(screen.min, pos2(screen.max.x, sel.min.y)),
                            Rect::from_min_max(pos2(screen.min.x, sel.max.y), screen.max),
                            Rect::from_min_max(
                                pos2(screen.min.x, sel.min.y),
                                pos2(sel.min.x, sel.max.y),
                            ),
                            Rect::from_min_max(
                                pos2(sel.max.x, sel.min.y),
                                pos2(screen.max.x, sel.max.y),
                            ),
                        ] {
                            if rect.width() > 0.0 && rect.height() > 0.0 {
                                painter.rect_filled(rect, 0.0, dim);
                            }
                        }
                        draw_selection(&painter, sel, to_pt(BORDER as f32), ppp);
                    }
                    None => {
                        painter.rect_filled(screen, 0.0, dim);
                    }
                }

                self.paint_crosshair(&painter, ppp);
                self.paint_magnifier(&painter, ppp);
                if let Some(local) = selection {
                    self.paint_size_label(&painter, local, ppp);
                }
                self.paint_cursor_label(&painter, ppp);
            });

        self.paint_toolbar(ctx, selection, ppp);
    }

    fn paint_crosshair(&self, painter: &egui::Painter, ppp: f32) {
        let (x, y) = self.cursor;
        if x < 0 || y < 0 || x >= self.frame.width as i32 || y >= self.frame.height as i32 {
            return;
        }
        let thickness = (1.0 / ppp).max(0.5);
        let px = (x as f32 + 0.5) / ppp;
        let py = (y as f32 + 0.5) / ppp;
        let width = self.frame.width as f32 / ppp;
        let height = self.frame.height as f32 / ppp;
        painter.rect_filled(
            Rect::from_min_size(pos2(px - thickness / 2.0, 0.0), vec2(thickness, height)),
            0.0,
            CROSSHAIR_COLOR,
        );
        painter.rect_filled(
            Rect::from_min_size(pos2(0.0, py - thickness / 2.0), vec2(width, thickness)),
            0.0,
            CROSSHAIR_COLOR,
        );
    }

    fn paint_magnifier(&self, painter: &egui::Painter, ppp: f32) {
        let Some(box_rect) = magnifier_box(
            self.cursor,
            (self.frame.width as i32, self.frame.height as i32),
        ) else {
            return;
        };
        let Some(texture) = self.texture.as_ref() else {
            return;
        };

        let left = (self.cursor.0 - MAG_HALF).max(0) as f32;
        let top = (self.cursor.1 - MAG_HALF).max(0) as f32;
        let right = (self.cursor.0 + MAG_HALF + 1).min(self.frame.width as i32) as f32;
        let bottom = (self.cursor.1 + MAG_HALF + 1).min(self.frame.height as i32) as f32;
        let uv = Rect::from_min_max(
            pos2(
                left / self.frame.width as f32,
                top / self.frame.height as f32,
            ),
            pos2(
                right / self.frame.width as f32,
                bottom / self.frame.height as f32,
            ),
        );
        let rect = Rect::from_min_size(
            pos2(box_rect.x as f32 / ppp, box_rect.y as f32 / ppp),
            vec2(box_rect.width as f32 / ppp, box_rect.height as f32 / ppp),
        );
        painter.image(texture.id(), rect, uv, Color32::WHITE);

        let border = (1.0 / ppp).max(0.5);
        painter.rect_stroke(
            rect,
            0.0,
            egui::Stroke::new(border, BORDER_COLOR),
            egui::StrokeKind::Inside,
        );
        // 中心那一格用强调色，方便对准像素。
        let cell = (MAG_SCALE as f32 / ppp).max(1.0);
        let step = MAG_SCALE as f32 / ppp;
        let center = pos2(
            rect.min.x + MAG_HALF as f32 * step,
            rect.min.y + MAG_HALF as f32 * step,
        );
        painter.rect_stroke(
            Rect::from_min_size(center, vec2(cell, cell)),
            0.0,
            egui::Stroke::new(border.max(1.0), ACCENT),
            egui::StrokeKind::Inside,
        );
    }

    fn paint_size_label(&self, painter: &egui::Painter, local: PhysicalRect, ppp: f32) {
        let text = format!("{} × {}", local.width, local.height);
        let font = FontId::proportional(LABEL_FONT_SIZE);
        let galley = painter.layout_no_wrap(text, font, Color32::WHITE);
        let size = galley.size();
        let anchor = label_position(
            local,
            (self.frame.width as i32, self.frame.height as i32),
            (size.x * ppp) as i32,
            (size.y * ppp) as i32,
        );
        let rect = Rect::from_min_size(pos2(anchor.0 as f32 / ppp, anchor.1 as f32 / ppp), size);
        painter.rect_filled(rect.expand(4.0), 4.0, LABEL_BG);
        painter.galley(rect.min, galley, Color32::WHITE);
    }

    fn paint_cursor_label(&self, painter: &egui::Painter, ppp: f32) {
        let (x, y) = self.cursor;
        let Some(color) = self.frame.pixel_at(x, y) else {
            return;
        };
        let text = format!(
            "#{:02X}{:02X}{:02X}  {}, {}",
            color.r(),
            color.g(),
            color.b(),
            self.frame.origin_x + x,
            self.frame.origin_y + y
        );
        let font = FontId::monospace(LABEL_FONT_SIZE);
        let galley = painter.layout_no_wrap(text, font, Color32::WHITE);
        let size = galley.size();

        // 默认放光标右下；右下放不下就翻到左上，保证不出屏（§9.2 的翻转规则）。
        let frame_w = self.frame.width as f32 / ppp;
        let frame_h = self.frame.height as f32 / ppp;
        let mut pos = pos2(
            (x as f32 + MAG_MARGIN as f32) / ppp,
            (y as f32 + MAG_MARGIN as f32) / ppp,
        );
        if pos.x + size.x > frame_w {
            pos.x = (x as f32 - MAG_MARGIN as f32) / ppp - size.x;
        }
        if pos.y + size.y > frame_h {
            pos.y = (y as f32 - MAG_MARGIN as f32) / ppp - size.y;
        }
        pos.x = pos.x.clamp(0.0, (frame_w - size.x).max(0.0));
        pos.y = pos.y.clamp(0.0, (frame_h - size.y).max(0.0));

        let rect = Rect::from_min_size(pos, size);
        painter.rect_filled(rect.expand(4.0), 4.0, LABEL_BG);
        painter.galley(rect.min, galley, Color32::WHITE);
    }

    fn paint_toolbar(&mut self, ctx: &egui::Context, selection: Option<PhysicalRect>, ppp: f32) {
        let Some(sel) = selection else {
            return;
        };

        let size_physical = (
            (TOOLBAR_ESTIMATE.0 * ppp) as i32,
            (TOOLBAR_ESTIMATE.1 * ppp) as i32,
        );
        let anchor = toolbar_position(
            sel,
            (self.frame.width as i32, self.frame.height as i32),
            size_physical,
            (TOOLBAR_MARGIN as f32 * ppp) as i32,
        );
        let pos = pos2(anchor.0 as f32 / ppp, anchor.1 as f32 / ppp);
        let screen_rect = PhysicalRect::new(
            sel.x + self.frame.origin_x,
            sel.y + self.frame.origin_y,
            sel.width,
            sel.height,
        );

        let zh = self.options.font.is_some();
        let mut action: Option<Outcome> = None;
        egui::Area::new(egui::Id::new("pinframe-toolbar"))
            .fixed_pos(pos)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .inner_margin(egui::Margin::symmetric(6, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .button(if zh { "复制" } else { "Copy" })
                                .on_hover_text(if zh {
                                    "复制到剪贴板（Enter / Ctrl+C）"
                                } else {
                                    "Copy (Enter / Ctrl+C)"
                                })
                                .clicked()
                            {
                                action = Some(Outcome::Selected(screen_rect));
                            }
                            if ui
                                .button(if zh { "保存" } else { "Save" })
                                .on_hover_text(if zh {
                                    "另存为 PNG/JPG（Ctrl+S）"
                                } else {
                                    "Save as PNG/JPG (Ctrl+S)"
                                })
                                .clicked()
                            {
                                action = Some(Outcome::Save(screen_rect));
                            }
                            if ui
                                .button(if zh { "取消" } else { "Cancel" })
                                .on_hover_text(if zh {
                                    "取消（Esc）"
                                } else {
                                    "Cancel (Esc)"
                                })
                                .clicked()
                            {
                                action = Some(Outcome::Cancelled);
                            }
                        });
                    });
            });

        if let Some(action) = action {
            self.outcome = Some(action);
            if let Some(window) = self.window.as_ref() {
                window.set_visible(false);
                window.request_redraw();
            }
        }
    }
}

/// 选区边框 + 四个角点（角点用强调色，方便看清新选区的边界）。
fn draw_selection(painter: &egui::Painter, rect: Rect, border: f32, ppp: f32) {
    let border = border.max(1.0);
    painter.rect_stroke(
        rect,
        0.0,
        egui::Stroke::new(border, BORDER_COLOR),
        egui::StrokeKind::Inside,
    );
    let corner = (4.0 / ppp).max(2.0);
    for corner_rect in [
        Rect::from_min_size(rect.min, vec2(corner, corner)),
        Rect::from_min_size(pos2(rect.max.x - corner, rect.min.y), vec2(corner, corner)),
        Rect::from_min_size(pos2(rect.min.x, rect.max.y - corner), vec2(corner, corner)),
        Rect::from_min_size(
            pos2(rect.max.x - corner, rect.max.y - corner),
            vec2(corner, corner),
        ),
    ] {
        painter.rect_filled(corner_rect, 0.0, ACCENT);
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

fn clamp(value: i64, limit: u32) -> i32 {
    value.clamp(0, i64::from(limit.saturating_sub(1))) as i32
}

fn rect_from_drag(
    anchor: (i32, i32),
    current: (i32, i32),
    size: (NonZeroU32, NonZeroU32),
) -> PhysicalRect {
    let left = anchor.0.min(current.0);
    let top = anchor.1.min(current.1);
    let right = anchor.0.max(current.0);
    let bottom = anchor.1.max(current.1);
    let left = left.clamp(0, size.0.get() as i32 - 1);
    let top = top.clamp(0, size.1.get() as i32 - 1);
    let right = right.clamp(0, size.0.get() as i32 - 1);
    let bottom = bottom.clamp(0, size.1.get() as i32 - 1);
    let width = (right - left + 1).max(0) as u32;
    let height = (bottom - top + 1).max(0) as u32;
    PhysicalRect::new(left, top, width, height)
}

/// 解析 `x,y,w,h` 形式的自动选区（屏幕坐标），并裁到冻结帧内。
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
    let rect = PhysicalRect::new(
        i32::try_from(*x).ok()?,
        i32::try_from(*y).ok()?,
        u32::try_from(*w).ok()?,
        u32::try_from(*h).ok()?,
    );
    bounds.intersection(rect)
}

/// 命中光标所在的显示器矩形。
fn monitor_containing(monitors: &[PhysicalRect], point: PhysicalPoint) -> Option<PhysicalRect> {
    monitors.iter().copied().find(|rect| rect.contains(point))
}

/// 工具栏位置（物理像素）：默认在选区下方外侧 8px，放不下翻到上方，再放不下贴选区内底边。
///
/// 纯函数，与 §9.2 的定位规则一一对应，便于单测。
fn toolbar_position(
    selection: PhysicalRect,
    frame: (i32, i32),
    size: (i32, i32),
    margin: i32,
) -> (i32, i32) {
    let below = selection.y + selection.height as i32 + margin;
    let above = selection.y - margin - size.1;
    let y = if below + size.1 <= frame.1 {
        below
    } else if above >= 0 {
        above
    } else {
        (selection.y + selection.height as i32 - margin - size.1).max(0)
    };
    let x = (selection.x + selection.width as i32 - size.0).max(0);
    (
        x.min((frame.0 - size.0).max(0)),
        y.min((frame.1 - size.1).max(0)),
    )
}

/// 尺寸标签位置：默认贴选区左上角上方，放不下就放进选区内部顶边。
fn label_position(
    selection: PhysicalRect,
    frame: (i32, i32),
    width: i32,
    height: i32,
) -> (i32, i32) {
    let above = selection.y - height - 4;
    let y = if above >= 2 { above } else { selection.y + 4 };
    let x = selection.x;
    (
        x.min((frame.0 - width).max(0)),
        y.min((frame.1 - height).max(0)),
    )
}

/// 放大镜盒子（物理像素）：光标右下 16px 起，贴边时翻到另一侧并夹回帧内。
fn magnifier_box(cursor: (i32, i32), frame: (i32, i32)) -> Option<PhysicalRect> {
    if cursor.0 < 0 || cursor.1 < 0 || cursor.0 >= frame.0 || cursor.1 >= frame.1 {
        return None;
    }
    if frame.0 <= MAG_SPAN || frame.1 <= MAG_SPAN {
        return None;
    }
    let mut left = cursor.0 + MAG_MARGIN;
    let mut top = cursor.1 + MAG_MARGIN;
    if left + MAG_SPAN > frame.0 {
        left = cursor.0 - MAG_MARGIN - MAG_SPAN;
    }
    if top + MAG_SPAN > frame.1 {
        top = cursor.1 - MAG_MARGIN - MAG_SPAN;
    }
    left = left.clamp(0, frame.0 - MAG_SPAN);
    top = top.clamp(0, frame.1 - MAG_SPAN);
    Some(PhysicalRect::new(
        left,
        top,
        MAG_SPAN as u32,
        MAG_SPAN as u32,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn pixel_at_reads_rgba_without_swapping() {
        let rgba: Vec<u8> = vec![
            255, 0, 0, 255, // (0,0) 红
            0, 255, 0, 255, // (1,0) 绿
            0, 0, 255, 255, // (0,1) 蓝
            255, 255, 255, 255, // (1,1) 白
        ];
        let frame = FrozenFrame::new(2, 2, 0, 0, Arc::from(rgba.into_boxed_slice()));
        assert_eq!(frame.pixel_at(0, 0), Some(Color32::from_rgb(255, 0, 0)));
        assert_eq!(frame.pixel_at(1, 1), Some(Color32::WHITE));
        assert_eq!(frame.pixel_at(2, 0), None, "越界返回 None");
        assert_eq!(frame.pixel_at(-1, 0), None);
    }

    #[test]
    fn toolbar_flips_below_above_inside_and_stays_in_frame() {
        let frame = (1000, 600);
        // 选区在上半屏：工具栏在下方。
        assert_eq!(
            toolbar_position(PhysicalRect::new(100, 100, 200, 100), frame, (210, 36), 8),
            (90, 208)
        );
        // 选区贴底：翻到上方。
        assert_eq!(
            toolbar_position(PhysicalRect::new(100, 500, 200, 90), frame, (210, 36), 8),
            (90, 456)
        );
        // 上下都放不下（选区几乎占满高度）：贴选区内底边。
        assert_eq!(
            toolbar_position(PhysicalRect::new(0, 5, 200, 595), frame, (210, 36), 8),
            (0, 556)
        );
        // 靠右：toolbar 右边缘对齐选区右边缘，仍落在帧内。
        assert_eq!(
            toolbar_position(PhysicalRect::new(950, 10, 20, 20), frame, (210, 36), 8),
            (760, 38)
        );
    }

    #[test]
    fn size_label_flips_inside_when_no_room_above() {
        assert_eq!(
            label_position(PhysicalRect::new(100, 100, 50, 50), (1000, 600), 80, 20),
            (100, 76)
        );
        assert_eq!(
            label_position(PhysicalRect::new(100, 5, 50, 50), (1000, 600), 80, 20),
            (100, 9)
        );
        assert_eq!(
            label_position(PhysicalRect::new(950, 100, 50, 50), (1000, 600), 80, 20),
            (920, 76),
            "靠右时钳制，不超出屏幕"
        );
    }

    #[test]
    fn magnifier_flips_near_edges() {
        // 中心：盒子在光标右下 16px。
        assert_eq!(
            magnifier_box((50, 50), (200, 200)),
            Some(PhysicalRect::new(66, 66, 120, 120))
        );
        // 右下角：翻到左上，且不越界。
        assert_eq!(
            magnifier_box((195, 195), (200, 200)),
            Some(PhysicalRect::new(59, 59, 120, 120))
        );
        // 帧比放大镜还小：不画。
        assert_eq!(magnifier_box((10, 10), (100, 100)), None);
    }

    #[test]
    fn monitor_containing_picks_the_right_screen() {
        let monitors = [
            PhysicalRect::new(0, 0, 1920, 1080),
            PhysicalRect::new(-1920, 0, 1920, 1080),
        ];
        assert_eq!(
            monitor_containing(&monitors, PhysicalPoint::new(-100, 50)),
            Some(PhysicalRect::new(-1920, 0, 1920, 1080)),
            "副屏在左，负坐标也要命中"
        );
        assert_eq!(
            monitor_containing(&monitors, PhysicalPoint::new(10, 10)),
            Some(PhysicalRect::new(0, 0, 1920, 1080))
        );
        assert_eq!(
            monitor_containing(&monitors, PhysicalPoint::new(5000, 0)),
            None
        );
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
}
