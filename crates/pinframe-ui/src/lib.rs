//! 窗口与渲染层。
//!
//! 约束：本 crate 只依赖 winit（M1 起加 wgpu/egui），
//! 不出现 `windows::` / `HWND` / `VK_*`；平台特化行为走 trait。

pub mod overlay;

use anyhow::Context;
use tracing::{info, warn};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId};

#[derive(Debug, Clone)]
pub struct UiOptions {
    pub title: String,
    pub width: u32,
    pub height: u32,
}

impl UiOptions {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            width: 960,
            height: 640,
        }
    }

    pub fn with_size(mut self, width: u32, height: u32) -> Self {
        self.width = width;
        self.height = height;
        self
    }
}

impl Default for UiOptions {
    fn default() -> Self {
        Self::new("Pinframe")
    }
}

pub fn run(options: UiOptions) -> anyhow::Result<()> {
    let event_loop = EventLoop::new().context("创建事件循环失败")?;
    event_loop.set_control_flow(ControlFlow::Wait);

    let mut app = App::new(options);
    event_loop.run_app(&mut app).context("事件循环异常退出")?;
    Ok(())
}

struct App {
    options: UiOptions,
    window: Option<Window>,
}

impl App {
    fn new(options: UiOptions) -> Self {
        Self {
            options,
            window: None,
        }
    }

    fn log_monitors(event_loop: &ActiveEventLoop) {
        let monitors: Vec<_> = event_loop.available_monitors().collect();
        info!(count = monitors.len(), "检测到显示器");
        for (index, monitor) in monitors.iter().enumerate() {
            let position = monitor.position();
            let size = monitor.size();
            let name = monitor.name();
            info!(
                index,
                name = name.as_deref().unwrap_or("<unnamed>"),
                x = position.x,
                y = position.y,
                width = size.width,
                height = size.height,
                scale = monitor.scale_factor(),
                "显示器"
            );
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        Self::log_monitors(event_loop);

        if self.window.is_some() {
            return;
        }

        let attributes = Window::default_attributes()
            .with_title(self.options.title.clone())
            .with_inner_size(LogicalSize::new(self.options.width, self.options.height));

        match event_loop.create_window(attributes) {
            Ok(window) => {
                info!(
                    scale = window.scale_factor(),
                    width = self.options.width,
                    height = self.options.height,
                    "主窗口已创建"
                );
                self.window = Some(window);
            }
            Err(err) => {
                warn!(%err, "创建窗口失败，退出");
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                info!("收到关闭请求");
                event_loop.exit();
            }
            WindowEvent::KeyboardInput { event, .. }
                if event.state.is_pressed()
                    && matches!(&event.logical_key, Key::Named(NamedKey::Escape)) =>
            {
                info!("Esc，退出");
                event_loop.exit();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                info!(scale_factor, "缩放变化");
            }
            _ => {}
        }
    }
}
