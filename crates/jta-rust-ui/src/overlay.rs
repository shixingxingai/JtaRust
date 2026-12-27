//! 截图覆盖层（M2：wgpu + egui）。
//!
//! 职责：把冻结帧铺满虚拟桌面、压暗、画选区与放大镜、显示尺寸/色值标签与工具栏，
//! 返回用户在 `ScreenSpace` 里选的矩形（或「另存为」请求）。
//! 不负责抓屏（`jta-rust-win`）、不负责落盘（`jta-rust-app`），也不做标注（M3）。
//!
//! **渲染链路**（§8.5）：wgpu surface + `egui_wgpu::Renderer`。冻结帧作为一张纹理铺满，
//! 压暗 / 边框 / 准星 / 放大镜 / 文字全部由 egui 绘制，标注图元同样走 egui，
//! 不需要为单一工具再维护一套 shader。
//!
//! 文字依赖字体：默认 egui 字体不含中文，`jta-rust-app` 会把系统字体（SimHei）传进来；
//! 拿不到时工具栏退回英文，功能不受影响。

use std::num::NonZeroU32;
use std::sync::Arc;

use anyhow::{Context, Result};
use egui::{Color32, FontId, Rect, TextureOptions, pos2, vec2};
use jta_rust_platform::CapturedFrame;
use raw_window_handle::HasWindowHandle;
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{CursorIcon, Window, WindowLevel};

use jta_rust_core::annotation::{
    AnnotationDoc, PALETTE_12, RECENT_COLORS_MAX, Shape, ShapeId, ShapeKind, ShapeStyle, Tool,
    arrow_head, push_recent_color, shape_from_drag, smooth_points, text_bounds,
};
use jta_rust_core::geom::{PhysicalPoint, PhysicalRect};
use jta_rust_core::i18n::{Key as I18nKey, tr};

/// 色值复制回调：平台能力由 app 注入。
pub type TextSink = Arc<dyn Fn(&str) + Send + Sync>;
/// 窗口命中回调（ScreenSpace），用于 CAP-05 的悬停高亮。
pub type WindowSink = Arc<dyn Fn(PhysicalPoint) -> Option<PhysicalRect> + Send + Sync>;
/// IME 候选框定位回调（物理像素）。CLI 没有窗口句柄时用它兜底。
pub type ImeSink = Arc<dyn Fn(i32, i32) + Send + Sync>;

/// 覆盖层窗口的平台侧钩子。
///
/// UI 不碰原生句柄：创建窗口后把 `RawWindowHandle` 交给 app，
/// 由 app 用 `jta-rust-win` 绑成 `WinWindow`，IME 定位再回调过来。
pub trait OverlayWindowHost: Send + Sync {
    fn attach(&self, handle: raw_window_handle::RawWindowHandle)
    -> std::result::Result<(), String>;
    fn set_ime_position(&self, x: i32, y: i32);
    /// 窗口显示后回调：winit 的 `set_visible(true)` 会用自身缓存的 flags 重写
    /// `GWL_EXSTYLE`，把平台层写过的 `WS_EX_TOOLWINDOW` 冲掉（还带回
    /// `WS_EX_APPWINDOW`），表现为每次打开覆盖层任务栏按钮闪一下。平台层在这里
    /// 只写回样式位（不触发整窗重绘）。
    fn after_show(&self) {}
    /// 单次 `SetWindowPos` 同时设置位置与尺寸；返回 `false` 时调用方回退 winit API。
    fn set_bounds(&self, _x: i32, _y: i32, _width: u32, _height: u32) -> bool {
        false
    }
}

/// 覆盖层可配置项。字体为空时用英文标签，不让中文变豆腐块。
#[derive(Clone)]
pub struct OverlayOptions {
    /// TrueType 字体字节（`jta-rust-app` 从系统字体读取）。
    /// 进程级只读切片：各 egui `Context` 用 `FontData::from_static` 借用，不重复拷贝。
    pub font: Option<&'static [u8]>,
    /// 标注默认样式（§9.6 `[annotate]`）。
    pub color: [u8; 3],
    pub width: u32,
    /// 放大镜倍率（§9.6 `capture.magnifier_zoom`，默认 8）。
    pub magnifier_zoom: u8,
    /// 回车是否自动复制（§9.6 `capture.auto_copy_on_enter`）。
    pub auto_copy_on_enter: bool,
    /// 文字默认字号（§9.6 `annotate.font_size`）。
    pub font_size: f32,
    /// 最近使用颜色（ANN-09），来自配置 `[annotate] recent_colors`。
    pub recent_colors: Vec<[u8; 3]>,
    /// 重复上次区域（CAP-07）：覆盖层打开时直接带出这个选区（`ScreenSpace`），
    /// 用户仍可微调或重新框选，而不是绕过覆盖层直接复制。
    pub preselect: Option<PhysicalRect>,
    /// `C` 复制色值：平台能力由 app 注入，UI 不直接碰剪贴板。
    pub copy_text: Option<TextSink>,
    /// 窗口级命中（CAP-05）：返回光标下窗口的 ScreenSpace 矩形。
    pub window_at: Option<WindowSink>,
    /// IME 候选框定位（R1 的降级方案，§7.3 `WindowExt::set_ime_position`）。
    pub ime_position: Option<ImeSink>,
    /// 平台窗口钩子：绑定句柄 + 把 IME 候选框挪到文字图元旁（ANN-03）。
    pub host: Option<Arc<dyn OverlayWindowHost>>,
}

impl Default for OverlayOptions {
    fn default() -> Self {
        Self {
            font: None,
            color: [0, 0, 0],
            width: 3,
            magnifier_zoom: 8,
            auto_copy_on_enter: true,
            font_size: 18.0,
            recent_colors: Vec::new(),
            preselect: None,
            copy_text: None,
            window_at: None,
            ime_position: None,
            host: None,
        }
    }
}

impl OverlayOptions {
    pub fn with_style(mut self, color: [u8; 3], width: u32) -> Self {
        self.color = color;
        self.width = width;
        self
    }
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

/// 一次覆盖层的产出：选区 + 该次标注的矢量文档。矩形都是 `ScreenSpace`。
#[derive(Debug, Clone)]
pub struct CaptureResult {
    pub rect: PhysicalRect,
    pub doc: AnnotationDoc,
    /// 本次使用的样式（颜色/线宽），供 app 写回 `[annotate]` 的最近颜色与默认线宽。
    pub style: ShapeStyle,
}

/// 一次覆盖层的结局。
#[derive(Debug, Clone)]
pub enum Outcome {
    Cancelled,
    /// 复制到剪贴板。
    Selected(CaptureResult),
    /// 另存为（OUT-02）：由调用方决定目录与编码格式。
    Save(CaptureResult),
    /// 直接贴图（PIN-02，Ctrl+T）：调用方负责光栅化并创建贴图窗口。
    Pin(CaptureResult),
    /// 滚动长截图（Ctrl+L）：调用方保留选区并启动自动滚动采集。
    LongCapture(CaptureResult),
}

/// 未选区压暗：egui/wgpu 在线性空间混合，sRGB 下 alpha=210 才得到约 45% 原亮度（§9.2）。
const DIM_ALPHA: u8 = 210;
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
const TOOLBAR_ESTIMATE: (f32, f32) = (640.0, 112.0);
/// 放大镜：光标周围 15×15 像素、8× 放大（§9.2 的 8×8 邻域放大 8× 的落地版）。
const MAG_HALF: i32 = 7;
#[cfg(test)]
const MAG_SCALE: i32 = 8;
const MAG_MARGIN: i32 = 16;
#[cfg(test)]
const MAG_SPAN: i32 = (MAG_HALF * 2 + 1) * MAG_SCALE;

/// 进程级 GPU 上下文。适配器枚举实测 260~270 ms（DX12），绝不能落在热键路径上：
/// GUI 启动时 `prewarm_gpu()`，第一次截图直接复用（§9.1 的预创建思路）。
#[derive(Clone)]
pub(crate) struct GpuContext {
    pub(crate) instance: wgpu::Instance,
    pub(crate) adapter: wgpu::Adapter,
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
}

/// 冻结帧纹理的一块。三屏 4K 可能宽 11520，超过单张纹理上限时按列切开。
struct FrameChunk {
    handle: egui::TextureHandle,
    offset_x: u32,
    width: u32,
    height: u32,
}

fn gpu_slot() -> &'static std::sync::Mutex<Option<GpuContext>> {
    static GPU: std::sync::OnceLock<std::sync::Mutex<Option<GpuContext>>> =
        std::sync::OnceLock::new();
    GPU.get_or_init(|| std::sync::Mutex::new(None))
}

fn create_gpu() -> Option<GpuContext> {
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
    // 用适配器实际支持的纹理上限，而不是 `Limits::default()` 的 8192：
    // 三屏 4K 虚拟桌面宽 11520，默认限制会让冻结帧上传直接失败（§9.2）。
    let limits = adapter.limits();
    let (device, queue) = pollster::block_on(adapter.request_device(
        &wgpu::DeviceDescriptor {
            label: Some("jta-rust-overlay"),
            required_features: wgpu::Features::empty(),
            required_limits: limits,
            memory_hints: wgpu::MemoryHints::MemoryUsage,
        },
        None,
    ))
    .ok()?;
    let info = adapter.get_info();
    tracing::info!(
        backend = ?info.backend,
        adapter = %info.name,
        vendor = info.vendor,
        device = info.device,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "wgpu 设备预热完成"
    );
    Some(GpuContext {
        instance,
        adapter,
        device,
        queue,
    })
}

pub(crate) fn shared_gpu() -> Option<GpuContext> {
    let mut guard = gpu_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = create_gpu();
    }
    guard.clone()
}

/// 设备丢失后重建进程级 GPU 上下文（§6.3，最多 3 次由调用方控制）。
pub(crate) fn recreate_gpu() -> Option<GpuContext> {
    let mut guard = gpu_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = None;
    *guard = create_gpu();
    guard.clone()
}

/// 共享 GPU 是否已初始化。空闲回收据此决定是否需要唤醒。
pub(crate) fn has_gpu() -> bool {
    gpu_slot()
        .lock()
        .map(|guard| guard.is_some())
        .unwrap_or(false)
}

/// 释放进程级 GPU 上下文（空闲回收用）。
///
/// 调用前必须保证没有覆盖层/贴图/设置仍在渲染；它们各自持有 `Device`/`Queue`
/// 的克隆，即便静态槽位先释放也不会 UAF，但会失去共享，故只在全空闲时调用。
pub(crate) fn release_gpu() {
    let released = gpu_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
        .is_some();
    if released {
        tracing::info!("共享 GPU 上下文已释放");
    }
}

/// 后台预热 GPU（适配器 + 设备 ≈ 270 ms）。截图或 F3 贴图前调用；失败不影响功能，
/// 只是这一次会现场付这笔钱。同一时刻最多一个预热线程在跑，避免重复枚举适配器。
pub fn prewarm_gpu() {
    if has_gpu() {
        return;
    }
    static WARMING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if WARMING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("jta-rust-gpu-warm".into())
        .spawn(|| {
            let _ = shared_gpu();
            WARMING.store(false, std::sync::atomic::Ordering::Release);
        });
    if let Err(err) = spawned {
        WARMING.store(false, std::sync::atomic::Ordering::Release);
        tracing::debug!(%err, "无法创建 GPU 预热线程");
    }
}

/// CLI 一次性进程用：自带一个事件循环跑完就退出。
///
/// GUI 常驻进程不要走这里——它必须复用 `hub` 的主事件循环（winit 每进程只允许一个，
/// 且 Windows 上必须在主线程创建）。
pub fn run(frame: FrozenFrame, options: OverlayOptions) -> Result<Outcome> {
    let event_loop = EventLoop::new().context("创建覆盖层事件循环失败")?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = Overlay::new(frame, options)?;
    event_loop
        .run_app(&mut app)
        .context("覆盖层事件循环异常退出")?;
    Ok(app.outcome.unwrap_or(Outcome::Cancelled))
}

