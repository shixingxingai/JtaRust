//! 长截图的进度 HUD 与预览窗口。
//!
//! 采集循环在 `jta-rust-app` 的后台线程里跑；这里只做两件事：
//!
//! 1. 采集期间显示一个置顶小窗，汇报帧数/长度，并提供「完成」「取消」；
//! 2. 采集结束后切换成预览窗口，显示缩放后的长图，并提供保存/复制/贴图/分享。
//!
//! 采集窗口始终尝试放在选区之外，并通过平台钩子加入「不参与抓屏」，
//! 避免 HUD 自己被拼进长图。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use egui::Color32;
use jta_rust_core::geom::PhysicalRect;
use jta_rust_core::i18n::{Key as I18nKey, tr};
use jta_rust_platform::RawImage;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Window, WindowLevel};

use crate::pin::gpu_for;

/// 预览窗口里用户可点的动作。真正的保存/复制由 app 线程执行，
/// UI 只把动作放进共享队列，避免在渲染线程里弹文件对话框。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LongCaptureAction {
    Save,
    Copy,
    Pin,
    Share,
}

/// 长截图当前阶段。
#[derive(Debug)]
pub enum LongCapturePhase {
    Capturing,
    Preview {
        /// 已缩放到显示器友好的预览图（不是最终成品）。
        preview: RawImage,
        /// 成品真实尺寸，用于界面文案。
        source_width: u32,
        source_height: u32,
    },
    Failed(String),
}

impl LongCapturePhase {
    fn kind(&self) -> WindowKind {
        match self {
            Self::Capturing => WindowKind::Capturing,
            Self::Preview { .. } => WindowKind::Preview,
            Self::Failed(_) => WindowKind::Failed,
        }
    }
}

/// 采集线程与 UI 共享的状态。
#[derive(Debug)]
pub struct LongCaptureShared {
    pub phase: LongCapturePhase,
    pub frames: usize,
    pub length: u32,
    /// 最近一帧实际滚动的像素数，UI 可用来显示速度（当前只写日志/调试）。
    pub step: u32,
    pub truncated: bool,
    pub no_scroll: bool,
    /// 采集结束、正在拼接/生成预览缩略图。
    pub processing: bool,
    pub notice: Option<String>,
    pub busy: bool,
    pub cancel_requested: bool,
    pub finish_requested: bool,
    pub actions: Vec<LongCaptureAction>,
    pub closed: bool,
    /// 共享状态版本号；UI 轮询到变化时重绘一次。
    pub revision: u64,
}

impl Default for LongCaptureShared {
    fn default() -> Self {
        Self {
            phase: LongCapturePhase::Capturing,
            frames: 0,
            length: 0,
            step: 0,
            truncated: false,
            no_scroll: false,
            processing: false,
            notice: None,
            busy: false,
            cancel_requested: false,
            finish_requested: false,
            actions: Vec::new(),
            closed: false,
            revision: 0,
        }
    }
}

impl LongCaptureShared {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn request_cancel(&mut self) {
        self.cancel_requested = true;
    }

    pub fn request_finish(&mut self) {
        self.finish_requested = true;
    }

    pub fn push_action(&mut self, action: LongCaptureAction) {
        if !self.actions.contains(&action) {
            self.actions.push(action);
        }
    }

    pub fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// 用户点「贴图」：结束 busy 状态，但**绝不关闭预览窗**——预览窗由 Hub 在
    /// 新贴图首帧写入并 DWM flush 后统一关闭；若贴图创建失败预览仍完整保留。
    pub fn hold_for_pin_transition(&mut self) {
        self.busy = false;
        self.touch();
    }
}

pub type SharedLongCapture = Arc<Mutex<LongCaptureShared>>;

/// 平台窗口钩子：绑定句柄并设置「不参与抓屏」。
pub trait LongCaptureWindowHost: Send + Sync {
    /// `hud = true` 表示采集进度窗（置顶、跳过任务栏）；预览窗按普通窗口处理。
    fn attach(&self, handle: RawWindowHandle, hud: bool) -> std::result::Result<(), String>;
    /// 采集 HUD 必须对 WGC/GDI 隐形，否则会被拼进长图。
    fn set_capture_hidden(&self, on: bool);
}

