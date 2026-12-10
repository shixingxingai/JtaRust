//! M5 设置窗口（SYS-05）：热键、保存、贴图、自启。
//!
//! UI 只持有字符串与开关；保存由 app 层回调落盘，保持配置归属在 app。

use std::sync::Arc;

use anyhow::{Context, Result};
use egui::Color32;
use jta_rust_core::i18n::{Key as I18nKey, tr};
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
    pub long_scroll_step: f32,
    pub long_settle_ms: u32,
    pub long_include_scrollbar: bool,
    pub long_quality: String,
    pub long_max_megapixels: u32,
    pub history_enabled: bool,
    pub history_max_items: u32,
}

#[derive(Clone)]
pub struct SettingsOptions {
    pub view: SettingsView,
    pub on_save: Arc<dyn Fn(SettingsView) + Send + Sync>,
    /// 进程级只读字体切片，`FontData::from_static` 零拷贝借用。
    pub font: Option<&'static [u8]>,
}

pub(crate) struct SettingsApp {
    options: SettingsOptions,
    closed: bool,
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
    /// 首帧是否已经 present。窗口刚创建时的 RedrawRequested 可能早于映射被丢弃，
    /// 光靠 open() 里的一次 request_redraw 在 release 下会留下全白窗口。
    painted: bool,
    initial_redraws: u8,
    /// surface 清屏色与主题背景一致，避免首帧（egui 上屏前）白闪。
    clear_color: wgpu::Color,
}

impl SettingsApp {
    pub(crate) fn new(options: SettingsOptions) -> Self {
        Self {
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
            surface_lost: 0,
            rebuild_pending: false,
            painted: false,
            initial_redraws: 5,
            clear_color: wgpu::Color {
                r: 0.96,
                g: 0.97,
                b: 0.98,
                a: 1.0,
            },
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
            .with_title(tr(I18nKey::SettingsTitle))
            .with_inner_size(winit::dpi::LogicalSize::new(640.0_f32, 540.0_f32))
            .with_min_inner_size(winit::dpi::LogicalSize::new(560.0_f32, 420.0_f32));
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .context("创建设置窗口失败")?,
        );
        self.init(&window)?;
        // 从托盘/热键打开时也把窗口提到前台，避免设置窗藏在别的窗口后面。
        window.focus_window();
        // 新窗口不会自动收到首帧 RedrawRequested：不主动请求的话，
        // 设置页会停在全白的 surface 清除色，直到外部强制重绘。
        window.request_redraw();
        self.window = Some(window);
        Ok(())
    }

    /// 返回 `true` 表示设置窗口已关闭，hub 可以释放这个 view。
    pub(crate) fn handle_event(&mut self, event: WindowEvent) -> bool {
        // 设置窗口此前只处理 Resized/Redraw，没有把鼠标键盘事件交给 egui，
        // 结果窗口能画出来却完全点不动。这里统一转发并让 egui 请求重绘。
        // `RedrawRequested` 除外：egui-winit 对它固定返回 repaint，转发会在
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
        // 首帧兜底：映射前发出的 request_redraw 可能被 winit 丢弃，
        // 在 about_to_wait 里重试几次，直到 surface 真正 present 过。
        if !self.painted && self.initial_redraws > 0 {
            self.initial_redraws = self.initial_redraws.saturating_sub(1);
            if let Some(window) = self.window.as_ref() {
                window.request_redraw();
            }
        }
        if self.egui.has_requested_repaint()
            && let Some(window) = self.window.as_ref()
        {
            window.request_redraw();
        }
        false
    }