impl Overlay {
    pub(crate) fn new(frame: FrozenFrame, options: OverlayOptions) -> Result<Self> {
        let width = NonZeroU32::new(frame.width).context("冻结帧宽度为 0")?;
        let height = NonZeroU32::new(frame.height).context("冻结帧高度为 0")?;

        let autoselect = std::env::var("JTARUST_OVERLAY_AUTOSELECT")
            .ok()
            .and_then(|spec| parse_autoselect(&spec, frame.bounds()));

        let style = ShapeStyle::new(options.color, options.width.max(1));
        let mut recent = options.recent_colors.clone();
        recent.truncate(RECENT_COLORS_MAX);
        recent.retain(|color| *color != style.color);
        let preselect = options
            .preselect
            .and_then(|rect| rect.intersection(frame.bounds()))
            .filter(|rect| rect.width >= 2 && rect.height >= 2);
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
            chunks: Vec::new(),
            magnifier: None,
            magnifier_cursor: None,
            max_texture_side: 8192,
            fonts_installed: false,
            surface_lost: 0,
            rebuild_pending: false,
            active: false,
            // 首帧 present 之前保持窗口隐藏，避免合成器展示未初始化的 surface。
            pending_show: false,
            held: false,
            cursor: (0, 0),
            selection: preselect,
            hover_window: None,
            drag: None,
            armed_tool: None,
            doc: AnnotationDoc::new(),
            doc_version: 0,
            style,
            recent,
            draw: None,
            text_editor: None,
            ime_composing: false,
            ime_preedit: String::new(),
            text_editor_rect: None,
            pending_text_commit: None,
            last_ime_commit: None,
            selected: None,
            shape_drag: None,
            shape_preview: None,
            last_click: None,
            modifiers: winit::keyboard::ModifiersState::empty(),
            outcome: None,
            autoselect,
            autosave: std::env::var_os("JTARUST_OVERLAY_AUTOSAVE").is_some(),
            autopin: std::env::var_os("JTARUST_OVERLAY_AUTOPIN").is_some(),
            opened: std::time::Instant::now(),
            first_frame_logged: false,
            hold: std::time::Duration::from_millis(
                std::env::var("JTARUST_OVERLAY_HOLD_MS")
                    .ok()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0),
            ),
        };

        // 无人值守验收钩子：自动往选区里放一个矢量图元，
        // 用来确认「覆盖层标注 → CPU 光栅化 → 剪贴板/落盘」整条链路。
        if std::env::var_os("JTARUST_OVERLAY_AUTOANNOTATE").is_some()
            && let Some(rect) = app.autoselect
            && let Some(inner) = rect.inset(8)
        {
            let style = ShapeStyle::new([0xFF, 0x00, 0x00], 4);
            app.doc.add(Shape {
                id: jta_rust_core::annotation::ShapeId(0),
                kind: ShapeKind::Rect,
                style,
                bounds: inner,
            });
            app.doc_version = 1;
        }
        Ok(app)
    }
}

pub(crate) struct Overlay {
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
    /// 冻结帧可能被切成多块（超纹理上限时）。
    chunks: Vec<FrameChunk>,
    /// 放大镜用 CPU 采样后的小纹理，避免跨块 UV 取样。
    magnifier: Option<egui::TextureHandle>,
    magnifier_cursor: Option<(i32, i32)>,
    max_texture_side: u32,
    fonts_installed: bool,
    /// 连续 `SurfaceError::Lost/Outdated` 次数；达到 3 次重建 GPU（§6.3）。
    surface_lost: u32,
    rebuild_pending: bool,
    /// 预创建后是否正在使用（窗口可见）。
    active: bool,
    /// 等待首帧 present 后再 `set_visible(true)`（消除 F1 打开瞬间的白闪/黑闪）。
    pending_show: bool,
    /// 「贴图」路径交接期间保持最后一帧可见，但不再接收输入/重绘。
    held: bool,
    cursor: (i32, i32),
    selection: Option<PhysicalRect>,
    /// 光标下窗口（FrameSpace），CAP-05 悬停高亮。
    hover_window: Option<PhysicalRect>,
    drag: Option<Drag>,
    /// 当前挂载的标注工具；`None` 时保留 M2 的选区拖动行为。
    armed_tool: Option<Tool>,
    doc: AnnotationDoc,
    doc_version: u64,
    style: ShapeStyle,
    /// 最近使用颜色（ANN-09），只影响本次覆盖层，提交时随 `CaptureResult.style` 带回。
    recent: Vec<[u8; 3]>,
    draw: Option<DrawShape>,
    text_editor: Option<TextEditor>,
    /// 输入法正在组字（拼音候选未上屏）；此时 Enter/Esc 要先交给 IME。
    ime_composing: bool,
    /// 输入法当前组字串，绘制在文字编辑框里。
    ime_preedit: String,
    /// 文字编辑框在屏幕上的矩形（points），用于区分「点框内」和「点框外提交」。
    text_editor_rect: Option<Rect>,
    /// Enter 已按下，等输入法 Commit 写入缓冲后再真正提交。
    pending_text_commit: Option<std::time::Instant>,
    /// 最近一次输入法 Commit 时间。输入法会吃掉 Enter 的按下事件，
    /// 只在随后的抬起事件里补一次「提交」。
    last_ime_commit: Option<std::time::Instant>,
    /// 图元选中（ANN-08）：选中后显示 8 控制点，可拖动/缩放/Delete 删除。
    selected: Option<ShapeId>,
    /// 拖动/缩放中的预览，松手才写一次 `Modify`，避免每帧污染撤销栈。
    shape_drag: Option<ShapeDrag>,
    shape_preview: Option<Shape>,
    /// 双击判定（时间 + 位置），只在选区内点击时用。
    last_click: Option<(std::time::Instant, (i32, i32))>,
    modifiers: winit::keyboard::ModifiersState,
    outcome: Option<Outcome>,
    /// 自动选区（只给自动化验证用，正常运行时为 `None`）。
    autoselect: Option<PhysicalRect>,
    /// 自动选区后直接走「另存为」（`JTARUST_OVERLAY_AUTOSAVE`，用于无人值守验证 OUT-02）。
    autosave: bool,
    /// 自动选区后直接走「贴图」（`JTARUST_OVERLAY_AUTOPIN`，用于验证贴图与选区像素对齐）。
    autopin: bool,
    opened: std::time::Instant,
    first_frame_logged: bool,
    /// 自动选区前的停留时间（`JTARUST_OVERLAY_HOLD_MS`），用于人工确认渲染效果。
    hold: std::time::Duration,
}

impl Overlay {
    pub(crate) fn window_id(&self) -> Option<winit::window::WindowId> {
        self.window.as_ref().map(|window| window.id())
    }

    /// 创建覆盖层窗口并初始化 GPU。失败交给调用方转成托盘提示。
    pub(crate) fn open(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        self.open_inner(event_loop, true)
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active
    }

    /// 「贴图」提交后保持最后一帧可见，等新贴图首帧上屏后再隐藏。
    pub(crate) fn hold_for_pin(&mut self) {
        self.held = true;
    }

    /// 首帧先渲染到隐藏窗口，成功 present 后再显示。
    ///
    /// 覆盖层是一整块置顶窗口；如果在首帧之前就映射，DWM 会先合成一次
    /// 尚未初始化的 surface（白屏/黑屏），用户按下 F1 时会看到闪屏。
    fn present_first_frame_and_show(&mut self, window: &Arc<Window>) {
        self.pending_show = true;
        // 首帧取 surface 失败（窗口尺寸尚未生效等）时先在隐藏状态重试，
        // 尽量不让 DWM 合成到未初始化的 surface。
        for _ in 0..3 {
            self.render();
            if !self.pending_show {
                return;
            }
        }
        // 仍失败才兜底显示，并靠后续 RedrawRequested 重试，避免永久隐藏。
        self.pending_show = false;
        self.show_mapped(window);
        window.request_redraw();
    }

    /// 映射已 present 首帧的窗口：显示后立刻补回被 winit 冲掉的扩展样式，
    /// 再争取键盘焦点（覆盖层需要焦点才能收 Esc/Enter 与工具键）。
    fn show_mapped(&self, window: &Arc<Window>) {
        window.set_visible(true);
        if let Some(host) = self.options.host.as_ref() {
            host.after_show();
        }
        window.focus_window();
    }