pub struct LongCaptureJob {
    pub shared: SharedLongCapture,
    pub region: PhysicalRect,
    pub desktop: PhysicalRect,
    pub font: Option<&'static [u8]>,
    pub host: Option<Arc<dyn LongCaptureWindowHost>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowKind {
    Capturing,
    Preview,
    Failed,
}

const HUD_SIZE: (f32, f32) = (380.0, 168.0);
const PREVIEW_SIZE: (f32, f32) = (980.0, 760.0);
const FAILED_SIZE: (f32, f32) = (460.0, 200.0);

#[derive(Default)]
struct UiIntents {
    cancel: bool,
    finish: bool,
    action: Option<LongCaptureAction>,
    close: bool,
}

/// 渲染时用的一份只读快照。不在 egui 闭包里持锁，避免按钮回调再次加锁死锁。
struct UiSnapshot {
    kind: WindowKind,
    frames: usize,
    length: u32,
    truncated: bool,
    no_scroll: bool,
    processing: bool,
    notice: Option<String>,
    busy: bool,
    cancel_requested: bool,
    finish_requested: bool,
    source_width: u32,
    source_height: u32,
    error: String,
}

impl UiSnapshot {
    fn from_shared(shared: &LongCaptureShared) -> Self {
        let (source_width, source_height, error) = match &shared.phase {
            LongCapturePhase::Preview {
                source_width,
                source_height,
                ..
            } => (*source_width, *source_height, String::new()),
            LongCapturePhase::Failed(message) => (0, 0, message.clone()),
            LongCapturePhase::Capturing => (0, 0, String::new()),
        };
        Self {
            kind: shared.phase.kind(),
            frames: shared.frames,
            length: shared.length,
            truncated: shared.truncated,
            no_scroll: shared.no_scroll,
            processing: shared.processing,
            notice: shared.notice.clone(),
            busy: shared.busy,
            cancel_requested: shared.cancel_requested,
            finish_requested: shared.finish_requested,
            source_width,
            source_height,
            error,
        }
    }
}

pub(crate) struct LongCaptureApp {
    shared: SharedLongCapture,
    font: Option<&'static [u8]>,
    region: PhysicalRect,
    desktop: PhysicalRect,
    host: Option<Arc<dyn LongCaptureWindowHost>>,
    window: Option<Arc<Window>>,
    egui: egui::Context,
    egui_state: Option<egui_winit::State>,
    surface: Option<wgpu::Surface<'static>>,
    config: Option<wgpu::SurfaceConfiguration>,
    device: Option<wgpu::Device>,
    queue: Option<wgpu::Queue>,
    renderer: Option<egui_wgpu::Renderer>,
    surface_lost: u32,
    rebuild_pending: bool,
    painted: bool,
    pending_show: bool,
    kind: Option<WindowKind>,
    texture: Option<egui::TextureHandle>,
    /// 已上传纹理对应的成品尺寸，避免每帧重建。
    texture_source: Option<(u32, u32)>,
    modifiers: ModifiersState,
    last_revision: u64,
}

impl LongCaptureApp {
    pub(crate) fn new(job: LongCaptureJob) -> Self {
        Self {
            shared: job.shared,
            font: job.font,
            region: job.region,
            desktop: job.desktop,
            host: job.host,
            window: None,
            egui: egui::Context::default(),
            egui_state: None,
            surface: None,
            config: None,
            device: None,
            queue: None,
            renderer: None,
            surface_lost: 0,
            rebuild_pending: false,
            painted: false,
            pending_show: false,
            kind: None,
            texture: None,
            texture_source: None,
            modifiers: ModifiersState::empty(),
            last_revision: 0,
        }
    }

    pub(crate) fn window_id(&self) -> Option<winit::window::WindowId> {
        self.window.as_ref().map(|window| window.id())
    }

    pub(crate) fn open(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let kind = self.shared_kind();
        self.recreate(event_loop, kind)
    }

    /// 「预览 → 贴图」交接完成后由 Hub 调用：新贴图首帧已写入并 flush DWM，
    /// 此时才关闭预览窗口，避免旧窗先隐、新窗后显之间的桌面空档闪屏。
    pub(crate) fn dismiss_for_pin_handoff(&mut self) {
        self.mark_closed();
        if let Some(window) = self.window.as_ref() {
            window.set_visible(false);
        }
    }

