//! M4 贴图窗口（§5.4 / §9.4）。
//!
//! 每张贴图 = 一个 winit 窗口 + 一个 wgpu surface，共享覆盖层预热好的 Device/Queue。
//! 透明度走 shader/顶点色乘 alpha，不调用 `SetLayeredWindowAttributes`；
//! 穿透、置顶、cloaking 全部通过 `PinWindowHost` 回调到平台层，UI 不碰原生句柄。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use egui::{Color32, FontId, Rect, TextureOptions, pos2, vec2};
use pinframe_core::geom::{PhysicalPoint, PhysicalRect};
use pinframe_platform::RawImage;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Window, WindowId, WindowLevel};

use crate::overlay;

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
    /// 窗口已销毁：释放预算、从 app 的贴图表里移除。
    fn detached(&self, _key: u64) {}
}

#[derive(Clone, Default)]
pub struct PinOptions {
    pub font: Option<Arc<[u8]>>,
    /// 0 或 >1 时按 1.0 处理。
    pub opacity: f32,
    pub shadow: bool,
    pub host: Option<Arc<dyn PinWindowHost>>,
    /// 悬停工具条的复制/保存动作，由 app 提供（UI 不碰剪贴板与文件系统）。
    pub copy: Option<ImageSink>,
    pub save: Option<ImageSink>,
}

#[derive(Debug, Clone)]
pub struct PinImage {
    pub image: RawImage,
    /// ScreenSpace 物理坐标；空则放在虚拟桌面左上附近。
    pub position: Option<PhysicalPoint>,
}