    fn open_inner(&mut self, event_loop: &ActiveEventLoop, visible: bool) -> Result<()> {
        if self.window.is_some() {
            if visible {
                if let Some(window) = self.window.clone() {
                    self.present_first_frame_and_show(&window);
                }
                self.active = true;
            }
            return Ok(());
        }

        let attributes = Window::default_attributes()
            .with_title("JtaRust")
            .with_decorations(false)
            .with_resizable(false)
            .with_transparent(false)
            // 始终先隐藏创建：等首帧渲染完成再映射，避免未初始化 surface 的白闪。
            .with_visible(false)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_position(PhysicalPosition::new(
                self.frame.origin_x,
                self.frame.origin_y,
            ))
            .with_inner_size(PhysicalSize::new(self.frame.width, self.frame.height));

        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .context("创建覆盖层窗口失败")?,
        );
        window.set_cursor(CursorIcon::Crosshair);
        window.set_cursor_visible(true);
        // IME 只在文字编辑期间开启：否则 Q/W/E… 这些工具快捷键会被输入法吃掉。
        window.set_ime_allowed(false);
        if let Some(host) = self.options.host.as_ref()
            && let Ok(handle) = window.window_handle()
            && let Err(err) = host.attach(handle.as_raw())
        {
            tracing::debug!(%err, "覆盖层窗口句柄绑定失败（IME 定位不可用）");
        }
        self.init_gpu(&window)?;
        self.window = Some(window.clone());
        self.active = visible;
        if visible {
            // 覆盖层需要键盘焦点才能收到 Esc/Enter、工具键和 IME；首帧上屏后再置前，
            // 关闭后系统会把焦点还给原来的前台窗口。
            self.present_first_frame_and_show(&window);
        }
        Ok(())
    }

    /// 复用预创建窗口进入一次截图。必须在 `open`/`prewarm` 之后调用。
    pub(crate) fn reactivate(&mut self, frame: FrozenFrame, options: OverlayOptions) -> Result<()> {
        let width = NonZeroU32::new(frame.width).context("冻结帧宽度为 0")?;
        let height = NonZeroU32::new(frame.height).context("冻结帧高度为 0")?;
        let autoselect = std::env::var("JTARUST_OVERLAY_AUTOSELECT")
            .ok()
            .and_then(|spec| parse_autoselect(&spec, frame.bounds()));

        self.frame = frame;
        self.options = options;
        self.size = (width, height);
        self.autoselect = autoselect;
        self.autosave = std::env::var_os("JTARUST_OVERLAY_AUTOSAVE").is_some();
        self.autopin = std::env::var_os("JTARUST_OVERLAY_AUTOPIN").is_some();
        self.selection = self
            .options
            .preselect
            .and_then(|rect| rect.intersection(self.frame.bounds()))
            .filter(|rect| rect.width >= 2 && rect.height >= 2);
        self.cursor = (0, 0);
        self.hover_window = None;
        self.drag = None;
        self.armed_tool = None;
        self.doc = AnnotationDoc::new();
        self.doc_version = 0;
        self.style = ShapeStyle::new(self.options.color, self.options.width.max(1));
        self.recent = self.options.recent_colors.clone();
        self.recent.truncate(RECENT_COLORS_MAX);
        self.recent.retain(|color| *color != self.style.color);
        self.draw = None;
        self.text_editor = None;
        self.ime_composing = false;
        self.ime_preedit.clear();
        self.text_editor_rect = None;
        self.pending_text_commit = None;
        self.last_ime_commit = None;
        self.selected = None;
        self.shape_drag = None;
        self.shape_preview = None;
        self.last_click = None;
        self.outcome = None;
        self.chunks.clear();
        self.magnifier = None;
        self.magnifier_cursor = None;
        self.opened = std::time::Instant::now();
        self.first_frame_logged = false;
        self.held = false;
        if self.options.font.is_some() && !self.fonts_installed {
            self.install_fonts();
            self.fonts_installed = true;
        }
        if let Some(window) = self.window.clone() {
            window.set_outer_position(PhysicalPosition::new(
                self.frame.origin_x,
                self.frame.origin_y,
            ));
            let _ = window.request_inner_size(PhysicalSize::new(width.get(), height.get()));
            self.resize(width.get(), height.get());
            window.set_ime_allowed(false);
            // 保持在隐藏状态渲染首帧：冻结帧纹理上传 + present 完成后再显示，
            // 避免窗口先映射成上一帧/空白 surface 造成闪屏。active 必须先置 true，
            // 保证首轮 render_inner 不会被非活跃保护拦截。
            self.active = true;
            self.present_first_frame_and_show(&window);
        }
        Ok(())
    }

    /// 一次截图结束后释放冻结帧/纹理，但保留窗口、交换链尺寸与管线给下一次热键（§8.3）。
    pub(crate) fn deactivate(&mut self) {
        // 先置非活跃，阻止隐藏过程中到达的 WM_SIZE/RedrawRequested 把交换链改成别的尺寸。
        self.active = false;
        self.pending_show = false;
        self.held = false;
        if let Some(window) = self.window.as_ref() {
            window.set_visible(false);
        }
        // 不再 request_inner_size(1×1) 和 surface.configure(1×1)：复用时若分辨率不变，
        // 交换链尺寸保持原样，下一次截图零次 ResizeBuffers，避免 DWM 反复重建交换链闪屏。
        self.chunks.clear();
        self.magnifier = None;
        self.magnifier_cursor = None;
        self.doc = AnnotationDoc::new();
        self.selected = None;
        self.selection = None;
        self.hover_window = None;
        self.drag = None;
        self.draw = None;
        self.text_editor = None;
        self.outcome = None;
        self.autoselect = None;
        self.frame = FrozenFrame::new(1, 1, 0, 0, Arc::from(vec![0u8; 4].into_boxed_slice()));
        self.size = (NonZeroU32::MIN, NonZeroU32::MIN);
    }

    /// 处理一个窗口事件；返回 `true` 表示本次截图已有结局（`outcome` 非空）。
    pub(crate) fn handle_event(&mut self, event: WindowEvent) -> bool {
        // 非活跃（已隐藏待复用）窗口不处理输入/尺寸/重绘事件。
        if !self.active {
            return false;
        }
        // 贴图交接期间只保留画面，不再处理输入，避免覆盖层状态被二次修改。
        if self.held {
            return false;
        }
        // egui 先吃事件：点在工具栏上时不能再当成「拉选区」。
        let consumed = self.forward_to_egui(&event);
        if matches!(event, WindowEvent::MouseInput { .. }) {
            tracing::trace!(
                ?event,
                consumed,
                over_toolbar = self.pointer_over_toolbar(),
                "覆盖层鼠标按键"
            );
        }

        match event {
            WindowEvent::CloseRequested => self.finish(Outcome::Cancelled),
            WindowEvent::Resized(raw_size) if raw_size.width > 0 && raw_size.height > 0 => {
                // 以窗口实际客户区为准：事件可能因缓冲而滞后（DPI 切换后已拉回冻结帧矩形）。
                let actual = self
                    .window
                    .as_ref()
                    .map(|window| window.inner_size())
                    .unwrap_or(raw_size);
                let size = if actual.width > 0 && actual.height > 0 {
                    actual
                } else {
                    raw_size
                };
                self.resize(size.width, size.height);
                // DPI 切换时 winit 会把窗口挪到 OS 建议位置；覆盖层必须始终铺满冻结帧矩形。
                self.ensure_frame_bounds();
            }
            WindowEvent::ScaleFactorChanged {
                mut inner_size_writer,
                ..
            } => {
                // winit 默认按 DPI 比重改窗口物理尺寸；覆盖层按物理像素 1:1 铺冻结帧，
                // 保持尺寸不变，只让 egui 的 pixels_per_point 随事件更新即可。
                let _ = inner_size_writer.request_inner_size(PhysicalSize::new(
                    self.frame.width.max(1),
                    self.frame.height.max(1),
                ));
                // 覆盖层显示期间事件若被缓冲，winit 已按建议矩形挪过窗口：同步拉回。
                self.ensure_frame_bounds();
                if self.active {
                    self.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                // 先画，再判断自动选区——顺序反了会让调试用的停留期显示一片白。
                self.render();

                if let Some(rect) = self.autoselect {
                    if self.opened.elapsed() >= self.hold {
                        self.autoselect = None;
                        let result = CaptureResult {
                            rect,
                            doc: self.doc.clone(),
                            style: self.style,
                        };
                        let outcome = if self.autosave {
                            Outcome::Save(result)
                        } else if self.autopin {
                            Outcome::Pin(result)
                        } else {
                            Outcome::Selected(result)
                        };
                        self.finish(outcome);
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
                // CAP-05：没有选区/工具/拖拽时，跟随光标高亮窗口。
                self.hover_window = if self.selection.is_none()
                    && self.armed_tool.is_none()
                    && self.drag.is_none()
                    && self.text_editor.is_none()
                {
                    let screen_point = PhysicalPoint::new(
                        self.frame.origin_x + self.cursor.0,
                        self.frame.origin_y + self.cursor.1,
                    );
                    self.options
                        .window_at
                        .as_ref()
                        .and_then(|callback| callback(screen_point))
                        .and_then(|rect| rect.intersection(self.frame.bounds()))
                        .map(|rect| rect.offset(-self.frame.origin_x, -self.frame.origin_y))
                } else {
                    None
                };
                if let Some(draw) = self.draw.as_mut() {
                    // 画笔/荧光笔采样去抖：距离不足 2px 不追加，避免折线抖动。
                    let last = draw.points.last().copied().unwrap_or(PhysicalPoint::ORIGIN);
                    let current = PhysicalPoint::new(self.cursor.0, self.cursor.1);
                    if (last.x - current.x).abs() + (last.y - current.y).abs() >= 2 {
                        draw.points.push(current);
                    }
                }
                if let Some(active) = self.shape_drag.clone() {
                    let preview = match active {
                        ShapeDrag::Move { grab, original, .. } => {
                            let mut moved = original;
                            moved.translate(self.cursor.0 - grab.0, self.cursor.1 - grab.1);
                            moved
                        }
                        ShapeDrag::Resize {
                            handle, original, ..
                        } => {
                            let target = resized_rect(original.bounds, handle, self.cursor);
                            let mut scaled = original;
                            scaled.scale_to(target);
                            scaled
                        }
                    };
                    self.shape_preview = Some(preview);
                }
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
                    Some(Drag::Resize { handle, original }) => {
                        let resized = resized_rect(original, handle, self.cursor);
                        self.selection = Some(clamp_resized(resized, self.size));
                    }
                    None => {}
                }
                if self.text_editor.is_some() {
                    self.move_ime();
                }
                self.update_cursor();
                self.request_redraw();
            }
            WindowEvent::Ime(ime) => {
                // egui 不再接管文字输入（没有 TextEdit）；这里直接维护文本缓冲，
                // 输入法上屏时追加到编辑器，候选串单独保存用于绘制。
                match &ime {
                    winit::event::Ime::Preedit(text, _) => {
                        // Windows 拼音用 `'` 分隔音节；编辑框里显示成 a'b'c 很怪，
                        // 去掉分隔符，组字本身仍由系统候选窗负责。
                        self.ime_preedit = text.replace('\'', "");
                        self.ime_composing = !self.ime_preedit.is_empty();
                    }
                    winit::event::Ime::Commit(text) => {
                        if let Some(editor) = self.text_editor.as_mut() {
                            editor.value.push_str(text);
                        }
                        self.ime_preedit.clear();
                        self.ime_composing = false;
                        // 输入法提交完通常还会送来 Enter 的抬起事件；记下时间，
                        // 让这次 Enter 直接完成标注，而不是要求用户再按一次。
                        self.last_ime_commit = Some(std::time::Instant::now());
                    }
                    winit::event::Ime::Disabled => {
                        self.ime_preedit.clear();
                        self.ime_composing = false;
                    }
                    winit::event::Ime::Enabled => {}
                }
                tracing::trace!(?ime, composing = self.ime_composing, "覆盖层输入法事件");
                self.move_ime();
                self.request_redraw();
            }
            WindowEvent::MouseInput { state, button, .. } if !self.pointer_over_toolbar() => {
                // 工具条、文字编辑框等 egui 控件已经消费了这次点击：
                // 不能再走选区/提交逻辑，否则点进文本框会把编辑框关掉。
                if consumed {
                    return false;
                }
                let point = self.cursor;
                if self.text_editor.is_some()
                    && self.text_editor_rect.is_some_and(|rect| {
                        let ppp = self
                            .window
                            .as_ref()
                            .map(|window| window.scale_factor() as f32)
                            .unwrap_or(1.0);
                        rect.contains(pos2(point.0 as f32 / ppp, point.1 as f32 / ppp))
                    })
                {
                    return false;
                }
                match (button, state) {
                    (MouseButton::Left, ElementState::Pressed) => {
                        if self.text_editor.is_some() {
                            // 点编辑器外即提交文字图元。
                            self.pending_text_commit = None;
                            self.ime_preedit.clear();
                            self.ime_composing = false;
                            self.commit_text_editor();
                            self.request_redraw();
                            return false;
                        }
                        if let Some(tool) = self.armed_tool {
                            match tool {
                                Tool::Eraser => {
                                    if let Some(id) =
                                        self.doc.hit_test(PhysicalPoint::new(point.0, point.1), 4)
                                        && self.doc.remove(id)
                                    {
                                        self.bump_doc_version();
                                    }
                                    return self.outcome.is_some();
                                }
                                Tool::Text => {
                                    tracing::trace!(
                                        x = point.0,
                                        y = point.1,
                                        "文字工具：打开编辑器"
                                    );
                                    self.text_editor = Some(TextEditor {
                                        origin: point,
                                        value: String::new(),
                                        shape: None,
                                    });
                                    self.ime_preedit.clear();
                                    self.ime_composing = false;
                                    self.pending_text_commit = None;
                                    if let Some(window) = self.window.as_ref() {
                                        window.set_ime_allowed(true);
                                    }
                                    if let Some(host) = self.options.host.as_ref() {
                                        host.set_ime_position(point.0, point.1);
                                    }
                                    self.request_redraw();
                                    return self.outcome.is_some();
                                }
                                _ => {
                                    self.draw = Some(DrawShape {
                                        tool,
                                        start: point,
                                        points: vec![PhysicalPoint::new(point.0, point.1)],
                                    });
                                    return self.outcome.is_some();
                                }
                            }
                        }
                        // CAP-05：点中高亮窗口即选中它，后续可微调/Enter 提交。
                        if self.selection.is_none()
                            && self.armed_tool.is_none()
                            && let Some(hover) = self.hover_window.take()
                        {
                            self.selection = Some(hover);
                            self.selected = None;
                            self.request_redraw();
                            return self.outcome.is_some();
                        }
                        // 选区边框优先响应缩放：没有选中标注图元时，8 个控制点
                        // 直接调整截图大小，而不是重新拉一个选区。
                        if self.selected.is_none()
                            && self.armed_tool.is_none()
                            && let Some(selection) = self.selection
                            && let Some(handle) = handle_at(selection, point, 8)
                        {
                            self.drag = Some(Drag::Resize {
                                handle,
                                original: selection,
                            });
                            return self.outcome.is_some();
                        }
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
                                // 双击文字图元 = 二次编辑（ANN-03）；双击空白处仍是提交。
                                if let Some(id) =
                                    self.doc.hit_test(PhysicalPoint::new(point.0, point.1), 4)
                                    && self.open_text_editor(Some(id))
                                {
                                    return self.outcome.is_some();
                                }
                                self.finish_with(self.selection_screen(), Outcome::Selected);
                                return self.outcome.is_some();
                            }
                            // 先判 8 控制点，再判图元命中（ANN-08）。
                            if let Some(id) = self.selected
                                && let Some(shape) = self
                                    .doc
                                    .shapes()
                                    .iter()
                                    .find(|shape| shape.id == id)
                                    .cloned()
                                && let Some(handle) = handle_at(shape.bounds, point, 7)
                            {
                                self.shape_drag = Some(ShapeDrag::Resize {
                                    id,
                                    handle,
                                    original: shape,
                                });
                                self.shape_preview = None;
                                return self.outcome.is_some();
                            }
                            if let Some(id) =
                                self.doc.hit_test(PhysicalPoint::new(point.0, point.1), 4)
                                && let Some(shape) = self
                                    .doc
                                    .shapes()
                                    .iter()
                                    .find(|shape| shape.id == id)
                                    .cloned()
                            {
                                self.selected = Some(id);
                                self.shape_drag = Some(ShapeDrag::Move {
                                    id,
                                    grab: point,
                                    original: shape,
                                });
                                self.shape_preview = None;
                                self.request_redraw();
                                return self.outcome.is_some();
                            }
                            self.selected = None;
                            self.drag = Some(Drag::Move { grab: point });
                        } else {
                            self.selection = None;
                            self.selected = None;
                            self.drag = Some(Drag::Create { anchor: point });
                        }
                    }
                    (MouseButton::Left, ElementState::Released) => {
                        if let (Some(active), Some(preview)) =
                            (self.shape_drag.take(), self.shape_preview.take())
                        {
                            let id = match &active {
                                ShapeDrag::Move { id, .. } | ShapeDrag::Resize { id, .. } => *id,
                            };
                            let changed = match &active {
                                ShapeDrag::Move { original, .. }
                                | ShapeDrag::Resize { original, .. } => *original != preview,
                            };
                            if changed && self.doc.modify(id, preview) {
                                self.bump_doc_version();
                            } else {
                                self.request_redraw();
                            }
                        }
                        if self
                            .draw
                            .take()
                            .is_some_and(|draw| self.finish_draw(draw, point))
                        {
                            self.bump_doc_version();
                        }
                        // 松手只结束拖拽：选区留着让用户微调，Enter / 双击才提交（§4.4）。
                        if matches!(self.drag, Some(Drag::Create { .. })) {
                            let tiny = self
                                .selection
                                .is_none_or(|rect| rect.width < 2 || rect.height < 2);
                            if tiny {
                                self.finish(Outcome::Cancelled);
                                return self.outcome.is_some();
                            }
                        }
                        self.drag = None;
                    }
                    (MouseButton::Right, ElementState::Pressed) => {
                        if self.armed_tool.is_some() {
                            self.armed_tool = None;
                            self.draw = None;
                            self.request_redraw();
                        } else {
                            self.finish(Outcome::Cancelled);
                        }
                    }
                    _ => {}
                }
            }
            WindowEvent::KeyboardInput { event, .. } if !consumed || self.text_editor.is_some() => {
                tracing::trace!(key = ?event.logical_key, consumed, "覆盖层按键");
                let pressed = event.state.is_pressed();
                let shift = self.modifiers.shift_key();
                let control = self.modifiers.control_key();
                let step = if shift { 10 } else { 1 };

                // 文字编辑态：自己维护缓冲，避免 egui TextEdit 焦点/IME 状态
                // 在覆盖层这种非普通窗口中丢事件。
                if self.text_editor.is_some() {
                    let composing = self.ime_composing;
                    let value_len = self
                        .text_editor
                        .as_ref()
                        .map(|editor| editor.value.len())
                        .unwrap_or(0);
                    tracing::trace!(?event.logical_key, pressed, composing, value_len, "文字编辑框按键");
                    let mut cancel = false;
                    if let Some(editor) = self.text_editor.as_mut() {
                        match &event.logical_key {
                            Key::Named(NamedKey::Escape) if pressed && !self.ime_composing => {
                                cancel = true;
                            }
                            Key::Named(NamedKey::Enter) if pressed => {
                                // 输入法仍在拼写时先等它提交；80ms 后若还没收到
                                // Commit，就把 preedit 当作正文兜底提交。
                                self.pending_text_commit = Some(std::time::Instant::now());
                            }
                            Key::Named(NamedKey::Enter)
                                if !pressed
                                    && self.pending_text_commit.is_none()
                                    && self.last_ime_commit.is_some_and(|at| {
                                        at.elapsed() < std::time::Duration::from_millis(250)
                                    }) =>
                            {
                                // 输入法把 Enter 按下吃掉用于 Commit，只留下抬起；
                                // 这次抬起也视为「完成」。
                                self.pending_text_commit = Some(std::time::Instant::now());
                            }
                            Key::Named(NamedKey::Backspace) if pressed => {
                                editor.value.pop();
                            }
                            Key::Character(text) if pressed && !control && !self.ime_composing => {
                                editor.value.push_str(text);
                            }
                            _ => {}
                        }
                    }
                    if cancel {
                        self.text_editor = None;
                        self.pending_text_commit = None;
                        self.ime_preedit.clear();
                        self.ime_composing = false;
                        if let Some(window) = self.window.as_ref() {
                            window.set_ime_allowed(false);
                        }
                    }
                    self.request_redraw();
                    return self.outcome.is_some();
                }

                // 选中图元的键盘操作（ANN-08）：Delete 删除，方向键微调，Esc 先取消选中。
                if let Some(id) = self.selected {
                    match &event.logical_key {
                        // 规格书 §4.4：Esc 是「整批丢弃标注」层级，不先走“取消选中”。
                        // 选中态下的 Delete/Backspace 仍只删除当前图元。
                        Key::Named(NamedKey::Delete | NamedKey::Backspace) if pressed => {
                            self.doc.remove(id);
                            self.selected = None;
                            self.bump_doc_version();
                            return self.outcome.is_some();
                        }
                        Key::Named(NamedKey::ArrowLeft)
                        | Key::Named(NamedKey::ArrowRight)
                        | Key::Named(NamedKey::ArrowUp)
                        | Key::Named(NamedKey::ArrowDown)
                            if pressed && self.armed_tool.is_none() =>
                        {
                            let (dx, dy) = match event.logical_key {
                                Key::Named(NamedKey::ArrowLeft) => (-step, 0),
                                Key::Named(NamedKey::ArrowRight) => (step, 0),
                                Key::Named(NamedKey::ArrowUp) => (0, -step),
                                _ => (0, step),
                            };
                            if let Some(shape) = self
                                .doc
                                .shapes()
                                .iter()
                                .find(|shape| shape.id == id)
                                .cloned()
                            {
                                let mut moved = shape;
                                moved.translate(dx, dy);
                                if self.doc.modify(id, moved) {
                                    self.bump_doc_version();
                                }
                            }
                            return self.outcome.is_some();
                        }
                        _ => {}
                    }
                }

                match &event.logical_key {
                    Key::Named(NamedKey::Escape) if pressed => {
                        match esc_action(!self.doc.is_empty(), self.selection.is_some()) {
                            EscAction::DiscardAnnotations => {
                                // §4.4：Esc 整批丢弃标注（一次），保留选区、回到框选。
                                self.doc.clear();
                                self.selected = None;
                                self.shape_drag = None;
                                self.shape_preview = None;
                                self.armed_tool = None;
                                self.draw = None;
                                self.bump_doc_version();
                            }
                            EscAction::DiscardSelection => {
                                // §4.4：无图元时丢弃选区、回到框选；覆盖层保持打开。
                                self.selection = None;
                                self.selected = None;
                                self.shape_drag = None;
                                self.shape_preview = None;
                                self.armed_tool = None;
                                self.draw = None;
                                self.request_redraw();
                            }
                            EscAction::CloseOverlay => self.finish(Outcome::Cancelled),
                        }
                    }
                    Key::Named(NamedKey::Enter) if pressed => {
                        if self.options.auto_copy_on_enter {
                            self.finish_with(self.selection_screen(), Outcome::Selected);
                        } else {
                            // 关闭「回车自动复制」时，Enter 只确认选区，不写剪贴板。
                            self.request_redraw();
                        }
                    }
                    Key::Named(NamedKey::Space) => {
                        // 空格按住拖动整块选区（§5.6 / CAP-04）。
                        if pressed {
                            if self.selection.is_some() && self.armed_tool.is_none() {
                                self.drag = Some(Drag::Move { grab: self.cursor });
                            }
                        } else if matches!(self.drag, Some(Drag::Move { .. })) {
                            self.drag = None;
                        }
                    }
                    Key::Named(NamedKey::ArrowLeft) if pressed && self.armed_tool.is_none() => {
                        self.move_selection(-step, 0)
                    }
                    Key::Named(NamedKey::ArrowRight) if pressed && self.armed_tool.is_none() => {
                        self.move_selection(step, 0)
                    }
                    Key::Named(NamedKey::ArrowUp) if pressed && self.armed_tool.is_none() => {
                        self.move_selection(0, -step)
                    }
                    Key::Named(NamedKey::ArrowDown) if pressed && self.armed_tool.is_none() => {
                        self.move_selection(0, step)
                    }
                    Key::Character(text) if pressed && control => {
                        let text = text.to_ascii_lowercase();
                        match text.as_str() {
                            "z" => {
                                if self.doc.undo() {
                                    self.bump_doc_version();
                                }
                            }
                            "y" => {
                                if self.doc.redo() {
                                    self.bump_doc_version();
                                }
                            }
                            "c" => {
                                self.finish_with(self.selection_screen(), Outcome::Selected);
                            }
                            "s" => {
                                self.finish_with(self.selection_screen(), Outcome::Save);
                            }
                            "t" => {
                                self.finish_with(self.selection_screen(), Outcome::Pin);
                            }
                            "l" => {
                                self.finish_with(self.selection_screen(), Outcome::LongCapture);
                            }
                            "a" if shift => self.select_monitor(),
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
                    Key::Character(text) if pressed && text.chars().count() == 1 => {
                        let key = text.chars().next().unwrap_or('\0');
                        match key {
                            '[' => {
                                self.style.width = self.style.width.saturating_sub(1).max(1);
                            }
                            ']' => {
                                self.style.width = (self.style.width + 1).min(20);
                            }
                            'c' => {
                                if let (Some(color), Some(callback)) = (
                                    self.frame.pixel_at(self.cursor.0, self.cursor.1),
                                    self.options.copy_text.as_ref(),
                                ) {
                                    callback(&format!(
                                        "#{:02X}{:02X}{:02X}",
                                        color.r(),
                                        color.g(),
                                        color.b()
                                    ));
                                }
                            }
                            _ => {
                                self.armed_tool = Tool::from_key(key);
                                self.draw = None;
                            }
                        }
                        self.request_redraw();
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        self.outcome.is_some()
    }

    /// 返回 `true` 表示覆盖层已结束，调用方可以取 outcome 并销毁窗口。
    pub(crate) fn tick(&mut self) -> bool {
        if !self.active {
            return false;
        }
        if self.outcome.is_some() {
            return true;
        }
        if self.held {
            return false;
        }
        // 只在 egui 真的要下一帧时重绘（悬停动画等），别把覆盖层做成 60fps 常亮。
        if self.egui.has_requested_repaint()
            && let Some(window) = self.window.as_ref()
        {
            window.request_redraw();
        }
        false
    }

    pub(crate) fn take_outcome(&mut self) -> Outcome {
        self.outcome.take().unwrap_or(Outcome::Cancelled)
    }
}

/// CLI 一次性进程的适配器：把 view 的方法包成 winit 回调，结束时退出循环。
impl ApplicationHandler for Overlay {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if let Err(err) = self.open(event_loop) {
            tracing::error!(%err, "初始化覆盖层失败");
            event_loop.exit();
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        if self.handle_event(event) {
            event_loop.exit();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.tick() {
            event_loop.exit();
        }
    }
}

impl Overlay {
    /// 设备丢失后的重建入口。最多由 `surface_lost` 计数触发一次，
    /// 重建失败会保持隐藏状态，下一次热键重新尝试。
    fn rebuild_gpu(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        tracing::warn!("覆盖层连续取帧失败，重建 GPU 设备");
        self.rebuild_pending = false;
        self.surface_lost = 0;
        self.chunks.clear();
        self.magnifier = None;
        self.magnifier_cursor = None;
        let _ = recreate_gpu();
        if let Err(err) = self.init_gpu(&window) {
            tracing::error!(%err, "覆盖层 GPU 重建失败");
            return;
        }
        window.request_redraw();
    }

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
                let limits = adapter.limits();
                let (device, queue) = pollster::block_on(adapter.request_device(
                    &wgpu::DeviceDescriptor {
                        label: Some("jta-rust-overlay"),
                        required_features: wgpu::Features::empty(),
                        required_limits: limits,
                        memory_hints: wgpu::MemoryHints::MemoryUsage,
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

        self.max_texture_side = device.limits().max_texture_dimension_2d;
        self.renderer = Some(egui_wgpu::Renderer::new(&device, format, None, 1, false));
        self.egui_state = Some(egui_winit::State::new(
            self.egui.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(self.max_texture_side as usize),
        ));
        self.surface = Some(surface);
        self.device = Some(device);
        self.queue = Some(queue);
        self.config = Some(config);

        let setup_ms = phase.elapsed().as_millis() as u64;
        let phase = std::time::Instant::now();
        self.install_fonts();
        let fonts_ms = phase.elapsed().as_millis() as u64;
        tracing::debug!(
            prepare_ms,
            setup_ms,
            fonts_ms,
            "覆盖层 GPU 初始化分阶段（纹理在首帧上传）"
        );
        Ok(())
    }

    fn install_fonts(&mut self) {
        let Some(font) = self.options.font else {
            return;
        };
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
        self.fonts_installed = true;
    }

    /// 必须在 `ctx.run()` 之后调用：`max_texture_side` 来自当帧 RawInput，
    /// 提前上传 2560×1440 纹理会被 egui 的默认值 2048 拒绝。
    ///
    /// 冻结帧宽度超过设备纹理上限时按列切块（三屏 4K = 11520 宽，§9.2）。
    fn upload_frame_texture(&mut self, ctx: &egui::Context) {
        let width = self.frame.width;
        let height = self.frame.height;
        let chunk_width = self.max_texture_side.max(1).min(width.max(1));
        let stride = width as usize * 4;
        self.chunks.clear();

        let mut offset = 0u32;
        while offset < width {
            let chunk_w = chunk_width.min(width - offset);
            let mut rgba = Vec::with_capacity(chunk_w as usize * height as usize * 4);
            for row in 0..height as usize {
                let start = row * stride + offset as usize * 4;
                let end = start + chunk_w as usize * 4;
                // 冻结帧长度在抓取侧已校验；这里仍用 get 防止异常帧越界。
                let Some(slice) = self.frame.rgba.get(start..end) else {
                    tracing::warn!("冻结帧切片越界，放弃上传");
                    self.chunks.clear();
                    return;
                };
                rgba.extend_from_slice(slice);
            }
            // WGC 的 BGRA 帧 alpha 可能为 0（桌面本身不透明）；统一补成 255，
            // 否则 egui 会把整张冻结帧当透明纹理。
            for pixel in rgba.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [chunk_w as usize, height as usize],
                &rgba,
            );
            let handle = ctx.load_texture(
                format!("jta-rust-frozen-{offset}"),
                image,
                TextureOptions {
                    magnification: egui::TextureFilter::Nearest,
                    minification: egui::TextureFilter::Linear,
                    ..Default::default()
                },
            );
            self.chunks.push(FrameChunk {
                handle,
                offset_x: offset,
                width: chunk_w,
                height,
            });
            offset += chunk_w;
        }
        if width > chunk_width {
            tracing::info!(
                width,
                chunk_width,
                chunks = self.chunks.len(),
                "冻结帧超过纹理上限，已分块上传"
            );
        }
    }

    fn resize(&mut self, width: u32, height: u32) {
        let width = width.max(1);
        let height = height.max(1);
        // 活跃期间只接受与当前冻结帧一致的尺寸。`deactivate` 发出的 1×1
        // 可能在新一轮截图激活之后才到达，不能让它把 surface 覆盖成 1×1。
        if self.active && (width, height) != (self.frame.width.max(1), self.frame.height.max(1)) {
            tracing::debug!(width, height, "忽略迟到的覆盖层尺寸事件");
            return;
        }
        if let (Some(config), Some(surface), Some(device)) = (
            self.config.as_mut(),
            self.surface.as_ref(),
            self.device.as_ref(),
        ) {
            if config.width == width && config.height == height {
                return;
            }
            config.width = width;
            config.height = height;
            surface.configure(device, config);
        }
    }

    fn ensure_surface_size(&mut self) {
        let width = self.frame.width.max(1);
        let height = self.frame.height.max(1);
        if let (Some(config), Some(surface), Some(device)) = (
            self.config.as_mut(),
            self.surface.as_ref(),
            self.device.as_ref(),
        ) {
            if config.width == width && config.height == height {
                return;
            }
            config.width = width;
            config.height = height;
            surface.configure(device, config);
        }
    }

    /// 把窗口拉回冻结帧矩形（DPI 切换后 winit 会移动/缩放窗口）。已一致时零开销。
    fn ensure_frame_bounds(&self) {
        if !self.active {
            return;
        }
        let Some(window) = self.window.as_ref() else {
            return;
        };
        let width = self.frame.width.max(1);
        let height = self.frame.height.max(1);
        let target_pos = (self.frame.origin_x, self.frame.origin_y);
        let pos_ok = window
            .outer_position()
            .ok()
            .is_some_and(|pos| pos.x == target_pos.0 && pos.y == target_pos.1);
        let size_ok = window.inner_size() == PhysicalSize::new(width, height);
        if pos_ok && size_ok {
            return;
        }
        let applied = self
            .options
            .host
            .as_ref()
            .is_some_and(|host| host.set_bounds(target_pos.0, target_pos.1, width, height));
        if !applied {
            if !pos_ok {
                window.set_outer_position(PhysicalPosition::new(target_pos.0, target_pos.1));
            }
            if !size_ok {
                let _ = window.request_inner_size(PhysicalSize::new(width, height));
            }
        }
    }

    /// 把事件先给 egui；返回 `true` 表示被消费（点在工具栏 / 输入框上）。
    fn forward_to_egui(&mut self, event: &WindowEvent) -> bool {
        // `RedrawRequested` 不能再喂给 egui：否则会在 RedrawRequested 内
        // 再次 request_redraw，形成永久重绘循环。
        if matches!(event, WindowEvent::RedrawRequested) {
            return false;
        }
        // 文字编辑由覆盖层自己维护缓冲，没有 egui TextEdit；如果仍把 IME
        // 事件交给 egui-winit，它会在没有文本框时把 IME 关掉。
        if self.text_editor.is_some() && matches!(event, WindowEvent::Ime(_)) {
            return false;
        }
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

    /// egui 的 `wants_pointer_input()` 只要存在任意 Area 就为真（工具条一悬停就成立），
    /// 不能用来判断「这一下点在工具条上」。这里只认工具条/文字编辑器的实际矩形。
    /// 根据当前悬停位置切换指针形状：选区边缘显示缩放箭头，选区内显示移动。
    fn update_cursor(&self) {
        let Some(window) = self.window.as_ref() else {
            return;
        };
        let icon = if self.text_editor.is_some() {
            CursorIcon::Text
        } else if self.pointer_over_toolbar() {
            CursorIcon::Default
        } else if let Some(Drag::Resize { handle, .. }) = self.drag {
            cursor_for_handle(handle)
        } else if self.selected.is_none()
            && self.armed_tool.is_none()
            && let Some(selection) = self.selection
            && let Some(handle) = handle_at(selection, self.cursor, 8)
        {
            cursor_for_handle(handle)
        } else if self.armed_tool.is_none()
            && self
                .selection
                .is_some_and(|rect| rect.contains(PhysicalPoint::new(self.cursor.0, self.cursor.1)))
        {
            CursorIcon::Move
        } else {
            CursorIcon::Crosshair
        };
        window.set_cursor(icon);
    }

    fn pointer_over_toolbar(&self) -> bool {
        let ppp = self.egui.pixels_per_point().max(0.1);
        let point = pos2(self.cursor.0 as f32 / ppp, self.cursor.1 as f32 / ppp);
        [
            egui::Id::new("jta-rust-toolbar"),
            egui::Id::new("jta-rust-text-editor"),
        ]
        .iter()
        .any(|id| {
            self.egui
                .memory(|memory| memory.area_rect(*id))
                .is_some_and(|rect| rect.contains(point))
        })
    }

    /// 把输入法候选框挪到当前光标/文字图元（物理像素）。
    fn move_ime(&self) {
        if let Some(host) = self.options.host.as_ref() {
            host.set_ime_position(self.cursor.0, self.cursor.1);
        }
        if let Some(callback) = self.options.ime_position.as_ref() {
            callback(self.cursor.0, self.cursor.1);
        }
    }

    fn request_redraw(&self) {
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn finish(&mut self, outcome: Outcome) {
        self.outcome = Some(outcome);
    }

    /// 用当前选区 + 标注包一个产出；没有选区时什么也不做。
    fn finish_with(&mut self, rect: Option<PhysicalRect>, wrap: fn(CaptureResult) -> Outcome) {
        let Some(rect) = rect else { return };
        self.outcome = Some(wrap(CaptureResult {
            rect,
            doc: self.doc.clone(),
            style: self.style,
        }));
    }

    fn bump_doc_version(&mut self) {
        self.doc_version = self.doc_version.wrapping_add(1);
        self.request_redraw();
    }

    fn finish_draw(&mut self, draw: DrawShape, end: (i32, i32)) -> bool {
        let start = PhysicalPoint::new(draw.start.0, draw.start.1);
        let end_point = PhysicalPoint::new(end.0, end.1);
        let step = self.doc.numbering() + 1;
        let font = self.options.font;
        let mut shape = if matches!(draw.tool, Tool::Pen | Tool::Highlighter) {
            let points = if draw.points.len() == 1 {
                vec![start, end_point]
            } else {
                draw.points.clone()
            };
            let bounds = points_bounds(&points, self.style.width);
            Shape {
                id: jta_rust_core::annotation::ShapeId(0),
                kind: if draw.tool == Tool::Pen {
                    ShapeKind::Pen(points)
                } else {
                    ShapeKind::Highlighter(points)
                },
                style: ShapeStyle {
                    alpha: if draw.tool == Tool::Highlighter {
                        110
                    } else {
                        self.style.alpha
                    },
                    ..self.style
                },
                bounds,
            }
        } else {
            match shape_from_drag(draw.tool, start, end_point, self.style, step, font, None) {
                Some(shape) => shape,
                None => return false,
            }
        };
        // 像素级图元默认覆盖一个直观的区域，单笔点击也有块可见。
        if shape.bounds.is_empty() {
            return false;
        }
        shape.bounds = shape
            .bounds
            .intersection(self.frame.bounds())
            .unwrap_or(shape.bounds);
        self.doc.add(shape);
        true
    }

    /// 打开文字编辑器；`shape` 非空时载入已有文字做二次编辑。
    /// 返回 `false` 表示命中的不是文字图元。
    fn open_text_editor(&mut self, shape: Option<jta_rust_core::annotation::ShapeId>) -> bool {
        let (origin, value) = if let Some(id) = shape {
            let Some(existing) = self.doc.shapes().iter().find(|item| item.id == id) else {
                return false;
            };
            match &existing.kind {
                ShapeKind::Text { content, .. } => {
                    ((existing.bounds.x, existing.bounds.y), content.clone())
                }
                _ => return false,
            }
        } else {
            (self.cursor, String::new())
        };
        self.text_editor = Some(TextEditor {
            origin,
            value,
            shape,
        });
        if let Some(host) = self.options.host.as_ref() {
            host.set_ime_position(origin.0, origin.1);
        }
        self.request_redraw();
        true
    }

    fn commit_text_editor(&mut self) {
        let Some(editor) = self.text_editor.take() else {
            return;
        };
        if let Some(window) = self.window.as_ref() {
            window.set_ime_allowed(false);
        }
        tracing::debug!(value = %editor.value, composing = self.ime_composing, "提交文字编辑器");
        if editor.value.trim().is_empty() {
            if let Some(id) = editor.shape
                && self.doc.remove(id)
            {
                self.bump_doc_version();
            }
            return;
        }
        tracing::debug!(
            chars = editor.value.chars().count(),
            text = %editor.value,
            "提交文字图元"
        );
        let font = self.options.font;
        let font_size = self.options.font_size.clamp(8.0, 96.0);
        let size = text_bounds(font, &editor.value, font_size);
        let bounds = PhysicalRect::new(
            editor.origin.0,
            editor.origin.1,
            size.0.max(1),
            size.1.max(1),
        );
        match editor.shape {
            Some(id) => {
                let Some(existing) = self.doc.shapes().iter().find(|item| item.id == id) else {
                    return;
                };
                let mut updated = existing.clone();
                updated.kind = ShapeKind::Text {
                    content: editor.value,
                    font_size,
                };
                updated.bounds = bounds;
                if self.doc.modify(id, updated) {
                    self.bump_doc_version();
                }
            }
            None => {
                let shape = Shape {
                    id: jta_rust_core::annotation::ShapeId(0),
                    kind: ShapeKind::Text {
                        content: editor.value,
                        font_size,
                    },
                    style: self.style,
                    bounds,
                };
                if !shape.bounds.is_empty() {
                    self.doc.add(shape);
                    self.bump_doc_version();
                }
            }
        }
    }

    // ── 渲染 ─────────────────────────────────────────────────────────────

    fn render(&mut self) {
        // §6.3：单次渲染失败不能让进程退出。渲染状态可能不完整，
        // 下一帧会重新走上传/提交路径；这里只记录并吞掉 panic。
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.render_inner())).is_err() {
            tracing::error!("覆盖层渲染发生 panic，已拦截");
        }
    }

    fn render_inner(&mut self) {
        if !self.active {
            return;
        }
        if self.rebuild_pending {
            self.rebuild_gpu();
            return;
        }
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
        // 取 surface 前把交换链对账到当前冻结帧尺寸，避免迟到的 Resized
        // 把 surface 留在 1×1 / 旧尺寸上。
        self.ensure_surface_size();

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
        // 覆盖层每次重建 Context/纹理；不把 egui 的 free 列表转交给 renderer，
        // GPU 纹理就会一直留在 renderer 的 HashMap 里（截图多次后内存持续上涨）。
        for id in &output.textures_delta.free {
            renderer.free_texture(id);
        }
        let paint_jobs = ctx.tessellate(output.shapes, pixels_per_point);

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("jta-rust-overlay"),
        });
        renderer.update_buffers(device, queue, &mut encoder, &paint_jobs, &screen);

        let frame = match surface.get_current_texture() {
            Ok(frame) => {
                self.surface_lost = 0;
                frame
            }
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface_lost = self.surface_lost.saturating_add(1);
                if self.surface_lost >= 3 {
                    // 连续失败通常意味着设备丢失；下一帧重建 GPU（§6.3）。
                    self.rebuild_pending = true;
                } else if let Some(config) = self.config.as_ref() {
                    surface.configure(device, config);
                }
                // configure 之后必须再出一帧，否则会停在空白/旧帧。
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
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
                    label: Some("jta-rust-overlay"),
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

        // 首帧已经完整上屏，此时再显示窗口，DWM 不会有未初始化 surface 的一帧。
        // 普通运行不再追加 request_redraw（首帧已完整）；仅无人值守 autoselect 钩子
        // 依赖后续 RedrawRequested 推进自动提交，给它保留一次请求避免测试钩子退化。
        if self.pending_show {
            self.pending_show = false;
            if let Some(window) = self.window.as_ref() {
                self.show_mapped(window);
                if self.autoselect.is_some() {
                    window.request_redraw();
                }
            }
        }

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
        if let Some(since) = self.pending_text_commit
            && since.elapsed() >= std::time::Duration::from_millis(80)
        {
            // 给输入法 Commit 留出到达时间；超时仍停在 preedit 时用 preedit 兜底，
            // 避免中文/自动化输入按 Enter 后编辑框一直不提交。
            if self.ime_composing && !self.ime_preedit.is_empty() {
                if let Some(editor) = self.text_editor.as_mut() {
                    editor.value.push_str(&self.ime_preedit);
                }
                self.ime_preedit.clear();
                self.ime_composing = false;
            }
            if !self.ime_composing {
                self.pending_text_commit = None;
                self.commit_text_editor();
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(80));
            }
        } else if self.pending_text_commit.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(80));
        }
        if self.chunks.is_empty() {
            self.upload_frame_texture(ctx);
        }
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

        // 只把覆盖层画在背景层，不创建 CentralPanel。CentralPanel 会注册一个
        // 覆盖整屏的可交互 Area，egui-winit 因此会把所有鼠标按下都标记为 consumed，
        // 选区拖拽就会被 egui 抢走；工具条仍由独立的 Area 处理。
        let painter = ctx.layer_painter(egui::LayerId::background());
        {
            for chunk in &self.chunks {
                let rect = Rect::from_min_size(
                    pos2(chunk.offset_x as f32 / ppp, 0.0),
                    vec2(chunk.width as f32 / ppp, chunk.height as f32 / ppp),
                );
                painter.image(
                    chunk.handle.id(),
                    rect,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }

            let dim = Color32::from_rgba_unmultiplied(0, 0, 0, DIM_ALPHA);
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

            for shape in self.doc.shapes() {
                if self
                    .shape_preview
                    .as_ref()
                    .is_some_and(|preview| preview.id == shape.id)
                {
                    continue;
                }
                paint_shape(&painter, shape, ppp);
            }
            if let Some(preview) = self.shape_preview.as_ref() {
                paint_shape(&painter, preview, ppp);
            }
            if let Some(draw) = self.draw.as_ref() {
                let end = PhysicalPoint::new(self.cursor.0, self.cursor.1);
                if let Some(shape) = shape_from_drag(
                    draw.tool,
                    PhysicalPoint::new(draw.start.0, draw.start.1),
                    end,
                    self.style,
                    self.doc.numbering() + 1,
                    self.options.font,
                    None,
                ) {
                    paint_shape(&painter, &shape, ppp);
                } else if matches!(draw.tool, Tool::Pen | Tool::Highlighter) {
                    let preview = Shape {
                        id: jta_rust_core::annotation::ShapeId(0),
                        kind: if draw.tool == Tool::Pen {
                            ShapeKind::Pen(draw.points.clone())
                        } else {
                            ShapeKind::Highlighter(draw.points.clone())
                        },
                        style: self.style,
                        bounds: points_bounds(&draw.points, self.style.width),
                    };
                    paint_shape(&painter, &preview, ppp);
                }
            }

            let selected_shape = self.shape_preview.as_ref().or_else(|| {
                self.selected
                    .and_then(|id| self.doc.shapes().iter().find(|shape| shape.id == id))
            });
            if let Some(shape) = selected_shape {
                paint_handles(&painter, shape.bounds, ppp);
            }

            if self.selection.is_none()
                && let Some(hover) = self.hover_window
            {
                let rect = Rect::from_min_max(
                    pos2(hover.x as f32 / ppp, hover.y as f32 / ppp),
                    pos2(
                        (hover.x + hover.width as i32) as f32 / ppp,
                        (hover.y + hover.height as i32) as f32 / ppp,
                    ),
                );
                painter.rect_stroke(
                    rect,
                    0.0,
                    egui::Stroke::new((2.0_f32 / ppp).max(1.0), ACCENT),
                    egui::StrokeKind::Inside,
                );
            }

            self.paint_crosshair(&painter, ppp);
            // 文字工具下放大镜会挡住正在输入/刚提交的文字，直接不画。
            if self.armed_tool != Some(Tool::Text) && self.text_editor.is_none() {
                self.paint_magnifier(ctx, &painter, ppp);
            }
            if let Some(local) = selection {
                self.paint_size_label(&painter, local, ppp);
            }
            // 文字编辑时只显示操作提示；文字工具非编辑态则隐藏颜色/坐标标签，
            // 避免盖住刚提交的字。
            if self.text_editor.is_some() || self.armed_tool != Some(Tool::Text) {
                self.paint_cursor_label(&painter, ppp);
            }
        }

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

    fn magnifier_scale(&self) -> i32 {
        i32::from(self.options.magnifier_zoom.clamp(1, 16))
    }

    fn paint_magnifier(&mut self, ctx: &egui::Context, painter: &egui::Painter, ppp: f32) {
        let scale = self.magnifier_scale();
        let span = (MAG_HALF * 2 + 1) * scale;
        let Some(box_rect) = magnifier_box(
            self.cursor,
            (self.frame.width as i32, self.frame.height as i32),
            span,
        ) else {
            return;
        };

        // CPU 取 15×15 邻域最近邻放大，再作为一张小纹理交给 egui。
        // 这样跨分块边界也能取到正确像素，不依赖大纹理的 UV 采样。
        if self.magnifier.is_none() || self.magnifier_cursor != Some(self.cursor) {
            let mut data = Vec::with_capacity((span * span * 4) as usize);
            for dy in 0..span {
                for dx in 0..span {
                    let sx = (self.cursor.0 - MAG_HALF + dx / scale)
                        .clamp(0, self.frame.width as i32 - 1);
                    let sy = (self.cursor.1 - MAG_HALF + dy / scale)
                        .clamp(0, self.frame.height as i32 - 1);
                    let index = (sy as usize * self.frame.width as usize + sx as usize) * 4;
                    if let Some(pixel) = self.frame.rgba.get(index..index + 4) {
                        data.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
                    } else {
                        data.extend_from_slice(&[0, 0, 0, 255]);
                    }
                }
            }
            let image =
                egui::ColorImage::from_rgba_unmultiplied([span as usize, span as usize], &data);
            let options = TextureOptions {
                magnification: egui::TextureFilter::Nearest,
                minification: egui::TextureFilter::Nearest,
                ..Default::default()
            };
            match self.magnifier.as_mut() {
                Some(handle) => handle.set(image, options),
                None => {
                    self.magnifier = Some(ctx.load_texture("jta-rust-magnifier", image, options));
                }
            }
            self.magnifier_cursor = Some(self.cursor);
        }
        let Some(texture) = self.magnifier.as_ref() else {
            return;
        };
        let rect = Rect::from_min_size(
            pos2(box_rect.x as f32 / ppp, box_rect.y as f32 / ppp),
            vec2(box_rect.width as f32 / ppp, box_rect.height as f32 / ppp),
        );
        painter.image(
            texture.id(),
            rect,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );

        let border = (1.0 / ppp).max(0.5);
        painter.rect_stroke(
            rect,
            0.0,
            egui::Stroke::new(border, BORDER_COLOR),
            egui::StrokeKind::Inside,
        );
        // 中心那一格用强调色，方便对准像素。
        let cell = (scale as f32 / ppp).max(1.0);
        let step = scale as f32 / ppp;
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
        let font = FontId::monospace(LABEL_FONT_SIZE);
        let text = if self.text_editor.is_some() {
            tr(I18nKey::OverlayTextHint).to_owned()
        } else {
            format!(
                "#{:02X}{:02X}{:02X}  {}, {}",
                color.r(),
                color.g(),
                color.b(),
                self.frame.origin_x + x,
                self.frame.origin_y + y
            )
        };
        let font = if self.text_editor.is_some() {
            FontId::proportional(12.0)
        } else {
            font
        };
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

        let doc = self.doc.clone();
        let armed = self.armed_tool;
        let style = self.style;
        let recent = self.recent.clone();
        let mut action: Option<Outcome> = None;
        let mut next_tool: Option<Option<Tool>> = None;
        let mut next_style: Option<ShapeStyle> = None;
        let mut next_recent: Option<[u8; 3]> = None;
        let mut reset_step = false;
        let mut width = style.width;

        egui::Area::new(egui::Id::new("jta-rust-toolbar"))
            .fixed_pos(pos)
            .order(egui::Order::Foreground)
            .movable(false)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .inner_margin(egui::Margin::symmetric(6, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let select_label = tr(I18nKey::OverlaySelect);
                            if ui.selectable_label(armed.is_none(), select_label).clicked() {
                                next_tool = Some(None);
                            }
                            for tool in [
                                Tool::Rect,
                                Tool::Ellipse,
                                Tool::Line,
                                Tool::Arrow,
                                Tool::Pen,
                                Tool::Highlighter,
                                Tool::Text,
                                Tool::Step,
                                Tool::Eraser,
                            ] {
                                let label = format!(
                                    "{} {}",
                                    tool.key().to_ascii_uppercase(),
                                    tool.label_zh()
                                );
                                if ui.selectable_label(armed == Some(tool), label).clicked() {
                                    next_tool = Some(Some(tool));
                                }
                            }
                        });
                        ui.horizontal(|ui| {
                            for color in PALETTE_12 {
                                let fill = Color32::from_rgb(color[0], color[1], color[2]);
                                let (rect, response) =
                                    ui.allocate_exact_size(vec2(16.0, 16.0), egui::Sense::click());
                                ui.painter().rect_filled(rect, 3.0, fill);
                                if style.color == color {
                                    ui.painter().rect_stroke(
                                        rect,
                                        3.0,
                                        egui::Stroke::new(2.0_f32, Color32::WHITE),
                                        egui::StrokeKind::Inside,
                                    );
                                }
                                if response.clicked() {
                                    let mut updated = style;
                                    updated.color = color;
                                    next_style = Some(updated);
                                    next_recent = Some(color);
                                }
                            }
                        });
                        ui.horizontal(|ui| {
                            if !recent.is_empty() {
                                ui.label(tr(I18nKey::OverlayRecent));
                                for color in recent.iter().copied() {
                                    let fill = Color32::from_rgb(color[0], color[1], color[2]);
                                    let (rect, response) = ui.allocate_exact_size(
                                        vec2(14.0, 14.0),
                                        egui::Sense::click(),
                                    );
                                    ui.painter().rect_filled(rect, 3.0, fill);
                                    if style.color == color {
                                        ui.painter().rect_stroke(
                                            rect,
                                            3.0,
                                            egui::Stroke::new(2.0_f32, Color32::WHITE),
                                            egui::StrokeKind::Inside,
                                        );
                                    }
                                    if response.clicked() {
                                        let mut updated = style;
                                        updated.color = color;
                                        next_style = Some(updated);
                                    }
                                }
                                ui.separator();
                            }
                            ui.add(
                                egui::Slider::new(&mut width, 1..=20)
                                    .text(tr(I18nKey::OverlayWidth)),
                            );
                            if ui.button(tr(I18nKey::OverlayResetStep)).clicked() {
                                reset_step = true;
                            }
                        });
                        ui.horizontal(|ui| {
                            let result = CaptureResult {
                                rect: screen_rect,
                                doc: doc.clone(),
                                style,
                            };
                            if ui
                                .button(tr(I18nKey::OverlayCopy))
                                .on_hover_text(tr(I18nKey::OverlayCopyHint))
                                .clicked()
                            {
                                action = Some(Outcome::Selected(result.clone()));
                            }
                            if ui
                                .button(tr(I18nKey::OverlaySave))
                                .on_hover_text(tr(I18nKey::OverlaySaveHint))
                                .clicked()
                            {
                                action = Some(Outcome::Save(result.clone()));
                            }
                            if ui
                                .button(tr(I18nKey::OverlayPin))
                                .on_hover_text(tr(I18nKey::OverlayPinHint))
                                .clicked()
                            {
                                action = Some(Outcome::Pin(result.clone()));
                            }
                            if ui
                                .button(tr(I18nKey::OverlayLongCapture))
                                .on_hover_text(tr(I18nKey::OverlayLongCaptureHint))
                                .clicked()
                            {
                                action = Some(Outcome::LongCapture(result.clone()));
                            }
                            if ui
                                .button(tr(I18nKey::OverlayCancel))
                                .on_hover_text(tr(I18nKey::OverlayCancelHint))
                                .clicked()
                            {
                                action = Some(Outcome::Cancelled);
                            }
                        });
                    });
            });

        if reset_step {
            self.doc.reset_numbering();
            self.request_redraw();
        }
        if let Some(color) = next_recent {
            push_recent_color(&mut self.recent, color);
        }
        if let Some(tool) = next_tool {
            self.armed_tool = tool;
            self.selected = None;
            self.shape_preview = None;
        }
        if width != style.width {
            next_style = Some(ShapeStyle { width, ..style });
        }
        if let Some(style) = next_style {
            self.style = style;
        }
        if let Some(action) = action {
            // 不在绘制阶段隐藏窗口：本帧还没 present，提前 ShowWindow(SW_HIDE)
            // 会让「贴图」交接失去最后一帧（Hub 的 hold_for_pin 失效）、露出实时桌面。
            // 隐藏统一由 Hub 在 present 之后经 release_overlay/deactivate 执行。
            self.outcome = Some(action);
        }
        self.paint_text_editor(ctx, ppp);
    }

    /// 文字图元的行内编辑框（egui `TextEdit` + winit IME 事件）。
    fn paint_text_editor(&mut self, ctx: &egui::Context, ppp: f32) {
        let Some(editor) = self.text_editor.as_ref() else {
            self.text_editor_rect = None;
            if let Some(window) = self.window.as_ref() {
                window.set_ime_allowed(false);
            }
            return;
        };
        let origin = pos2(editor.origin.0 as f32 / ppp, editor.origin.1 as f32 / ppp);
        let value = editor.value.clone();
        let font_size = self.options.font_size.clamp(8.0, 96.0);
        let preedit = self.ime_preedit.clone();
        let display = format!("{value}{preedit}");
        let placeholder = tr(I18nKey::OverlayTextPlaceholder);
        if let Some(window) = self.window.as_ref() {
            // egui 没有 TextEdit 在焦点上时会把 IME 关掉；文字编辑期间保持开启，
            // 候选框和上屏文本才会继续送到这个窗口。
            window.set_ime_allowed(true);
        }
        let response = egui::Area::new(egui::Id::new("jta-rust-text-editor"))
            .fixed_pos(origin)
            .order(egui::Order::Foreground)
            .movable(false)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .fill(Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(6, 4))
                    .show(ui, |ui| {
                        let empty = display.is_empty();
                        let text = if empty {
                            placeholder.to_owned()
                        } else {
                            display
                        };
                        let color = if empty {
                            Color32::from_gray(120)
                        } else {
                            Color32::BLACK
                        };
                        let galley = ui.painter().layout_no_wrap(
                            text,
                            FontId::proportional(font_size),
                            color,
                        );
                        let width = galley.size().x.max(60.0);
                        let (rect, _) = ui.allocate_exact_size(
                            vec2(width, galley.size().y.max(20.0)),
                            egui::Sense::hover(),
                        );
                        ui.painter().galley(rect.min, galley.clone(), color);
                        if !empty {
                            let x = rect.min.x + galley.size().x + 1.0;
                            ui.painter().line_segment(
                                [pos2(x, rect.min.y + 2.0), pos2(x, rect.max.y - 2.0)],
                                egui::Stroke::new(1.0_f32, ACCENT),
                            );
                        }
                    });
            });
        self.text_editor_rect = Some(response.response.rect);
    }
}