    /// 采集/Failed/处理中需要 100 ms 级轮询；预览稳定后保持 Wait。
    pub(crate) fn needs_poll(&self) -> bool {
        let shared = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        matches!(
            shared.phase,
            LongCapturePhase::Capturing | LongCapturePhase::Failed(_)
        ) || shared.busy
    }

    fn shared_kind(&self) -> WindowKind {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .phase
            .kind()
    }

    pub(crate) fn handle_event(&mut self, event: WindowEvent) -> bool {
        // 不把 `RedrawRequested` 喂给 egui：它固定返回 repaint，会在
        // RedrawRequested 内再次 request_redraw，形成永久重绘循环。
        if !matches!(event, WindowEvent::RedrawRequested)
            && let (Some(state), Some(window)) = (self.egui_state.as_mut(), self.window.as_ref())
        {
            let response = state.on_window_event(window.as_ref(), &event);
            if response.repaint {
                window.request_redraw();
            }
        }
        match event {
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::CloseRequested => self.request_close(),
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                match &event.logical_key {
                    Key::Named(NamedKey::Escape) => self.request_close(),
                    Key::Character(text) if self.modifiers.control_key() && self.is_preview() => {
                        match text.to_ascii_lowercase().as_str() {
                            "s" => self.push_action(LongCaptureAction::Save),
                            "c" => self.push_action(LongCaptureAction::Copy),
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            WindowEvent::Resized(size) if size.width > 0 && size.height > 0 => {
                if let (Some(config), Some(surface), Some(device)) = (
                    self.config.as_mut(),
                    self.surface.as_ref(),
                    self.device.as_ref(),
                ) {
                    config.width = size.width;
                    config.height = size.height;
                    surface.configure(device, config);
                }
            }
            WindowEvent::RedrawRequested => self.render(),
            _ => {}
        }
        self.is_closed()
    }

    /// 返回 `true` 表示窗口已关闭，hub 应释放本 view。
    pub(crate) fn tick(&mut self, event_loop: &ActiveEventLoop) -> bool {
        let (kind, closed, revision) = {
            let shared = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (shared.phase.kind(), shared.closed, shared.revision)
        };
        if closed {
            return true;
        }
        if revision != self.last_revision {
            self.last_revision = revision;
            if let Some(window) = self.window.as_ref() {
                window.request_redraw();
            }
        }
        if self.kind != Some(kind)
            && let Err(err) = self.recreate(event_loop, kind)
        {
            tracing::error!(%err, "切换长截图窗口阶段失败");
            self.mark_closed();
            return true;
        }

        // 采集期间 UI 状态由后台线程写入，定期重绘即可（不做忙轮询）。
        if kind == WindowKind::Capturing
            && let Some(window) = self.window.as_ref()
        {
            window.request_redraw();
        }
        if !self.painted
            && let Some(window) = self.window.as_ref()
        {
            window.request_redraw();
        }
        if let Some(window) = self.window.as_ref()
            && self.egui.has_requested_repaint()
        {
            window.request_redraw();
        }
        false
    }

    fn is_closed(&self) -> bool {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closed
    }

    fn is_preview(&self) -> bool {
        matches!(self.shared_kind(), WindowKind::Preview)
    }

    fn mark_closed(&self) {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closed = true;
    }

    fn request_close(&mut self) {
        let mut shared = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match shared.phase {
            // 采集中的关闭 = 取消，但先让后台线程把 HUD 收尾，避免线程还在抓屏时窗口消失。
            LongCapturePhase::Capturing => shared.cancel_requested = true,
            _ => shared.closed = true,
        }
    }

    fn push_action(&mut self, action: LongCaptureAction) {
        let mut shared = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(shared.phase, LongCapturePhase::Preview { .. }) {
            shared.push_action(action);
            shared.busy = true;
        }
    }

    fn recreate(&mut self, event_loop: &ActiveEventLoop, kind: WindowKind) -> Result<()> {
        // 先释放 surface（它借用窗口），再释放窗口。
        self.texture = None;
        self.renderer = None;
        self.egui_state = None;
        self.surface = None;
        self.config = None;
        self.device = None;
        self.queue = None;
        if let Some(window) = self.window.take() {
            window.set_visible(false);
        }

        let attributes = match kind {
            WindowKind::Capturing => Window::default_attributes()
                .with_title(tr(I18nKey::LongCaptureTitle))
                .with_decorations(false)
                .with_resizable(false)
                .with_visible(false)
                .with_window_level(WindowLevel::AlwaysOnTop)
                .with_inner_size(LogicalSize::new(HUD_SIZE.0, HUD_SIZE.1)),
            WindowKind::Preview => Window::default_attributes()
                .with_title(tr(I18nKey::LongCaptureTitle))
                .with_visible(false)
                .with_inner_size(LogicalSize::new(PREVIEW_SIZE.0, PREVIEW_SIZE.1))
                .with_min_inner_size(LogicalSize::new(480.0, 360.0)),
            WindowKind::Failed => Window::default_attributes()
                .with_title(tr(I18nKey::LongCaptureTitle))
                .with_visible(false)
                .with_inner_size(LogicalSize::new(FAILED_SIZE.0, FAILED_SIZE.1))
                .with_resizable(false),
        };
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .context("创建长截图窗口失败")?,
        );
        self.place_window(&window, kind);
        if let Some(host) = self.host.as_ref()
            && let Ok(handle) = window.window_handle()
            && let Err(err) = host.attach(handle.as_raw(), kind == WindowKind::Capturing)
        {
            tracing::debug!(%err, "长截图窗口句柄绑定失败");
        }
        if let Some(host) = self.host.as_ref() {
            host.set_capture_hidden(kind == WindowKind::Capturing);
        }
        self.init_gpu(&window)?;
        self.kind = Some(kind);
        self.window = Some(window.clone());
        self.painted = false;
        self.pending_show = true;
        self.upload_preview(&window);
        // 隐藏窗口不一定会收到 RedrawRequested，这里同步渲染首帧并显示，
        // 与覆盖层 `present_first_frame_and_show` 的做法一致。
        self.render();
        if self.pending_show {
            self.pending_show = false;
            window.set_visible(true);
            if kind != WindowKind::Capturing {
                window.focus_window();
            }
            window.request_redraw();
        }
        Ok(())
    }

    fn place_window(&self, window: &Window, kind: WindowKind) {
        let size = window.outer_size();
        let (x, y) = match kind {
            WindowKind::Capturing => hud_position(self.region, self.desktop, size),
            _ => {
                let center_x = self.region.x + self.region.width as i32 / 2;
                let center_y = self.region.y + self.region.height as i32 / 2;
                (
                    center_x - size.width as i32 / 2,
                    center_y - size.height as i32 / 2,
                )
            }
        };
        let max_x = (self.desktop.right() - size.width as i32).max(self.desktop.x);
        let max_y = (self.desktop.bottom() - size.height as i32).max(self.desktop.y);
        window.set_outer_position(PhysicalPosition::new(
            x.clamp(self.desktop.x, max_x),
            y.clamp(self.desktop.y, max_y),
        ));
    }

    fn init_gpu(&mut self, window: &Arc<Window>) -> Result<()> {
        self.egui = egui::Context::default();
        self.setup_egui();

        let (instance, adapter, device, queue) = gpu_for(window)?;
        let surface = instance
            .create_surface(window.clone())
            .context("长截图窗口 surface 失败")?;
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|format| format.is_srgb())
            .unwrap_or(caps.formats[0]);
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &config);
        let max_side = device.limits().max_texture_dimension_2d;
        self.egui_state = Some(egui_winit::State::new(
            self.egui.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(max_side as usize),
        ));
        self.renderer = Some(egui_wgpu::Renderer::new(&device, format, None, 1, false));
        self.surface = Some(surface);
        self.config = Some(config);
        self.device = Some(device);
        self.queue = Some(queue);
        self.surface_lost = 0;
        self.rebuild_pending = false;
        Ok(())
    }