impl From<RawImage> for PinImage {
    fn from(image: RawImage) -> Self {
        Self {
            image,
            position: None,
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
    next_key: u64,
    /// 覆盖层刚关闭时，Windows 可能把同一个 Esc 再投给新获得焦点的贴图窗口；
    /// 在这段时间内忽略 Esc，避免「取消截图顺手关掉一张贴图」。
    esc_blocked_until: Instant,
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
            next_key: 1,
            esc_blocked_until: Instant::now(),
        }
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
            let scale = 1.0_f32;
            let width = (item.image.width as f32 * scale).round() as u32;
            let height = (item.image.height as f32 * scale).round() as u32;
            let requested = item
                .position
                .unwrap_or(PhysicalPoint::new(desktop.x + 80, desktop.y + 80));
            let x = requested.x.clamp(desktop.x, desktop.right() - width as i32);
            let y = requested
                .y
                .clamp(desktop.y, desktop.bottom() - height as i32);
            let attributes = Window::default_attributes()
                .with_title("Pinframe")
                .with_decorations(false)
                .with_resizable(false)
                .with_transparent(true)
                .with_window_level(WindowLevel::AlwaysOnTop)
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
                        host.set_always_on_top(key, true);
                        // 贴图默认不进任务栏/Alt-Tab（PIN-03），样式位由平台层写。
                    }
                    Err(err) => tracing::debug!(%err, "贴图窗口句柄绑定失败"),
                }
            }
            let pin = match Pin::new(
                key,
                window.clone(),
                item.image,
                PhysicalRect::new(x, y, width, height),
                scale,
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
            pin.apply_opacity();
            window.request_redraw();
            let id = window.id();
            self.by_window.insert(id, self.pins.len());
            self.keys.insert(id, key);
            self.pins.push(pin);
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
            WindowEvent::Resized(size) if size.width > 0 && size.height > 0 => {
                self.pins[index].resize(size.width, size.height);
            }
            WindowEvent::RedrawRequested => {
                self.pins[index].render();
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.focused = Some(window_id);
                let pin = &mut self.pins[index];
                pin.cursor = (position.x as i32, position.y as i32);
                pin.hover = true;
                if let Some(grab) = pin.drag {
                    let dx = pin.cursor.0 - grab.0;
                    let dy = pin.cursor.1 - grab.1;
                    let moved = pin.rect.offset(dx, dy);
                    pin.window
                        .set_outer_position(PhysicalPosition::new(moved.x, moved.y));
                    pin.rect = moved;
                    pin.drag = Some(pin.cursor);
                }
                pin.window.request_redraw();
            }
            WindowEvent::CursorLeft { .. } => {
                self.pins[index].hover = false;
                self.pins[index].window.request_redraw();
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.pins[index].modifiers = modifiers.state();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if consumed {
                    return false;
                }
                self.focused = Some(window_id);
                let mut should_remove = false;
                let pin = &mut self.pins[index];
                match (button, state) {
                    (MouseButton::Left, ElementState::Pressed) => {
                        let now = Instant::now();
                        let double = pin
                            .last_click
                            .is_some_and(|when| now.duration_since(when).as_millis() < 400);
                        pin.last_click = Some(now);
                        if double {
                            pin.click_through = !pin.click_through;
                            if let Some(host) = self.options.host.as_ref() {
                                host.set_click_through(pin.key, pin.click_through);
                            }
                            pin.window.set_cursor(if pin.click_through {
                                CursorIcon::Default
                            } else {
                                CursorIcon::Grab
                            });
                        } else if !pin.click_through {
                            pin.drag = Some(pin.cursor);
                            pin.window.set_cursor(CursorIcon::Grabbing);
                        }
                    }
                    (MouseButton::Left, ElementState::Released) => {
                        pin.drag = None;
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
                if pin.modifiers.control_key() {
                    pin.opacity = (pin.opacity + steps * 0.05).clamp(0.1, 1.0);
                    pin.apply_opacity();
                } else if pin.modifiers.alt_key() {
                    pin.shadow = steps > 0.0;
                } else {
                    let old = pin.scale;
                    pin.scale = (pin.scale * 1.1_f32.powf(steps)).clamp(0.1, 8.0);
                    if (pin.scale - old).abs() > f32::EPSILON {
                        pin.zoom_at = Some(Instant::now());
                        pin.resize_around_cursor(old);
                    }
                }
                pin.window.request_redraw();
            }
            WindowEvent::KeyboardInput { event, .. } if event.state.is_pressed() => {
                let shift = self.pins[index].modifiers.shift_key();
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
                        "+" | "=" => self.pins[index].scale_by(1.1),
                        "-" | "_" => self.pins[index].scale_by(1.0 / 1.1),
                        "[" => {
                            let pin = &mut self.pins[index];
                            pin.opacity = (pin.opacity - 0.05).clamp(0.1, 1.0);
                            pin.apply_opacity();
                        }
                        "]" => {
                            let pin = &mut self.pins[index];
                            pin.opacity = (pin.opacity + 0.05).clamp(0.1, 1.0);
                            pin.apply_opacity();
                        }
                        _ => {}
                    },
                    _ => {}
                }
                if let Some(pin) = self.pins.get_mut(index) {
                    pin.window.request_redraw();
                }
            }
            _ => {}
        }
        self.pins.is_empty()
    }

    pub(crate) fn tick(&mut self) {
        let wants_redraw = self.pins.iter().any(|pin| pin.egui.has_requested_repaint());
        if wants_redraw {
            for pin in &self.pins {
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
    scale: f32,
    opacity: f32,
    shadow: bool,
    click_through: bool,
    hover: bool,
    cursor: (i32, i32),
    drag: Option<(i32, i32)>,
    last_click: Option<Instant>,
    zoom_at: Option<Instant>,
    modifiers: ModifiersState,
    egui: egui::Context,
    egui_state: egui_winit::State,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    device: wgpu::Device,
    queue: wgpu::Queue,
    renderer: egui_wgpu::Renderer,
    texture: egui::TextureHandle,
    host: Option<Arc<dyn PinWindowHost>>,
    copy: Option<ImageSink>,
    save: Option<ImageSink>,
    font: Option<Arc<[u8]>>,
}

impl Pin {
    fn new(
        key: u64,
        window: Arc<Window>,
        image: RawImage,
        rect: PhysicalRect,
        scale: f32,
        options: &PinOptions,
    ) -> Result<Self> {
        let (instance, adapter, device, queue) = gpu_for(&window)?;
        let surface = instance
            .create_surface(window.clone())
            .context("创建贴图 surface 失败")?;
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|format| format.is_srgb())
            .unwrap_or(*caps.formats.first().context("surface 无可用格式")?);
        let alpha_mode = caps
            .alpha_modes
            .iter()
            .copied()
            .find(|mode| *mode == wgpu::CompositeAlphaMode::PreMultiplied)
            .unwrap_or(caps.alpha_modes[0]);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: rect.width,
            height: rect.height,
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode,
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &config);

        let egui = egui::Context::default();
        if let Some(font) = options.font.as_ref() {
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
            "pinframe-pin",
            pixels,
            TextureOptions {
                magnification: if scale > 1.0 {
                    egui::TextureFilter::Nearest
                } else {
                    egui::TextureFilter::Linear
                },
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
            scale,
            opacity: options.opacity,
            shadow: options.shadow,
            click_through: false,
            hover: false,
            cursor: (0, 0),
            drag: None,
            last_click: None,
            zoom_at: None,
            modifiers: ModifiersState::empty(),
            egui,
            egui_state,
            surface,
            config,
            device,
            queue,
            renderer,
            texture,
            host: options.host.clone(),
            copy: options.copy.clone(),
            save: options.save.clone(),
            font: options.font.clone(),
        })
    }

    fn apply_opacity(&self) {
        let _ = self.opacity;
    }

    fn resize_around_cursor(&mut self, old_scale: f32) {
        let ratio = self.scale / old_scale;
        let screen_x = self.rect.x + self.cursor.0;
        let screen_y = self.rect.y + self.cursor.1;
        let width = (self.image.width as f32 * self.scale).round().max(1.0) as u32;
        let height = (self.image.height as f32 * self.scale).round().max(1.0) as u32;
        let x = screen_x - ((screen_x - self.rect.x) as f32 * ratio).round() as i32;
        let y = screen_y - ((screen_y - self.rect.y) as f32 * ratio).round() as i32;
        self.window.set_outer_position(PhysicalPosition::new(x, y));
        let _ = self
            .window
            .request_inner_size(PhysicalSize::new(width, height));
        self.rect = PhysicalRect::new(x, y, width, height);
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
        self.zoom_at = Some(Instant::now());
    }

    fn scale_by(&mut self, factor: f32) {
        let old = self.scale;
        self.scale = (self.scale * factor).clamp(0.1, 8.0);
        self.resize_around_cursor(old);
    }

    fn resize(&mut self, width: u32, height: u32) {
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    fn forward_to_egui(&mut self, event: &WindowEvent) -> bool {
        let response = self.egui_state.on_window_event(self.window.as_ref(), event);
        if response.repaint {
            self.window.request_redraw();
        }
        response.consumed
    }

    fn render(&mut self) {
        let raw_input = self.egui_state.take_egui_input(self.window.as_ref());
        let ctx = self.egui.clone();
        let output = ctx.run(raw_input, |ctx| self.paint(ctx));
        self.egui_state
            .handle_platform_output(self.window.as_ref(), output.platform_output);
        let pixels_per_point = output.pixels_per_point;
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.rect.width, self.rect.height],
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
                label: Some("pinframe-pin"),
            });
        self.renderer
            .update_buffers(&self.device, &self.queue, &mut encoder, &jobs, &screen);
        let Ok(frame) = self.surface.get_current_texture() else {
            return;
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("pinframe-pin"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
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
        self.queue.submit(Some(encoder.finish()));
        frame.present();
    }

    fn paint(&mut self, ctx: &egui::Context) {
        let ppp = ctx.pixels_per_point();
        let width = self.rect.width as f32 / ppp;
        let height = self.rect.height as f32 / ppp;
        let screen = Rect::from_min_size(pos2(0.0, 0.0), vec2(width, height));
        let opacity = self.opacity.clamp(0.1, 1.0);
        let zh = self.font.is_some();
        let mut copy = false;
        let mut save = false;
        let mut close = false;
        let mut toggle_through = false;
        let mut delta_opacity = 0.0_f32;

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| {
                let painter = ui.painter().clone();
                if self.shadow {
                    painter.rect_filled(
                        screen.expand(3.0),
                        4.0,
                        Color32::from_rgba_premultiplied(0, 0, 0, (70.0 * opacity) as u8),
                    );
                }
                painter.image(
                    self.texture.id(),
                    screen,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                    Color32::from_rgba_premultiplied(255, 255, 255, (255.0 * opacity) as u8),
                );
                painter.rect_stroke(
                    screen,
                    0.0,
                    egui::Stroke::new(
                        1.0_f32,
                        Color32::from_rgba_premultiplied(255, 255, 255, 180),
                    ),
                    egui::StrokeKind::Inside,
                );
                if self
                    .zoom_at
                    .is_some_and(|at| at.elapsed().as_millis() < 800)
                {
                    let text = format!("{}%", (self.scale * 100.0).round() as u32);
                    let galley =
                        painter.layout_no_wrap(text, FontId::proportional(14.0), Color32::WHITE);
                    let size = galley.size();
                    let origin = pos2((width - size.x) / 2.0, 4.0);
                    painter.rect_filled(
                        Rect::from_min_size(origin, size).expand(4.0),
                        4.0,
                        Color32::from_rgba_premultiplied(0, 0, 0, 180),
                    );
                    painter.galley(origin, galley, Color32::WHITE);
                }
            });

        if self.hover && !self.click_through {
            egui::Area::new(egui::Id::new(("pin-toolbar", self.key)))
                .fixed_pos(pos2(6.0, (height - 30.0).max(0.0)))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style())
                        .inner_margin(egui::Margin::symmetric(4, 2))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if ui.button(if zh { "复制" } else { "Copy" }).clicked() {
                                    copy = true;
                                }
                                if ui.button(if zh { "保存" } else { "Save" }).clicked() {
                                    save = true;
                                }
                                if ui.button(if zh { "穿透" } else { "Through" }).clicked() {
                                    toggle_through = true;
                                }
                                if ui.button("-").clicked() {
                                    delta_opacity -= 0.05;
                                }
                                if ui.button("+").clicked() {
                                    delta_opacity += 0.05;
                                }
                                if ui.button(if zh { "关闭" } else { "Close" }).clicked() {
                                    close = true;
                                }
                            });
                        });
                });
        }

        if delta_opacity != 0.0 {
            let next = (self.opacity + delta_opacity).clamp(0.1, 1.0);
            self.opacity = next;
            self.zoom_at = Some(Instant::now());
        }
        if copy && let Some(callback) = self.copy.as_ref() {
            callback(&self.image);
        }
        if save && let Some(callback) = self.save.as_ref() {
            callback(&self.image);
        }
        if toggle_through {
            self.click_through = !self.click_through;
            if let Some(host) = self.host.as_ref() {
                host.set_click_through(self.key, self.click_through);
            }
        }
        if close {
            self.window.set_visible(false);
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
            label: Some("pinframe-pin"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            memory_hints: wgpu::MemoryHints::default(),
        },
        None,
    ))
    .context("创建贴图 GPU 设备失败")?;
    Ok((instance, adapter, device, queue))
}

fn desktop_bounds(event_loop: &ActiveEventLoop) -> PhysicalRect {
    let mut bounds = PhysicalRect::new(0, 0, 1920, 1080);
    for monitor in event_loop.available_monitors() {
        let position = monitor.position();
        let size = monitor.size();
        let rect = PhysicalRect::new(position.x, position.y, size.width, size.height);
        bounds = if bounds == PhysicalRect::new(0, 0, 1920, 1080) {
            rect
        } else {
            bounds.union(rect)
        };
    }
    bounds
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
}