/// 折线包围盒（含半个线宽）。
fn points_bounds(points: &[PhysicalPoint], width: u32) -> PhysicalRect {
    let pad = (width / 2).max(1) as i32;
    let left = points.iter().map(|p| p.x).min().unwrap_or(0) - pad;
    let top = points.iter().map(|p| p.y).min().unwrap_or(0) - pad;
    let right = points.iter().map(|p| p.x).max().unwrap_or(0) + pad;
    let bottom = points.iter().map(|p| p.y).max().unwrap_or(0) + pad;
    PhysicalRect::new(
        left,
        top,
        (right - left).max(0) as u32,
        (bottom - top).max(0) as u32,
    )
}

fn shape_color(shape: &Shape) -> Color32 {
    Color32::from_rgba_premultiplied(
        shape.style.color[0],
        shape.style.color[1],
        shape.style.color[2],
        shape.style.alpha,
    )
}

/// egui 预览绘制。矢量参数与 `jta_rust_core::annotation::render_annotations` 共用，
/// 像素级效果走同源纹理（R15）。
fn paint_handles(painter: &egui::Painter, rect: PhysicalRect, ppp: f32) {
    let stroke = egui::Stroke::new(1.0_f32, Color32::from_rgb(0x00, 0x7A, 0xFF));
    painter.rect_stroke(
        Rect::from_min_max(
            pos2(rect.x as f32 / ppp, rect.y as f32 / ppp),
            pos2(
                (rect.x + rect.width as i32) as f32 / ppp,
                (rect.y + rect.height as i32) as f32 / ppp,
            ),
        ),
        0.0,
        stroke,
        egui::StrokeKind::Outside,
    );
    for handle in Handle::ALL {
        let (x, y) = handle.position(rect);
        let center = pos2((x as f32 + 0.5) / ppp, (y as f32 + 0.5) / ppp);
        let size = 3.0_f32 / ppp;
        let square = Rect::from_center_size(center, vec2(size * 2.0, size * 2.0));
        painter.rect_filled(square, 1.0, Color32::WHITE);
        painter.rect_stroke(
            square,
            1.0,
            egui::Stroke::new(1.0_f32, Color32::from_rgb(0x00, 0x7A, 0xFF)),
            egui::StrokeKind::Outside,
        );
    }
}