    fn setup_egui(&mut self) {
        if let Some(font) = self.font {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "system-cjk".into(),
                Arc::new(egui::FontData::from_static(font)),
            );
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts
                    .families
                    .entry(family)
                    .or_default()
                    .push("system-cjk".into());
            }
            self.egui.set_fonts(fonts);
        }
        let mut visuals = egui::Visuals::light();
        visuals.panel_fill = Color32::from_rgb(246, 247, 249);
        visuals.window_fill = Color32::WHITE;
        visuals.selection.bg_fill = Color32::from_rgb(0xE5, 0x3E, 0x35);
        self.egui.set_visuals(visuals);
    }

    fn upload_preview(&mut self, _window: &Window) {
        let (preview, source) = {
            let shared = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &shared.phase {
                LongCapturePhase::Preview {
                    preview,
                    source_width,
                    source_height,
                } => (preview.clone(), (*source_width, *source_height)),
                _ => return,
            }
        };
        if self.texture.is_some() && self.texture_source == Some(source) {
            return;
        }
        let image = egui::ColorImage::from_rgba_unmultiplied(
            [preview.width as usize, preview.height as usize],
            preview.rgba.as_ref(),
        );
        self.texture = Some(self.egui.load_texture(
            "jta-rust-long-preview",
            image,
            egui::TextureOptions::LINEAR,
        ));
        self.texture_source = Some(source);
    }

    fn render(&mut self) {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.render_inner())).is_err() {
            tracing::error!("长截图窗口渲染发生 panic，已拦截");
        }
    }

    fn render_inner(&mut self) {
        if self.rebuild_pending {
            self.rebuild_gpu();
            return;
        }
        let Some(window) = self.window.clone() else {
            return;
        };
        let Some(state) = self.egui_state.as_mut() else {
            return;
        };
        let input = state.take_egui_input(window.as_ref());
        let ctx = self.egui.clone();
        let snapshot = {
            let shared = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            UiSnapshot::from_shared(&shared)
        };
        let mut intents = UiIntents::default();
        let output = ctx.run(input, |ctx| match snapshot.kind {
            WindowKind::Capturing => self.paint_capturing(ctx, &snapshot, &mut intents),
            WindowKind::Preview => self.paint_preview(ctx, &snapshot, &mut intents),
            WindowKind::Failed => self.paint_failed(ctx, &snapshot, &mut intents),
        });
        if intents.cancel || intents.finish || intents.close || intents.action.is_some() {
            let mut shared = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if intents.cancel {
                shared.request_cancel();
            }
            if intents.finish {
                shared.request_finish();
            }
            if let Some(action) = intents.action {
                shared.push_action(action);
                shared.busy = true;
            }
            if intents.close {
                shared.closed = true;
            }
        }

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
        let ppp = output.pixels_per_point;
        let size = self
            .config
            .as_ref()
            .map(|config| (config.width, config.height))
            .unwrap_or((1, 1));
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [size.0, size.1],
            pixels_per_point: ppp,
        };
        for (id, delta) in &output.textures_delta.set {
            renderer.update_texture(device, queue, *id, delta);
        }
        for id in &output.textures_delta.free {
            renderer.free_texture(id);
        }
        let jobs = ctx.tessellate(output.shapes, ppp);
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("jta-rust-long-capture"),
        });
        renderer.update_buffers(device, queue, &mut encoder, &jobs, &screen);
        let frame = match surface.get_current_texture() {
            Ok(frame) => {
                self.surface_lost = 0;
                frame
            }
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface_lost = self.surface_lost.saturating_add(1);
                if self.surface_lost >= 3 {
                    self.rebuild_pending = true;
                    window.request_redraw();
                } else if let Some(config) = self.config.as_ref() {
                    surface.configure(device, config);
                }
                return;
            }
            Err(err) => {
                tracing::debug!(%err, "长截图窗口取 surface 纹理失败");
                return;
            }
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("jta-rust-long-capture"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: 0.965,
                                g: 0.969,
                                b: 0.976,
                                a: 1.0,
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                })
                .forget_lifetime();
            renderer.render(&mut pass, &jobs, &screen);
        }
        queue.submit(Some(encoder.finish()));
        frame.present();
        self.painted = true;
        if self.pending_show {
            self.pending_show = false;
            window.set_visible(true);
            if self.kind != Some(WindowKind::Capturing) {
                window.focus_window();
            }
            window.request_redraw();
        }
    }

    fn paint_capturing(
        &mut self,
        ctx: &egui::Context,
        snapshot: &UiSnapshot,
        intents: &mut UiIntents,
    ) {
        ctx.request_repaint_after(Duration::from_millis(100));
        egui::CentralPanel::default()
            .frame(
                egui::Frame::central_panel(ctx.style().as_ref())
                    .inner_margin(egui::Margin::symmetric(16, 12)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading(tr(I18nKey::LongCaptureTitle));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!("{} ×", tr(I18nKey::LongCaptureFrames)))
                                .weak(),
                        );
                    });
                });
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(if snapshot.processing {
                        tr(I18nKey::LongCaptureProcessing)
                    } else {
                        tr(I18nKey::LongCaptureCapturing)
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(format!(
                            "{}: {} px",
                            tr(I18nKey::LongCaptureLength),
                            snapshot.length
                        ));
                        ui.separator();
                        ui.label(format!(
                            "{}: {}",
                            tr(I18nKey::LongCaptureFrames),
                            snapshot.frames
                        ));
                    });
                });
                ui.add(
                    egui::ProgressBar::new(0.0)
                        .animate(true)
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let cancel = ui.button(tr(I18nKey::LongCaptureCancel));
                    if cancel.clicked() {
                        intents.cancel = true;
                    }
                    let finish = ui.add_enabled(
                        !snapshot.finish_requested,
                        egui::Button::new(tr(I18nKey::LongCaptureFinish)),
                    );
                    if finish.clicked() {
                        intents.finish = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if snapshot.cancel_requested {
                            ui.colored_label(
                                Color32::from_rgb(0xB0, 0x5A, 0x00),
                                tr(I18nKey::LongCaptureCancelled),
                            );
                        }
                    });
                });
                ui.label(
                    egui::RichText::new(tr(I18nKey::LongCaptureHint))
                        .weak()
                        .size(11.0),
                );
            });
    }

    fn paint_preview(
        &mut self,
        ctx: &egui::Context,
        snapshot: &UiSnapshot,
        intents: &mut UiIntents,
    ) {
        let (source_width, source_height) = (snapshot.source_width, snapshot.source_height);
        let mut action = None;
        let mut close = false;
        egui::TopBottomPanel::bottom("jta-rust-long-actions")
            .frame(
                egui::Frame::side_top_panel(ctx.style().as_ref())
                    .inner_margin(egui::Margin::symmetric(16, 10)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    for (label, value) in [
                        (I18nKey::LongCaptureSave, LongCaptureAction::Save),
                        (I18nKey::LongCaptureCopy, LongCaptureAction::Copy),
                        (I18nKey::LongCapturePin, LongCaptureAction::Pin),
                        (I18nKey::LongCaptureShare, LongCaptureAction::Share),
                    ] {
                        let enabled = !snapshot.busy;
                        let button = egui::Button::new(tr(label))
                            .corner_radius(egui::CornerRadius::same(6))
                            .min_size(egui::vec2(76.0, 30.0));
                        let mut response = ui.add_enabled(enabled, button);
                        if value == LongCaptureAction::Share {
                            response = response.on_hover_text(tr(I18nKey::LongCaptureShareHint));
                        }
                        if response.clicked() {
                            action = Some(value);
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .button(tr(I18nKey::LongCaptureClose))
                            .on_hover_text("Esc")
                            .clicked()
                        {
                            close = true;
                        }
                        if let Some(notice) = snapshot.notice.as_ref() {
                            ui.colored_label(Color32::from_rgb(0x1B, 0x7F, 0x3A), notice);
                        }
                    });
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::central_panel(ctx.style().as_ref())
                    .inner_margin(egui::Margin::symmetric(16, 10)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading(tr(I18nKey::LongCaptureTitle));
                    ui.label(
                        egui::RichText::new(format!("{source_width} × {source_height} px")).weak(),
                    );
                    ui.separator();
                    ui.label(format!(
                        "{}: {}",
                        tr(I18nKey::LongCaptureFrames),
                        snapshot.frames
                    ));
                });
                if snapshot.truncated {
                    ui.colored_label(
                        Color32::from_rgb(0xB0, 0x5A, 0x00),
                        tr(I18nKey::LongCaptureTruncated),
                    );
                }
                if snapshot.no_scroll {
                    ui.label(
                        egui::RichText::new(tr(I18nKey::LongCaptureNoScroll))
                            .weak()
                            .size(11.0),
                    );
                }
                ui.add_space(4.0);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if let Some(texture) = &self.texture {
                            let size = texture.size_vec2();
                            let width = ui.available_width().clamp(64.0, 900.0);
                            let scale = width / size.x.max(1.0);
                            let display = egui::vec2(width, (size.y * scale).max(1.0));
                            ui.add(
                                egui::Image::new(egui::load::SizedTexture::new(
                                    texture.id(),
                                    display,
                                ))
                                .corner_radius(egui::CornerRadius::same(4)),
                            );
                        }
                    });
            });

        if let Some(action) = action {
            intents.action = Some(action);
        }
        if close {
            intents.close = true;
        }
    }

    fn paint_failed(
        &mut self,
        ctx: &egui::Context,
        snapshot: &UiSnapshot,
        intents: &mut UiIntents,
    ) {
        let message = snapshot.error.clone();
        let mut close = false;
        egui::CentralPanel::default()
            .frame(
                egui::Frame::central_panel(ctx.style().as_ref())
                    .inner_margin(egui::Margin::symmetric(16, 14)),
            )
            .show(ctx, |ui| {
                ui.heading(tr(I18nKey::LongCaptureFailed));
                ui.add_space(6.0);
                ui.label(message);
                ui.add_space(10.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(tr(I18nKey::LongCaptureClose)).clicked() {
                        close = true;
                    }
                });
            });
        if close {
            intents.close = true;
        }
    }

    fn rebuild_gpu(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let Some(gpu) = crate::overlay::recreate_gpu() else {
            return;
        };
        let surface = match gpu.instance.create_surface(window.clone()) {
            Ok(surface) => surface,
            Err(err) => {
                tracing::error!(%err, "长截图窗口重建 surface 失败");
                return;
            }
        };
        let caps = surface.get_capabilities(&gpu.adapter);
        let Some(format) = caps
            .formats
            .iter()
            .copied()
            .find(|format| format.is_srgb())
            .or_else(|| caps.formats.first().copied())
        else {
            return;
        };
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&gpu.device, &config);
        let max_side = gpu.device.limits().max_texture_dimension_2d;
        self.egui = egui::Context::default();
        self.setup_egui();
        self.egui_state = Some(egui_winit::State::new(
            self.egui.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(max_side as usize),
        ));
        self.renderer = Some(egui_wgpu::Renderer::new(
            &gpu.device,
            format,
            None,
            1,
            false,
        ));
        self.surface = Some(surface);
        self.config = Some(config);
        self.device = Some(gpu.device);
        self.queue = Some(gpu.queue);
        self.texture = None;
        self.texture_source = None;
        self.upload_preview(&window);
        self.surface_lost = 0;
        self.rebuild_pending = false;
        self.painted = false;
        window.request_redraw();
    }
}