    fn apply_theme(&mut self) {
        let preference = match self.options.view.theme.as_str() {
            "dark" => egui::ThemePreference::Dark,
            "light" => egui::ThemePreference::Light,
            _ => egui::ThemePreference::System,
        };
        // 必须先切换 Theme 偏好，再按当前生效主题定制 Visuals：
        // 只改 Visuals 而不切 Theme 时，egui 仍按系统主题取样式，暗色配置会失效。
        self.egui.set_theme(preference);
        let dark = self.egui.theme() == egui::Theme::Dark;
        let mut visuals = if dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        // 与产品强调色一致（覆盖层选区/主按钮），只用于选中态与主操作。
        let accent = Color32::from_rgb(0xE5, 0x3E, 0x35);
        let panel = if dark {
            Color32::from_rgb(24, 26, 30)
        } else {
            Color32::from_rgb(246, 247, 249)
        };
        let card = if dark {
            Color32::from_rgb(32, 35, 40)
        } else {
            Color32::WHITE
        };
        let muted = if dark {
            Color32::from_rgb(150, 155, 165)
        } else {
            Color32::from_rgb(104, 110, 120)
        };
        visuals.panel_fill = panel;
        visuals.window_fill = panel;
        visuals.faint_bg_color = card;
        visuals.extreme_bg_color = if dark {
            Color32::from_rgb(18, 20, 23)
        } else {
            Color32::from_rgb(237, 239, 242)
        };
        visuals.selection.bg_fill = accent;
        visuals.selection.stroke = egui::Stroke::new(1.0_f32, Color32::WHITE);
        visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, muted);
        for widget in [
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
            &mut visuals.widgets.open,
        ] {
            widget.corner_radius = egui::CornerRadius::same(6);
        }
        visuals.widgets.inactive.bg_fill = if dark {
            Color32::from_rgb(40, 43, 49)
        } else {
            Color32::from_rgb(237, 239, 242)
        };
        visuals.widgets.hovered.bg_fill = if dark {
            Color32::from_rgb(52, 56, 64)
        } else {
            Color32::from_rgb(228, 231, 236)
        };
        self.egui.set_visuals(visuals);