fn paint_shape(painter: &egui::Painter, shape: &Shape, ppp: f32) {
    let to_pt = |v: f32| v / ppp;
    let b = shape.bounds;
    let left = to_pt(b.x as f32);
    let top = to_pt(b.y as f32);
    let right = to_pt((b.x + b.width as i32) as f32);
    let bottom = to_pt((b.y + b.height as i32) as f32);
    let stroke_color = if matches!(shape.kind, ShapeKind::Highlighter(_)) {
        // 预览没有 Multiply 混合，用半透明近似；导出仍走正片叠底（R15）。
        Color32::from_rgba_unmultiplied(
            shape.style.color[0],
            shape.style.color[1],
            shape.style.color[2],
            115,
        )
    } else {
        shape_color(shape)
    };
    let stroke = egui::Stroke::new(
        (shape.style.width.max(1) as f32 / ppp).max(0.5),
        stroke_color,
    );
    let rect = Rect::from_min_max(pos2(left, top), pos2(right, bottom));
    match &shape.kind {
        ShapeKind::Rect => {
            painter.rect_stroke(rect, 0.0, stroke, egui::StrokeKind::Inside);
        }
        ShapeKind::Ellipse => {
            painter.add(egui::Shape::ellipse_stroke(
                rect.center(),
                rect.size() * 0.5,
                stroke,
            ));
        }
        ShapeKind::Line { start, end } | ShapeKind::Arrow { start, end } => {
            let a = pos2(to_pt(start.x as f32), to_pt(start.y as f32));
            let c = pos2(to_pt(end.x as f32), to_pt(end.y as f32));
            let head = if matches!(shape.kind, ShapeKind::Arrow { .. }) {
                arrow_head(*start, *end, shape.style.width)
            } else {
                None
            };
            // 线画到三角底边，避免粗线从箭头尖端穿出；头部与导出共用 core 几何。
            let line_end = head.map_or(c, |head| {
                pos2(to_pt(head.base.x as f32), to_pt(head.base.y as f32))
            });
            painter.line_segment([a, line_end], stroke);
            if let Some(head) = head {
                let tip = pos2(to_pt(head.tip.x as f32), to_pt(head.tip.y as f32));
                let left = pos2(to_pt(head.left.x as f32), to_pt(head.left.y as f32));
                let right = pos2(to_pt(head.right.x as f32), to_pt(head.right.y as f32));
                painter.add(egui::Shape::convex_polygon(
                    vec![tip, left, right],
                    stroke_color,
                    egui::Stroke::NONE,
                ));
            }
        }
        ShapeKind::Pen(points) | ShapeKind::Highlighter(points) => {
            let smoothed = smooth_points(points);
            let polyline: Vec<egui::Pos2> = smoothed
                .iter()
                .map(|p| pos2(to_pt(p.x as f32), to_pt(p.y as f32)))
                .collect();
            if polyline.len() >= 2 {
                painter.add(egui::Shape::line(polyline, stroke));
            }
        }
        ShapeKind::Text { content, font_size } => {
            painter.text(
                pos2(left, top),
                egui::Align2::LEFT_TOP,
                content,
                FontId::proportional(*font_size / ppp),
                shape_color(shape),
            );
        }
        ShapeKind::Step { index } => {
            let radius = (shape.style.width.max(3) as f32 * 2.4) / ppp;
            painter.circle_filled(
                pos2(left + radius, top + radius),
                radius,
                shape_color(shape),
            );
            painter.text(
                pos2(left + radius, top + radius),
                egui::Align2::CENTER_CENTER,
                index.to_string(),
                FontId::proportional(radius * 1.2),
                Color32::WHITE,
            );
        }
    }
}