/// HUD 优先放在选区外：下方 → 上方 → 右侧 → 左侧，最后才退回选区底部。
fn hud_position(
    region: PhysicalRect,
    desktop: PhysicalRect,
    size: PhysicalSize<u32>,
) -> (i32, i32) {
    let width = size.width.min(i32::MAX as u32) as i32;
    let height = size.height.min(i32::MAX as u32) as i32;
    let margin = 12;
    let candidates = [
        (
            region.x + (region.width as i32 - width) / 2,
            region.bottom() + margin,
        ),
        (
            region.x + (region.width as i32 - width) / 2,
            region.y - height - margin,
        ),
        (region.right() + margin, region.y),
        (region.x - width - margin, region.y),
    ];
    for (x, y) in candidates {
        let rect = PhysicalRect::new(x, y, width.max(1) as u32, height.max(1) as u32);
        if desktop.contains_rect(rect) {
            return (x, y);
        }
    }
    (
        region.x + (region.width as i32 - width) / 2,
        region.bottom() - height - margin,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hud_prefers_space_outside_selection() {
        let desktop = PhysicalRect::new(0, 0, 1920, 1080);
        let region = PhysicalRect::new(200, 100, 800, 500);
        let (_, y) = hud_position(region, desktop, PhysicalSize::new(380, 168));
        assert_eq!(y, 612, "选区下方有空间时放在下方");

        let tall = PhysicalRect::new(100, 100, 1700, 900);
        let (x, _) = hud_position(tall, desktop, PhysicalSize::new(380, 168));
        assert!(x >= 0 && x + 380 <= 1920, "没有外部空间时也不能跑出桌面");
    }

    #[test]
    fn pin_transition_keeps_preview_open_until_hub_confirms_pin_presented() {
        let mut shared = LongCaptureShared::new();
        shared.busy = true;
        shared.closed = false;
        let revision_before = shared.revision;
        shared.hold_for_pin_transition();
        assert!(
            !shared.closed,
            "预览转贴图不能先置 closed，否则旧窗先隐导致闪屏"
        );
        assert!(!shared.busy);
        assert!(shared.revision > revision_before);
    }
}
