//! M5 设置窗口（SYS-05）：热键、保存、贴图、自启。
//!
//! UI 只持有字符串与开关；保存由 app 层回调落盘，保持配置归属在 app。

use std::sync::Arc;

use anyhow::{Context, Result};
use egui::Color32;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, NamedKey};
use winit::window::Window;

use crate::pin::gpu_for;

#[derive(Debug, Clone)]
pub struct SettingsView {
    pub capture_hotkey: String,
    pub repeat_hotkey: String,
    pub pin_hotkey: String,
    pub toggle_pins_hotkey: String,
    pub fullscreen_hotkey: String,
    pub settings_hotkey: String,
    pub save_dir: String,
    pub format: String,
    pub jpg_quality: u8,
    pub filename_template: String,
    pub copy_path_after_save: bool,
    pub default_color: String,
    pub default_width: u32,
    pub default_opacity: f32,
    pub max_megapixels: u32,
    pub scale_step: f32,
    pub start_with_windows: bool,
    pub single_instance: bool,
    pub theme: String,
    pub capture_backend: String,
    pub include_cursor: bool,
    pub history_enabled: bool,
    pub history_max_items: u32,
}

#[derive(Clone)]
pub struct SettingsOptions {
    pub view: SettingsView,
    pub on_save: Arc<dyn Fn(SettingsView) + Send + Sync>,
    pub font: Option<Arc<[u8]>>,
}

pub(crate) struct SettingsApp {
    options: SettingsOptions,
    closed: bool,
    zh: bool,
    window: Option<Arc<Window>>,
    egui: egui::Context,
    egui_state: Option<egui_winit::State>,
    surface: Option<wgpu::Surface<'static>>,
    config: Option<wgpu::SurfaceConfiguration>,
    device: Option<wgpu::Device>,
    queue: Option<wgpu::Queue>,
    renderer: Option<egui_wgpu::Renderer>,
}

impl SettingsApp {
    pub(crate) fn new(options: SettingsOptions) -> Self {
        Self {
            zh: options.font.is_some(),
            options,
            closed: false,
            window: None,
            egui: egui::Context::default(),
            egui_state: None,
            surface: None,
            config: None,
            device: None,
            queue: None,
            renderer: None,
        }
    }

    pub(crate) fn window_id(&self) -> Option<winit::window::WindowId> {
        self.window.as_ref().map(|window| window.id())
    }

    /// 设置窗口已打开时再次触发热键：提到前台而不是再开一个。
    pub(crate) fn focus(&self) {
        if let Some(window) = self.window.as_ref() {
            window.focus_window();
        }
    }