/// 选区边框 + 八个控制点（控制点用强调色，并可拖动改大小）。
fn draw_selection(painter: &egui::Painter, rect: Rect, border: f32, ppp: f32) {
    let border = border.max(1.0);
    painter.rect_stroke(
        rect,
        0.0,
        egui::Stroke::new(border, BORDER_COLOR),
        egui::StrokeKind::Inside,
    );
    // 8 个控制点与标注图元使用同一套 Handle 位置；截图选区也要能拖边改大小。
    let size = (8.0 / ppp).max(3.0);
    let mid = rect.center();
    for handle in Handle::ALL {
        let center = match handle {
            Handle::NW => rect.min,
            Handle::N => pos2(mid.x, rect.min.y),
            Handle::NE => pos2(rect.max.x, rect.min.y),
            Handle::E => pos2(rect.max.x, mid.y),
            Handle::SE => rect.max,
            Handle::S => pos2(mid.x, rect.max.y),
            Handle::SW => pos2(rect.min.x, rect.max.y),
            Handle::W => pos2(rect.min.x, mid.y),
        };
        let square = Rect::from_center_size(center, vec2(size, size));
        painter.rect_filled(square, 1.0, ACCENT);
        painter.rect_stroke(
            square,
            1.0,
            egui::Stroke::new(1.0_f32, Color32::WHITE),
            egui::StrokeKind::Outside,
        );
    }
}