        let mut style = (*self.egui.style()).clone();
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.interact_size.y = 26.0;
        style
            .text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(20.0));
        self.egui.set_style(style);

        self.clear_color = if dark {
            wgpu::Color {
                r: 0.012,
                g: 0.014,
                b: 0.018,
                a: 1.0,
            }
        } else {
            wgpu::Color {
                r: 0.92,
                g: 0.94,
                b: 0.96,
                a: 1.0,
            }
        };
    }

    fn init(&mut self, window: &Arc<Window>) -> Result<()> {
        // 让非客户区（标题栏）跟随设置里的主题，避免暗色内容配白色标题栏。
        window.set_theme(window_theme(&self.options.view.theme));
        self.apply_theme();
        if let Some(font) = self.options.font {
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
                tracing::error!(%err, "设置窗口重建 surface 失败");
                return;
            }
        };
        let caps = surface.get_capabilities(&gpu.adapter);
        let Some(format) = caps.formats.first().copied() else {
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
        self.egui = egui::Context::default();
        self.apply_theme();
        if let Some(font) = self.options.font {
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
        let max_side = gpu.device.limits().max_texture_dimension_2d;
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
        self.surface_lost = 0;
        self.rebuild_pending = false;
        tracing::warn!("设置窗口 GPU 已重建");
        window.request_redraw();
    }

    fn render(&mut self) {
        // §6.3：设置窗渲染 panic 不能带走整个进程。
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.render_inner())).is_err() {
            tracing::error!("设置窗口渲染发生 panic，已拦截");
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
        let mut save = false;
        let mut cancel = false;
        let mut invalid_hotkey = None;
        let output = ctx.run(input, |ctx| {
            // 底部操作栏固定，配置项再多也不会把「保存/取消」滚出视野。
            egui::TopBottomPanel::bottom("jta-rust-settings-actions")
                .frame(
                    egui::Frame::side_top_panel(ctx.style().as_ref())
                        .inner_margin(egui::Margin::symmetric(16, 10)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        if let Some(value) = invalid_hotkey.clone() {
                            ui.colored_label(
                                Color32::from_rgb(0xE5, 0x3E, 0x35),
                                format!("{}：{}", tr(I18nKey::SettingsInvalidHotkey), value),
                            );
                        } else {
                            ui.label(
                                egui::RichText::new(format!(
                                    "JtaRust v{}",
                                    env!("CARGO_PKG_VERSION")
                                ))
                                .weak()
                                .size(11.0),
                            );
                        }
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                let save_button = egui::Button::new(
                                    egui::RichText::new(tr(I18nKey::SettingsSave))
                                        .color(Color32::WHITE)
                                        .strong(),
                                )
                                .fill(Color32::from_rgb(0xE5, 0x3E, 0x35))
                                .corner_radius(egui::CornerRadius::same(6))
                                .min_size(egui::vec2(88.0, 30.0));
                                if ui.add(save_button).clicked() {
                                    invalid_hotkey = validate_hotkeys(&self.options.view);
                                    save = invalid_hotkey.is_none();
                                }
                                let cancel_button = egui::Button::new(tr(
                                    I18nKey::SettingsCancel,
                                ))
                                .corner_radius(egui::CornerRadius::same(6))
                                .min_size(egui::vec2(88.0, 30.0));
                                if ui.add(cancel_button).clicked() {
                                    cancel = true;
                                }
                            },
                        );
                    });
                });

            egui::CentralPanel::default()
                .frame(
                    egui::Frame::central_panel(ctx.style().as_ref())
                        .inner_margin(egui::Margin::symmetric(16, 8)),
                )
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.heading(tr(I18nKey::SettingsTitle));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "v{}",
                                                env!("CARGO_PKG_VERSION")
                                            ))
                                            .weak()
                                            .size(12.0),
                                        );
                                    },
                                );
                            });
                            ui.add_space(8.0);

                            // 常规项始终展开：开机自启不该藏在折叠面板里。
                            card(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(tr(I18nKey::SettingsGeneral))
                                        .strong()
                                        .size(14.0),
                                );
                                ui.add_space(2.0);
                                let view = &mut self.options.view;
                                ui.checkbox(
                                    &mut view.start_with_windows,
                                    tr(I18nKey::SettingsAutostart),
                                );
                                ui.checkbox(
                                    &mut view.single_instance,
                                    tr(I18nKey::SettingsSingleInstance),
                                );
                                ui.horizontal(|ui| {
                                    ui.label(tr(I18nKey::SettingsTheme));
                                    egui::ComboBox::from_id_salt("jta-rust-theme")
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
                                ui.add_space(2.0);
                                ui.label(
                                    egui::RichText::new(tr(I18nKey::SettingsAutostartHint))
                                        .weak()
                                        .size(11.0),
                                )
                                .on_hover_text(
                                    "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run\\JtaRust",
                                );
                            });

                            collapsible_card(ui, tr(I18nKey::SettingsHotkeys), false, |ui| {
                                let view = &mut self.options.view;
                                egui::Grid::new("jta-rust-hotkeys")
                                    .num_columns(2)
                                    .spacing(egui::vec2(14.0, 8.0))
                                    .show(ui, |ui| {
                                        hotkey_row(
                                            ui,
                                            tr(I18nKey::SettingsHotkeyCapture),
                                            &mut view.capture_hotkey,
                                        );
                                        hotkey_row(
                                            ui,
                                            tr(I18nKey::SettingsHotkeyRepeat),
                                            &mut view.repeat_hotkey,
                                        );
                                        hotkey_row(
                                            ui,
                                            tr(I18nKey::SettingsHotkeyPin),
                                            &mut view.pin_hotkey,
                                        );
                                        hotkey_row(
                                            ui,
                                            tr(I18nKey::SettingsHotkeyTogglePins),
                                            &mut view.toggle_pins_hotkey,
                                        );
                                        hotkey_row(
                                            ui,
                                            tr(I18nKey::SettingsHotkeyFullscreen),
                                            &mut view.fullscreen_hotkey,
                                        );
                                        hotkey_row(
                                            ui,
                                            tr(I18nKey::SettingsHotkeySettings),
                                            &mut view.settings_hotkey,
                                        );
                                    });
                                ui.add_space(2.0);
                                ui.label(
                                    egui::RichText::new(tr(I18nKey::SettingsHotkeyConflictHint))
                                        .weak()
                                        .size(11.0),
                                );
                            });

                            collapsible_card(ui, tr(I18nKey::SettingsCapture), false, |ui| {
                                let view = &mut self.options.view;
                                ui.horizontal(|ui| {
                                    ui.label(tr(I18nKey::SettingsBackend));
                                    egui::ComboBox::from_id_salt("jta-rust-backend")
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
                                    tr(I18nKey::SettingsIncludeCursor),
                                );
                            });

                            collapsible_card(ui, tr(I18nKey::SettingsLongCapture), false, |ui| {
                                let view = &mut self.options.view;
                                let mut step_percent = (view.long_scroll_step * 100.0).round() as u32;
                                if ui
                                    .add(
                                        egui::Slider::new(&mut step_percent, 25..=90)
                                            .text(tr(I18nKey::SettingsLongScrollStep))
                                            .suffix("%"),
                                    )
                                    .changed()
                                {
                                    view.long_scroll_step = step_percent as f32 / 100.0;
                                }
                                ui.add(
                                    egui::Slider::new(&mut view.long_settle_ms, 80..=1500)
                                        .text(tr(I18nKey::SettingsLongSettle)),
                                );
                                ui.checkbox(
                                    &mut view.long_include_scrollbar,
                                    tr(I18nKey::SettingsLongIncludeScrollbar),
                                )
                                .on_hover_text(tr(I18nKey::SettingsLongScrollbarHint));
                                ui.horizontal(|ui| {
                                    ui.label(tr(I18nKey::SettingsLongQuality));
                                    egui::ComboBox::from_id_salt("jta-rust-long-quality")
                                        .selected_text(if view.long_quality == "standard" {
                                            tr(I18nKey::SettingsLongQualityStandard)
                                        } else {
                                            tr(I18nKey::SettingsLongQualityHigh)
                                        })
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(
                                                &mut view.long_quality,
                                                "high".into(),
                                                tr(I18nKey::SettingsLongQualityHigh),
                                            );
                                            ui.selectable_value(
                                                &mut view.long_quality,
                                                "standard".into(),
                                                tr(I18nKey::SettingsLongQualityStandard),
                                            );
                                        });
                                });
                                ui.add(
                                    egui::Slider::new(&mut view.long_max_megapixels, 8..=192)
                                        .text(tr(I18nKey::SettingsLongMaxMegapixels)),
                                );
                            });

                            collapsible_card(ui, tr(I18nKey::SettingsOutputAnnotate), false, |ui| {
                                let view = &mut self.options.view;
                                egui::Grid::new("jta-rust-output")
                                    .num_columns(2)
                                    .spacing(egui::vec2(14.0, 8.0))
                                    .show(ui, |ui| {
                                        ui.label(tr(I18nKey::SettingsSaveDir));
                                        ui.add(
                                            egui::TextEdit::singleline(&mut view.save_dir)
                                                .desired_width(340.0),
                                        );
                                        ui.end_row();

                                        ui.label(tr(I18nKey::SettingsFormat));
                                        ui.horizontal(|ui| {
                                            egui::ComboBox::from_id_salt("jta-rust-format")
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
                                            ui.add(
                                                egui::Slider::new(&mut view.jpg_quality, 1..=100)
                                                    .show_value(true),
                                            );
                                        });
                                        ui.end_row();

                                        ui.label(tr(I18nKey::SettingsFilenameTemplate));
                                        ui.add(
                                            egui::TextEdit::singleline(
                                                &mut view.filename_template,
                                            )
                                            .desired_width(340.0),
                                        );
                                        ui.end_row();

                                        ui.label(tr(I18nKey::SettingsDefaultColor));
                                        ui.horizontal(|ui| {
                                            ui.add(
                                                egui::TextEdit::singleline(
                                                    &mut view.default_color,
                                                )
                                                .desired_width(100.0),
                                            );
                                            ui.label(tr(I18nKey::SettingsLineWidth));
                                            ui.add(
                                                egui::Slider::new(
                                                    &mut view.default_width,
                                                    1..=20,
                                                )
                                                .show_value(true),
                                            );
                                        });
                                        ui.end_row();
                                    });
                                ui.checkbox(
                                    &mut view.copy_path_after_save,
                                    tr(I18nKey::SettingsCopyPathAfterSave),
                                );
                            });

                            collapsible_card(
                                ui,
                                tr(I18nKey::SettingsPinsSystem),
                                false,
                                |ui| {
                                    let view = &mut self.options.view;
                                    ui.add(
                                        egui::Slider::new(
                                            &mut view.default_opacity,
                                            0.1..=1.0,
                                        )
                                        .text(tr(I18nKey::SettingsDefaultOpacity)),
                                    );
                                    ui.add(
                                        egui::Slider::new(&mut view.max_megapixels, 1..=128)
                                            .text(tr(I18nKey::SettingsPixelBudget)),
                                    );
                                    ui.add(
                                        egui::Slider::new(&mut view.scale_step, 0.01..=0.5)
                                            .text(tr(I18nKey::SettingsWheelStep)),
                                    );
                                    ui.checkbox(
                                        &mut view.history_enabled,
                                        tr(I18nKey::SettingsHistoryEnabled),
                                    );
                                    ui.add(
                                        egui::Slider::new(&mut view.history_max_items, 1..=200)
                                            .text(tr(I18nKey::SettingsHistoryItems)),
                                    );
                                },
                            );

                            ui.add_space(8.0);
                        });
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
            label: Some("jta-rust-settings"),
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
                tracing::debug!(%err, "设置窗口取 surface 失败");
                return;
            }
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("jta-rust-settings"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(self.clear_color),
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

fn hotkey_row(ui: &mut egui::Ui, label: &str, value: &mut String) {
    ui.label(label);
    ui.add(egui::TextEdit::singleline(value).desired_width(180.0));
    ui.end_row();
}

/// 配置里的主题值 → winit 窗口主题（`None` = 跟随系统）。
fn window_theme(value: &str) -> Option<winit::window::Theme> {
    match value {
        "dark" => Some(winit::window::Theme::Dark),
        "light" => Some(winit::window::Theme::Light),
        _ => None,
    }
}

/// 圆角卡片：统一设置页的分组视觉（背景、内边距、圆角）。
fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style())
        .fill(ui.visuals().faint_bg_color)
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
    ui.add_space(8.0);
}

/// 可折叠卡片：标题沿用原来的分组名称，默认收起，保持信息密度。
fn collapsible_card(
    ui: &mut egui::Ui,
    title: &str,
    default_open: bool,
    add: impl FnOnce(&mut egui::Ui),
) {
    card(ui, |ui| {
        egui::CollapsingHeader::new(egui::RichText::new(title).strong().size(14.0))
            .default_open(default_open)
            .show(ui, |ui| {
                ui.add_space(4.0);
                add(ui);
            });
    });
}

/// 与保存按钮共用：返回第一个无法解析的热键，保持原有校验规则。
fn validate_hotkeys(view: &SettingsView) -> Option<String> {
    [
        &view.capture_hotkey,
        &view.repeat_hotkey,
        &view.pin_hotkey,
        &view.toggle_pins_hotkey,
        &view.fullscreen_hotkey,
        &view.settings_hotkey,
    ]
    .into_iter()
    .find(|value| jta_rust_platform::KeyCombo::parse(value).is_none())
    .cloned()
}