    pub(crate) fn open(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        if self.window.is_some() {
            return Ok(());
        }
        let attributes = Window::default_attributes()
            .with_title(if self.zh {
                "Pinframe 设置"
            } else {
                "Pinframe Settings"
            })
            .with_inner_size(winit::dpi::LogicalSize::new(580.0_f32, 360.0_f32));
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .context("创建设置窗口失败")?,
        );
        self.init(&window)?;
        // 从托盘/热键打开时也把窗口提到前台，避免设置窗藏在别的窗口后面。
        window.focus_window();
        self.window = Some(window);
        Ok(())
    }

    /// 返回 `true` 表示设置窗口已关闭，hub 可以释放这个 view。
    pub(crate) fn handle_event(&mut self, event: WindowEvent) -> bool {
        // 设置窗口此前只处理 Resized/Redraw，没有把鼠标键盘事件交给 egui，
        // 结果窗口能画出来却完全点不动。这里统一转发并让 egui 请求重绘。
        if let (Some(state), Some(window)) = (self.egui_state.as_mut(), self.window.as_ref()) {
            let response = state.on_window_event(window.as_ref(), &event);
            if response.repaint {
                window.request_redraw();
            }
        }
        match event {
            WindowEvent::CloseRequested
            | WindowEvent::KeyboardInput {
                event:
                    winit::event::KeyEvent {
                        logical_key: Key::Named(NamedKey::Escape),
                        state: winit::event::ElementState::Pressed,
                        ..
                    },
                ..
            } => self.closed = true,
            WindowEvent::Resized(size) => {
                if let (Some(config), Some(surface), Some(device)) = (
                    self.config.as_mut(),
                    self.surface.as_ref(),
                    self.device.as_ref(),
                ) {
                    config.width = size.width.max(1);
                    config.height = size.height.max(1);
                    surface.configure(device, config);
                }
            }
            WindowEvent::RedrawRequested => self.render(),
            _ => {}
        }
        self.closed
    }

    pub(crate) fn tick(&mut self) -> bool {
        if self.closed
            || self
                .window
                .as_ref()
                .is_some_and(|window| window.is_visible() == Some(false))
        {
            return true;
        }
        if self.egui.has_requested_repaint()
            && let Some(window) = self.window.as_ref()
        {
            window.request_redraw();
        }
        false
    }

    fn init(&mut self, window: &Arc<Window>) -> Result<()> {
        if let Some(font) = self.options.font.as_ref() {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "system-cjk".into(),
                Arc::new(egui::FontData::from_owned(font.to_vec())),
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
        let (instance, adapter, device, queue) = gpu_for(window)?;
        let surface = instance
            .create_surface(window.clone())
            .context("设置窗口 surface 失败")?;
        let caps = surface.get_capabilities(&adapter);
        let format = caps.formats[0];
        // 必须用窗口真实物理尺寸；125% 缩放下硬编码逻辑尺寸会只渲染左上角，右侧/底部留白。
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
        self.config = Some(config);
        self.device = Some(device);
        self.queue = Some(queue);
        Ok(())
    }

    fn render(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let Some(state) = self.egui_state.as_mut() else {
            return;
        };
        let input = state.take_egui_input(window.as_ref());
        let ctx = self.egui.clone();
        let zh = self.zh;
        let mut save = false;
        let mut cancel = false;
        let mut invalid_hotkey = None;
        let output =
            ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.heading(if zh {
                        "Pinframe 设置"
                    } else {
                        "Pinframe Settings"
                    });
                    ui.separator();
                    // 常规项放在最外层并默认展开：开机自启不该藏在折叠面板里。
                    ui.group(|ui| {
                        let view = &mut self.options.view;
                        ui.strong(if zh { "常规" } else { "General" });
                        ui.checkbox(
                            &mut view.start_with_windows,
                            if zh {
                                "开机自启（当前用户）"
                            } else {
                                "Start with Windows (current user)"
                            },
                        );
                        ui.checkbox(
                            &mut view.single_instance,
                            if zh {
                                "单实例运行"
                            } else {
                                "Single instance"
                            },
                        );
                        ui.horizontal(|ui| {
                            ui.label(if zh { "主题" } else { "Theme" });
                            egui::ComboBox::from_id_salt("pinframe-theme")
                                .selected_text(view.theme.clone())
                                .show_ui(ui, |ui| {
                                    for option in ["system", "light", "dark"] {
                                        ui.selectable_value(
                                            &mut view.theme,
                                            option.to_string(),
                                            option,
                                        );
                                    }
                                });
                        });
                        let hint = if zh {
                            "自启项写入 HKCU\\...\\Run，取消勾选即删除。"
                        } else {
                            "Stored in HKCU\\...\\Run; unchecking removes it."
                        };
                        ui.label(hint).on_hover_text(
                            "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run\\Pinframe",
                        );
                    });
                    ui.collapsing(if zh { "全局热键" } else { "Hotkeys" }, |ui| {
                        let view = &mut self.options.view;
                        hotkey_row(ui, zh, "截图", &mut view.capture_hotkey);
                        hotkey_row(ui, zh, "重复上次区域", &mut view.repeat_hotkey);
                        hotkey_row(ui, zh, "剪贴板贴图", &mut view.pin_hotkey);
                        hotkey_row(ui, zh, "隐藏/显示贴图", &mut view.toggle_pins_hotkey);
                        hotkey_row(ui, zh, "全屏截图", &mut view.fullscreen_hotkey);
                        hotkey_row(ui, zh, "打开设置", &mut view.settings_hotkey);
                        ui.label(if zh {
                            "冲突时请先在其他软件中释放该键，再点保存。"
                        } else {
                            "If a hotkey conflicts, free it in the other app first."
                        });
                    });
                    ui.collapsing(if zh { "截图" } else { "Capture" }, |ui| {
                        let view = &mut self.options.view;
                        ui.horizontal(|ui| {
                            ui.label(if zh { "抓屏后端" } else { "Backend" });
                            egui::ComboBox::from_id_salt("pinframe-backend")
                                .selected_text(view.capture_backend.to_uppercase())
                                .show_ui(ui, |ui| {
                                    for option in ["auto", "wgc", "gdi"] {
                                        ui.selectable_value(
                                            &mut view.capture_backend,
                                            option.to_string(),
                                            option.to_uppercase(),
                                        );
                                    }
                                });
                        });
                        ui.checkbox(
                            &mut view.include_cursor,
                            if zh {
                                "捕获鼠标光标"
                            } else {
                                "Include cursor"
                            },
                        );
                    });
                    ui.collapsing(
                        if zh {
                            "输出与标注"
                        } else {
                            "Output & annotation"
                        },
                        |ui| {
                            let view = &mut self.options.view;
                            ui.horizontal(|ui| {
                                ui.label(if zh { "保存目录" } else { "Save dir" });
                                ui.add(
                                    egui::TextEdit::singleline(&mut view.save_dir)
                                        .desired_width(260.0),
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.label(if zh { "格式" } else { "Format" });
                                egui::ComboBox::from_id_salt("pinframe-format")
                                    .selected_text(view.format.to_uppercase())
                                    .show_ui(ui, |ui| {
                                        for option in ["png", "jpg"] {
                                            ui.selectable_value(
                                                &mut view.format,
                                                option.to_string(),
                                                option.to_uppercase(),
                                            );
                                        }
                                    });
                                ui.label("JPG");
                                ui.add(egui::Slider::new(&mut view.jpg_quality, 1..=100));
                            });
                            ui.horizontal(|ui| {
                                ui.label(if zh {
                                    "文件名模板"
                                } else {
                                    "File template"
                                });
                                ui.add(
                                    egui::TextEdit::singleline(&mut view.filename_template)
                                        .desired_width(260.0),
                                );
                            });
                            ui.checkbox(
                                &mut view.copy_path_after_save,
                                if zh {
                                    "保存后复制文件路径"
                                } else {
                                    "Copy path after save"
                                },
                            );
                            ui.horizontal(|ui| {
                                ui.label(if zh { "默认颜色" } else { "Color" });
                                ui.add(
                                    egui::TextEdit::singleline(&mut view.default_color)
                                        .desired_width(100.0),
                                );
                                ui.label(if zh { "线宽" } else { "Width" });
                                ui.add(egui::Slider::new(&mut view.default_width, 1..=20));
                            });
                        },
                    );
                    ui.collapsing(
                        if zh {
                            "贴图与系统"
                        } else {
                            "Pins & system"
                        },
                        |ui| {
                            let view = &mut self.options.view;
                            ui.add(
                                egui::Slider::new(&mut view.default_opacity, 0.1..=1.0)
                                    .text(if zh { "默认透明度" } else { "Opacity" }),
                            );
                            ui.add(egui::Slider::new(&mut view.max_megapixels, 1..=128).text(
                                if zh {
                                    "总像素预算 (MP)"
                                } else {
                                    "Pixel budget (MP)"
                                },
                            ));
                            ui.add(
                                egui::Slider::new(&mut view.scale_step, 0.01..=0.5).text(if zh {
                                    "滚轮步进"
                                } else {
                                    "Wheel step"
                                }),
                            );
                            ui.checkbox(
                                &mut view.history_enabled,
                                if zh {
                                    "保留截图历史（v1.1）"
                                } else {
                                    "Screenshot history (v1.1)"
                                },
                            );
                            ui.add(
                                egui::Slider::new(&mut view.history_max_items, 1..=200)
                                    .text(if zh { "历史条数" } else { "History items" }),
                            );
                        },
                    );
                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui.button(if zh { "保存" } else { "Save" }).clicked() {
                            for value in [
                                &self.options.view.capture_hotkey,
                                &self.options.view.repeat_hotkey,
                                &self.options.view.pin_hotkey,
                                &self.options.view.toggle_pins_hotkey,
                                &self.options.view.fullscreen_hotkey,
                                &self.options.view.settings_hotkey,
                            ] {
                                if pinframe_platform::KeyCombo::parse(value).is_none() {
                                    invalid_hotkey = Some(value.clone());
                                }
                            }
                            save = invalid_hotkey.is_none();
                        }
                        if ui.button(if zh { "取消" } else { "Cancel" }).clicked() {
                            cancel = true;
                        }
                    });
                    if let Some(value) = invalid_hotkey.clone() {
                        ui.colored_label(
                            Color32::RED,
                            format!(
                                "{}：{}",
                                if zh { "无效热键" } else { "Invalid hotkey" },
                                value
                            ),
                        );
                    }
                });
            });

        if let Some(state) = self.egui_state.as_mut() {
            state.handle_platform_output(window.as_ref(), output.platform_output);
        }
        let ppp = output.pixels_per_point;
        let (surface_width, surface_height) = self
            .config
            .as_ref()
            .map(|config| (config.width, config.height))
            .unwrap_or((580, 640));
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [surface_width, surface_height],
            pixels_per_point: ppp,
        };
        let (Some(surface), Some(device), Some(queue), Some(renderer)) = (
            self.surface.as_ref(),
            self.device.as_ref(),
            self.queue.as_ref(),
            self.renderer.as_mut(),
        ) else {
            return;
        };
        for (id, delta) in &output.textures_delta.set {
            renderer.update_texture(device, queue, *id, delta);
        }
        for id in &output.textures_delta.free {
            renderer.free_texture(id);
        }
        let jobs = ctx.tessellate(output.shapes, ppp);
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("pinframe-settings"),
        });
        renderer.update_buffers(device, queue, &mut encoder, &jobs, &screen);
        let Ok(frame) = surface.get_current_texture() else {
            return;
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("pinframe-settings"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::WHITE),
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

        if save {
            let view = self.options.view.clone();
            (self.options.on_save)(view);
        }
        if save || cancel {
            window.set_visible(false);
            self.closed = true;
        }
    }
}

fn hotkey_row(ui: &mut egui::Ui, _zh: bool, label: &str, value: &mut String) {
    ui.horizontal(|ui| {
        ui.label(label);
        ui.add(egui::TextEdit::singleline(value).desired_width(160.0));
    });
}