/// Esc 的层级语义（规格书 §4.4）：先整批丢标注，再丢选区，最后退出覆盖层。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EscAction {
    DiscardAnnotations,
    DiscardSelection,
    CloseOverlay,
}

/// 纯函数，便于单测；文字编辑态的 Esc 在编辑器分支里单独处理。
fn esc_action(has_annotations: bool, has_selection: bool) -> EscAction {
    if has_annotations {
        EscAction::DiscardAnnotations
    } else if has_selection {
        EscAction::DiscardSelection
    } else {
        EscAction::CloseOverlay
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drag {
    /// 从空处按下，正在拉新选区。
    Create { anchor: (i32, i32) },
    /// 在选区里按下（或按住空格），正在整块平移。
    Move { grab: (i32, i32) },
    /// 拖动选区的 8 个控制点之一，调整截图区域大小。
    Resize {
        handle: Handle,
        original: PhysicalRect,
    },
}

/// 8 个缩放控制点（ANN-08）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handle {
    NW,
    N,
    NE,
    E,
    SE,
    S,
    SW,
    W,
}

impl Handle {
    const ALL: [Self; 8] = [
        Self::NW,
        Self::N,
        Self::NE,
        Self::E,
        Self::SE,
        Self::S,
        Self::SW,
        Self::W,
    ];

    fn position(self, rect: PhysicalRect) -> (i32, i32) {
        let mid_x = rect.x + rect.width as i32 / 2;
        let mid_y = rect.y + rect.height as i32 / 2;
        let right = rect.x + rect.width as i32;
        let bottom = rect.y + rect.height as i32;
        match self {
            Self::NW => (rect.x, rect.y),
            Self::N => (mid_x, rect.y),
            Self::NE => (right, rect.y),
            Self::E => (right, mid_y),
            Self::SE => (right, bottom),
            Self::S => (mid_x, bottom),
            Self::SW => (rect.x, bottom),
            Self::W => (rect.x, mid_y),
        }
    }
}

#[derive(Debug, Clone)]
enum ShapeDrag {
    Move {
        id: ShapeId,
        grab: (i32, i32),
        original: Shape,
    },
    Resize {
        id: ShapeId,
        handle: Handle,
        original: Shape,
    },
}

fn handle_at(rect: PhysicalRect, point: (i32, i32), radius: i32) -> Option<Handle> {
    Handle::ALL.into_iter().find(|handle| {
        let (x, y) = handle.position(rect);
        (x - point.0).abs() <= radius && (y - point.1).abs() <= radius
    })
}

fn cursor_for_handle(handle: Handle) -> CursorIcon {
    match handle {
        Handle::NW | Handle::SE => CursorIcon::NwseResize,
        Handle::NE | Handle::SW => CursorIcon::NeswResize,
        Handle::N | Handle::S => CursorIcon::NsResize,
        Handle::E | Handle::W => CursorIcon::EwResize,
    }
}

/// 按控制点把包围盒改成「对角/对边跟随光标」的新矩形，最小 4px。
fn resized_rect(rect: PhysicalRect, handle: Handle, point: (i32, i32)) -> PhysicalRect {
    let mut left = rect.x;
    let mut top = rect.y;
    let mut right = rect.x + rect.width as i32;
    let mut bottom = rect.y + rect.height as i32;
    match handle {
        Handle::NW | Handle::N | Handle::NE => top = point.1.min(bottom - 4),
        Handle::SW | Handle::S | Handle::SE => bottom = point.1.max(top + 4),
        _ => {}
    }
    match handle {
        Handle::NW | Handle::W | Handle::SW => left = point.0.min(right - 4),
        Handle::NE | Handle::E | Handle::SE => right = point.0.max(left + 4),
        _ => {}
    }
    PhysicalRect::new(
        left,
        top,
        (right - left).max(4) as u32,
        (bottom - top).max(4) as u32,
    )
}

#[derive(Debug, Clone)]
struct DrawShape {
    tool: Tool,
    start: (i32, i32),
    points: Vec<PhysicalPoint>,
}

#[derive(Debug, Clone)]
struct TextEditor {
    origin: (i32, i32),
    value: String,
    /// 二次编辑时指向已有文字图元（ANN-03）；`None` 表示新建。
    shape: Option<jta_rust_core::annotation::ShapeId>,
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

/// 缩放选区时边缘可以被拖出屏幕：把四条边夹回帧内，并保留最小 4px。
fn clamp_resized(rect: PhysicalRect, size: (NonZeroU32, NonZeroU32)) -> PhysicalRect {
    let width = size.0.get() as i32;
    let height = size.1.get() as i32;
    let left = rect.x.clamp(0, width - 4);
    let top = rect.y.clamp(0, height - 4);
    let right = (rect.x + rect.width as i32).clamp(left + 4, width);
    let bottom = (rect.y + rect.height as i32).clamp(top + 4, height);
    PhysicalRect::new(left, top, (right - left) as u32, (bottom - top) as u32)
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
fn magnifier_box(cursor: (i32, i32), frame: (i32, i32), span: i32) -> Option<PhysicalRect> {
    if cursor.0 < 0 || cursor.1 < 0 || cursor.0 >= frame.0 || cursor.1 >= frame.1 {
        return None;
    }
    if frame.0 <= span || frame.1 <= span {
        return None;
    }
    let mut left = cursor.0 + MAG_MARGIN;
    let mut top = cursor.1 + MAG_MARGIN;
    if left + span > frame.0 {
        left = cursor.0 - MAG_MARGIN - span;
    }
    if top + span > frame.1 {
        top = cursor.1 - MAG_MARGIN - span;
    }
    left = left.clamp(0, frame.0 - span);
    top = top.clamp(0, frame.1 - span);
    Some(PhysicalRect::new(left, top, span as u32, span as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esc_follows_spec_hierarchy() {
        assert_eq!(esc_action(true, true), EscAction::DiscardAnnotations);
        assert_eq!(esc_action(true, false), EscAction::DiscardAnnotations);
        assert_eq!(esc_action(false, true), EscAction::DiscardSelection);
        assert_eq!(esc_action(false, false), EscAction::CloseOverlay);
    }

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
            magnifier_box((50, 50), (200, 200), MAG_SPAN),
            Some(PhysicalRect::new(66, 66, 120, 120))
        );
        // 右下角：翻到左上，且不越界。
        assert_eq!(
            magnifier_box((195, 195), (200, 200), MAG_SPAN),
            Some(PhysicalRect::new(59, 59, 120, 120))
        );
        // 帧比放大镜还小：不画。
        assert_eq!(magnifier_box((10, 10), (100, 100), MAG_SPAN), None);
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
        let frame = jta_rust_platform::CapturedFrame {
            width: 3840,
            height: 1080,
            origin_x: -1920,
            origin_y: 0,
            rgba: Arc::from(vec![0u8; 3840 * 1080 * 4].into_boxed_slice()),
            monitors: vec![
                jta_rust_platform::MonitorInfo {
                    id: 1,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale: 1.0,
                    primary: true,
                    name: None,
                },
                jta_rust_platform::MonitorInfo {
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
            backend: jta_rust_platform::CaptureBackend::Wgc,
            captured_at: std::time::Instant::now(),
        };
        let frozen = FrozenFrame::from(frame);
        assert_eq!(frozen.monitors.len(), 2);
        assert_eq!(frozen.monitors[1], PhysicalRect::new(-1920, 0, 1920, 1080));
    }

    #[test]
    fn shape_handles_hit_and_resize_from_any_corner() {
        let rect = PhysicalRect::new(100, 100, 200, 100);
        assert_eq!(handle_at(rect, (100, 100), 7), Some(Handle::NW));
        assert_eq!(handle_at(rect, (300, 200), 7), Some(Handle::SE));
        assert_eq!(handle_at(rect, (200, 100), 7), Some(Handle::N));
        assert_eq!(handle_at(rect, (200, 150), 7), None, "中心不是控制点");

        assert_eq!(
            resized_rect(rect, Handle::SE, (350, 260)),
            PhysicalRect::new(100, 100, 250, 160)
        );
        assert_eq!(
            resized_rect(rect, Handle::NW, (40, 30)),
            PhysicalRect::new(40, 30, 260, 170)
        );
        // 拖过头仍保留最小 4px，不产生 0 宽高。
        assert_eq!(
            resized_rect(rect, Handle::E, (0, 150)),
            PhysicalRect::new(100, 100, 4, 100)
        );
    }

    #[test]
    fn moved_shape_keeps_children_geometry_inside_bounds() {
        let mut shape = Shape {
            id: ShapeId(7),
            kind: ShapeKind::Arrow {
                start: PhysicalPoint::new(10, 10),
                end: PhysicalPoint::new(50, 40),
            },
            style: ShapeStyle::new([0, 0, 0], 3),
            bounds: PhysicalRect::new(10, 10, 40, 30),
        };
        shape.translate(-20, 5);
        assert_eq!(shape.bounds, PhysicalRect::new(-10, 15, 40, 30));
        if let ShapeKind::Arrow { start, end } = shape.kind {
            assert_eq!(start, PhysicalPoint::new(-10, 15));
            assert_eq!(end, PhysicalPoint::new(30, 45));
        } else {
            panic!("类型被改坏");
        }
    }
}
