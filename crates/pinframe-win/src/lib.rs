//! Windows 平台实现。
//!
//! 已落地：显示器枚举、虚拟桌面抓取（WGC 主路径 / GDI 降级，§9.1 自适应）、
//! 剪贴板 `CF_DIBV5` + 异步 `PNG` 补写（§9.5）、光标位置。
//! 热键 / 托盘 / 自启仍待 M5。
//!
//! 依赖分两条线，都在本 crate 内部：
//! - Win32（GDI、剪贴板、显示器、DPI）：`windows-sys` 0.52，已验证且编译快；
//! - WGC：WinRT API 只有 `windows` crate 提供，见 `wgc.rs`。
//!
//! 句柄一律不外泄，上层只看到像素与坐标（§7.3）。

pub mod system;
mod wgc;
pub mod window;

pub use system::{
    WinAutostart, WinHotkeys, WinSingleInstance, WinTray, attach_console, trim_working_set,
};
pub use window::WinWindow;

use std::sync::Once;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use pinframe_core::geom::{PhysicalPoint, PhysicalRect};
use pinframe_platform::{
    Autostart, CaptureBackend, CapturePreference, CaptureSender, CapturedFrame, ClipboardImage,
    HotkeyId, HotkeyManager, KeyCombo, MonitorInfo, PlatformError, Pointer, RawImage, Result,
    ScreenCapture, WindowId,
};
use windows_sys::Win32::Foundation::{GetLastError, GlobalFree, LPARAM, POINT, RECT, TRUE};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BITMAPV5HEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC,
    GetMonitorInfoW, HDC, HGDIOBJ, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint, ReleaseDC, SRCCOPY, SelectObject,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

/// `MONITORINFOF_PRIMARY`。windows-sys 0.52 没导出这个常量，按月 SDK 的定义手写。
const MONITORINFOF_PRIMARY: u32 = 1;

/// `CF_DIBV5`（wingdi.h 里固定为 17）。单独开 `Win32_System_Ole` feature 只为拿一个
/// u16 常量不值得，这里直接写值。
const CF_DIBV5: u32 = 17;

/// 剪贴板 PNG 的格式名。Chrome / QQ / Firefox 都按这个名字取图（§9.5）。
const PNG_FORMAT_NAME: [u16; 4] = [b'P' as u16, b'N' as u16, b'G' as u16, 0];

/// 剪贴板是全局独占资源，被别的进程占用时按规格书 §9.5 重试：10 次 × 10 ms。
const CLIPBOARD_RETRIES: u32 = 10;
const CLIPBOARD_RETRY_INTERVAL: Duration = Duration::from_millis(10);

static DPI_AWARE: Once = Once::new();

/// 覆盖层要用的中文字体。egui 自带字体没有 CJK，缺了它「复制/保存」会变豆腐块。
///
/// 规格 §10.1 计划内嵌 Noto Sans SC，但 `assets/` 目前是空的；先用系统 SimHei
/// （Windows 10 起自带），M3 换内嵌字体时只动这一个函数与 `assets/`。
pub fn system_cjk_font() -> Option<Arc<[u8]>> {
    static FONT: OnceLock<Option<Arc<[u8]>>> = OnceLock::new();
    FONT.get_or_init(|| {
        let windir = std::env::var_os("WINDIR")?;
        let fonts = std::path::Path::new(&windir).join("Fonts");
        // `.ttc` 是字体集合，ab_glyph 解析不了，只选单字体文件。
        ["simhei.ttf", "Deng.ttf", "simsun.ttf"]
            .iter()
            .find_map(|name| {
                let path = fonts.join(name);
                std::fs::read(&path)
                    .ok()
                    .filter(|bytes| !bytes.is_empty())
                    .map(Arc::from)
            })
    })
    .clone()
}

/// 当前光标位置（`Pointer` trait 的无状态便捷入口，给 M5 装配层用）。
pub fn cursor_position() -> Option<PhysicalPoint> {
    WinBackend::default().cursor_position().ok()
}

/// 光标所在显示器的 `ScreenSpace` 矩形（CAP-06 命令行等价入口）。
pub fn cursor_monitor_bounds(monitors: &[MonitorInfo]) -> Option<PhysicalRect> {
    let point = cursor_position()?;
    monitors
        .iter()
        .find(|monitor| monitor.bounds().contains(point))
        .map(|monitor| monitor.bounds())
}

/// 一个独立的剪贴板写入器，供贴图工具条的「复制」回调使用。
pub fn clipboard_writer() -> WinBackend {
    WinBackend::default()
}

/// 抓取行为。`backend = "auto"` 的强制项与阈值都在这里（§9.6 `[capture]`）。
#[derive(Debug, Clone, Copy)]
pub struct WinOptions {
    pub preference: CapturePreference,
    /// WGC 是否把光标画进帧里。GDI 路径不画（`BitBlt` 不带光标），两条路因此有差异。
    pub include_cursor: bool,
    /// 连续 3 次首帧超过这个值，下一次直接走 GDI（§9.1）。
    pub wgc_slow_threshold: Duration,
}

impl Default for WinOptions {
    fn default() -> Self {
        Self {
            preference: CapturePreference::Auto,
            include_cursor: false,
            wgc_slow_threshold: Duration::from_millis(90),
        }
    }
}

/// 自适应降级状态。用 `Mutex` 而不是原子：捕获是低频操作（热键级），
/// 一致性比无锁更重要。
#[derive(Debug, Default)]
struct Adaptive {
    inner: Mutex<AdaptiveInner>,
}

#[derive(Debug, Default)]
struct AdaptiveInner {
    slow_streak: u32,
    skip_wgc_once: bool,
}

impl Adaptive {
    /// 决定这次走哪条路。`Auto` 下判据只有一条：上次是否被判定「WGC 太慢」。
    fn choose(&self, preference: CapturePreference) -> CaptureBackend {
        match preference {
            CapturePreference::Wgc => CaptureBackend::Wgc,
            CapturePreference::Gdi => CaptureBackend::Gdi,
            CapturePreference::Auto => {
                let mut inner = self.lock();
                if inner.skip_wgc_once {
                    inner.skip_wgc_once = false;
                    CaptureBackend::Gdi
                } else {
                    CaptureBackend::Wgc
                }
            }
        }
    }

    /// 记录一次 WGC 首帧耗时，返回当前连续超阈值次数（0 = 本次正常）。
    fn record_wgc(&self, first_frame: Duration, threshold: Duration) -> u32 {
        let mut inner = self.lock();
        if first_frame > threshold {
            inner.slow_streak += 1;
            if inner.slow_streak >= 3 {
                // 只跳过一次：给 WGC 一个自愈的机会（合成器繁忙常常是暂时的）。
                inner.skip_wgc_once = true;
                let triggered = inner.slow_streak;
                inner.slow_streak = 0;
                return triggered;
            }
            inner.slow_streak
        } else {
            inner.slow_streak = 0;
            0
        }
    }

    /// WGC 直接失败（不支持、超时、设备丢失）：下一次直接 GDI，不必再等一次超时。
    fn record_failure(&self) {
        let mut inner = self.lock();
        inner.skip_wgc_once = true;
        inner.slow_streak = 0;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, AdaptiveInner> {
        // 捕获线程 panic 后仍要能继续截图，不让 poison 变成功能故障。
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    fn slow_streak(&self) -> u32 {
        self.lock().slow_streak
    }
}

#[derive(Clone)]
pub struct WinBackend {
    options: WinOptions,
    adaptive: Arc<Adaptive>,
    /// 第一次抓取 / 预热时才创建，避免只跑 `--version` 也起线程。
    wgc: Arc<OnceLock<Arc<wgc::WgcWorker>>>,
    /// PNG 补写线程。CLI 退出前要 join，否则进程结束时线程被杀、剪贴板里没有 PNG。
    png_writer: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
}

impl Default for WinBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl WinBackend {
    pub fn new() -> Self {
        Self::with_options(WinOptions::default())
    }

    pub fn with_options(options: WinOptions) -> Self {
        // 进程级 DPI 感知必须在任何窗口/显示器查询之前设置（§3.1）。
        DPI_AWARE.call_once(|| unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        });
        Self {
            options,
            adaptive: Arc::new(Adaptive::default()),
            wgc: Arc::new(OnceLock::new()),
            png_writer: Arc::new(Mutex::new(None)),
        }
    }

    pub fn name(&self) -> &'static str {
        "windows"
    }

    pub fn options(&self) -> WinOptions {
        self.options
    }

    /// 阻塞预热 WGC。CLI 与启动阶段调用；GUI 用 `prewarm_async`，别卡住首帧。
    pub fn warm_up(&self) -> std::result::Result<(), String> {
        self.worker().warm()
    }

    /// 后台预热：把 150 ms 的冷启动成本挪出热键路径（§9.1）。
    pub fn prewarm_async(&self) {
        let backend = self.clone();
        let spawned = std::thread::Builder::new()
            .name("pinframe-wgc-warm".into())
            .spawn(move || {
                let started = Instant::now();
                match backend.worker().warm() {
                    Ok(()) => tracing::info!(
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "WGC 预热完成"
                    ),
                    Err(err) => {
                        tracing::warn!(%err, "WGC 不可用，抓取将走 GDI")
                    }
                }
            });
        if let Err(err) = spawned {
            tracing::warn!(%err, "无法创建 WGC 预热线程");
        }
    }

    fn worker(&self) -> Arc<wgc::WgcWorker> {
        self.wgc
            .get_or_init(|| Arc::new(wgc::WgcWorker::start()))
            .clone()
    }

    /// 同步抓取整个虚拟桌面。**只给捕获线程和测试用**；上层走 `request_virtual_desktop`。
    pub fn capture_virtual_desktop_sync(&self) -> Result<CapturedFrame> {
        let started = Instant::now();
        let monitors = self.monitors()?;
        let bounds = monitors.iter().fold(PhysicalRect::ZERO, |acc, monitor| {
            acc.union(monitor.bounds())
        });
        if bounds.is_empty() {
            return Err(PlatformError::Os("虚拟桌面包围盒为空".into()));
        }

        let chosen = self.adaptive.choose(self.options.preference);
        let (rgba, backend) = match chosen {
            CaptureBackend::Gdi => (capture_rect_gdi(bounds)?, CaptureBackend::Gdi),
            // WGC 失败不能变成「截不了图」：GDI 是兜底路径（§9.1）。
            CaptureBackend::Wgc => match self.capture_with_wgc(bounds) {
                Ok(result) => result,
                Err(err) => {
                    tracing::warn!(%err, "WGC 抓取失败，回退 GDI");
                    self.adaptive.record_failure();
                    (capture_rect_gdi(bounds)?, CaptureBackend::Gdi)
                }
            },
        };

        Ok(CapturedFrame {
            width: bounds.width,
            height: bounds.height,
            origin_x: bounds.x,
            origin_y: bounds.y,
            rgba: Arc::from(rgba.into_boxed_slice()),
            monitors,
            backend,
            captured_at: started,
        })
    }

    fn capture_with_wgc(&self, bounds: PhysicalRect) -> Result<(Vec<u8>, CaptureBackend)> {
        let frame = self
            .worker()
            .capture(self.options.include_cursor)
            .map_err(PlatformError::Os)?;

        if frame.bounds != bounds {
            tracing::debug!(
                expected = %bounds,
                actual = %frame.bounds,
                "WGC 枚举结果与显示器列表不一致，按显示器列表拼接"
            );
        }

        let streak = self
            .adaptive
            .record_wgc(frame.first_frame, self.options.wgc_slow_threshold);
        if streak > 0 {
            tracing::warn!(
                first_frame_ms = frame.first_frame.as_millis() as u64,
                threshold_ms = self.options.wgc_slow_threshold.as_millis() as u64,
                streak,
                readback_ms = frame.readback.as_millis() as u64,
                setup_ms = frame.setup.as_millis() as u64,
                "WGC 首帧超过阈值"
            );
        } else {
            tracing::debug!(
                first_frame_ms = frame.first_frame.as_millis() as u64,
                readback_ms = frame.readback.as_millis() as u64,
                setup_ms = frame.setup.as_millis() as u64,
                monitors = frame.monitors.len(),
                "WGC 抓取完成"
            );
        }

        let rgba = compose_virtual_desktop(bounds, &frame.monitors)?;
        Ok((rgba, CaptureBackend::Wgc))
    }

    /// 等上一次 PNG 补写结束。幂等：没有待处理线程时立即返回。
    fn join_png_writer(&self) {
        let handle = self
            .png_writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            // 编码线程自身不 panic（内部全用 Result）；万一 panic 也不该拖垮调用方。
            let _ = handle.join();
        }
    }
}

impl ScreenCapture for WinBackend {
    fn monitors(&self) -> Result<Vec<MonitorInfo>> {
        let mut collected: Vec<MonitorInfo> = Vec::new();
        let data = &mut collected as *mut Vec<MonitorInfo> as LPARAM;
        let ok = unsafe { EnumDisplayMonitors(0, std::ptr::null(), Some(enum_monitor), data) };
        if ok == 0 {
            return Err(PlatformError::win32("枚举显示器", unsafe {
                GetLastError()
            }));
        }
        collected.sort_by_key(|monitor| (monitor.x, monitor.y));
        Ok(collected)
    }

    fn virtual_desktop_bounds(&self) -> Result<PhysicalRect> {
        let bounds = self
            .monitors()?
            .iter()
            .fold(PhysicalRect::ZERO, |acc, monitor| {
                acc.union(monitor.bounds())
            });
        if bounds.is_empty() {
            return Err(PlatformError::Os("虚拟桌面包围盒为空".into()));
        }
        Ok(bounds)
    }

    fn request_virtual_desktop(&self, tx: CaptureSender) -> Result<()> {
        let backend = self.clone();
        std::thread::Builder::new()
            .name("pinframe-capture".into())
            .spawn(move || {
                let result = backend.capture_virtual_desktop_sync();
                if let Ok(frame) = &result {
                    tracing::debug!(
                        width = frame.width,
                        height = frame.height,
                        backend = %frame.backend,
                        elapsed_ms = frame.captured_at.elapsed().as_millis() as u64,
                        "抓取完成"
                    );
                }
                // 接收方可能已经放弃等待（超时退出），发送失败不算错误。
                let _ = tx.send(result);
            })
            .map_err(|err| PlatformError::Os(format!("创建捕获线程失败：{err}")))?;
        Ok(())
    }

    fn request_window(&self, _id: WindowId, _tx: CaptureSender) -> Result<()> {
        Err(PlatformError::NotImplemented("窗口抓取"))
    }
}

impl Pointer for WinBackend {
    fn cursor_position(&self) -> Result<PhysicalPoint> {
        let mut point = POINT { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut point) } == 0 {
            return Err(PlatformError::win32("读取光标位置", unsafe {
                GetLastError()
            }));
        }
        Ok(PhysicalPoint::new(point.x, point.y))
    }

    fn monitor_at(&self, p: PhysicalPoint) -> Result<Option<MonitorInfo>> {
        let point = POINT { x: p.x, y: p.y };
        let handle = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
        if handle == 0 {
            return Ok(None);
        }
        Ok(unsafe { monitor_info(handle) })
    }
}

impl ClipboardImage for WinBackend {
    fn read_image(&self) -> Result<Option<RawImage>> {
        read_dibv5()
    }

    fn write_image(&self, image: &RawImage) -> Result<()> {
        write_dibv5(image)?;

        // PNG 编码（1080p 约 40~80 ms）放后台补写：规格里的「剪贴板可用」以 DIB 就绪为准（§9.5）。
        self.join_png_writer();
        let image = image.clone();
        let spawned = std::thread::Builder::new()
            .name("pinframe-png".into())
            .spawn(move || {
                let started = Instant::now();
                match encode_png(&image) {
                    Ok(bytes) => match write_png_clipboard(&bytes) {
                        Ok(()) => tracing::debug!(
                            bytes = bytes.len(),
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "PNG 已补写到剪贴板"
                        ),
                        Err(err) => tracing::debug!(%err, "PNG 补写失败（DIB 仍可用）"),
                    },
                    Err(err) => tracing::debug!(%err, "PNG 编码失败（DIB 仍可用）"),
                }
            });
        match spawned {
            Ok(handle) => {
                *self
                    .png_writer
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handle);
            }
            Err(err) => tracing::debug!(%err, "无法创建 PNG 补写线程"),
        }
        Ok(())
    }

    fn write_text(&self, text: &str) -> Result<()> {
        let units = text
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let bytes = units.len() * 2;
        unsafe {
            open_clipboard_retry()?;
            EmptyClipboard();
            let memory = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if memory.is_null() {
                CloseClipboard();
                return Err(PlatformError::Os("分配剪贴板文本内存失败".into()));
            }
            let pointer = GlobalLock(memory) as *mut u16;
            if pointer.is_null() {
                GlobalFree(memory);
                CloseClipboard();
                return Err(PlatformError::Os("锁定剪贴板文本内存失败".into()));
            }
            std::ptr::copy_nonoverlapping(units.as_ptr(), pointer, units.len());
            GlobalUnlock(memory);
            // CF_UNICODETEXT = 13。
            if SetClipboardData(13, memory as isize) == 0 {
                let code = GetLastError();
                GlobalFree(memory);
                CloseClipboard();
                return Err(PlatformError::win32("写 CF_UNICODETEXT", code));
            }
            CloseClipboard();
        }
        Ok(())
    }

    fn has_png(&self) -> bool {
        let format = png_clipboard_format();
        format != 0 && unsafe { IsClipboardFormatAvailable(format) } != 0
    }

    fn flush_async(&self) {
        self.join_png_writer();
    }
}

impl HotkeyManager for WinBackend {
    fn register(&mut self, _id: HotkeyId, _combo: KeyCombo) -> Result<()> {
        Err(PlatformError::NotImplemented("全局热键（M5）"))
    }

    fn unregister_all(&mut self) {}
}

impl Autostart for WinBackend {
    fn enable(&self) -> Result<()> {
        Err(PlatformError::NotImplemented("开机自启（M5）"))
    }

    fn disable(&self) -> Result<()> {
        Err(PlatformError::NotImplemented("开机自启（M5）"))
    }

    fn is_enabled(&self) -> Result<bool> {
        Ok(false)
    }
}

// ── 显示器枚举 ───────────────────────────────────────────────────────────

unsafe extern "system" fn enum_monitor(
    handle: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> windows_sys::Win32::Foundation::BOOL {
    // 回调跨 FFI，任何 panic 都会中止进程，所以这里只做不会失败的 push。
    let collected = unsafe { &mut *(data as *mut Vec<MonitorInfo>) };
    if let Some(info) = unsafe { monitor_info(handle) } {
        collected.push(info);
    }
    TRUE
}

unsafe fn monitor_info(handle: HMONITOR) -> Option<MonitorInfo> {
    let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    if unsafe { GetMonitorInfoW(handle, &mut info) } == 0 {
        return None;
    }

    let mut dpi_x: u32 = 96;
    let mut dpi_y: u32 = 96;
    // 失败就按 96 DPI 处理：拿不到缩放比不该让整次枚举失败。
    unsafe { GetDpiForMonitor(handle, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };

    let rect = info.rcMonitor;
    Some(MonitorInfo {
        id: (handle as usize & 0xFFFF_FFFF) as u32,
        x: rect.left,
        y: rect.top,
        width: (rect.right - rect.left).max(0) as u32,
        height: (rect.bottom - rect.top).max(0) as u32,
        scale: dpi_x as f32 / 96.0,
        primary: info.dwFlags & MONITORINFOF_PRIMARY != 0,
        // 友好名称要 EnumDisplayDevicesW，M5 设置界面用到时再补。
        name: None,
    })
}

// ── 拼接 ────────────────────────────────────────────────────────────────

/// 把逐屏 WGC 结果拼成一块 `bounds` 大小的 RGBA 帧（§3.1 虚拟桌面坐标系）。
///
/// 显示器之间的空档（不同高度并排时会出现）填黑色不透明——用户看到的是
/// 一致的桌面背景，而不是未初始化内存。
fn compose_virtual_desktop(
    bounds: PhysicalRect,
    monitors: &[wgc::MonitorPixels],
) -> Result<Vec<u8>> {
    let stride = bounds.width as usize * 4;
    let mut out = vec![0u8; stride * bounds.height as usize];
    for pixel in out.as_chunks_mut::<4>().0 {
        pixel[3] = 0xFF;
    }

    for monitor in monitors {
        let expected = monitor.width as usize * monitor.height as usize * 4;
        if monitor.rgba.len() != expected {
            return Err(PlatformError::Os(format!(
                "WGC 帧长度不一致：{}x{} 需要 {expected} 字节，实际 {}",
                monitor.width,
                monitor.height,
                monitor.rgba.len()
            )));
        }

        let Some(clip) = bounds.intersection(monitor.rect) else {
            continue;
        };
        let source_x = (clip.x - monitor.rect.x) as usize;
        let source_y = (clip.y - monitor.rect.y) as usize;
        let dest_x = (clip.x - bounds.x) as usize;
        let dest_y = (clip.y - bounds.y) as usize;
        let width = clip.width as usize;
        let height = clip.height as usize;

        let source_stride = monitor.width as usize * 4;
        if source_x + width > monitor.width as usize || source_y + height > monitor.height as usize
        {
            return Err(PlatformError::Os(format!(
                "WGC 帧 {} 小于显示器矩形 {}",
                format_args!("{}x{}", monitor.width, monitor.height),
                monitor.rect
            )));
        }

        for row in 0..height {
            let source = (source_y + row) * source_stride + source_x * 4;
            let dest = (dest_y + row) * stride + dest_x * 4;
            out[dest..dest + width * 4].copy_from_slice(&monitor.rgba[source..source + width * 4]);
        }
    }

    Ok(out)
}

// ── GDI 抓屏 ────────────────────────────────────────────────────────────

/// 用 `BitBlt(SRCCOPY | CAPTUREBLT)` 抓 `rect`（`ScreenSpace` 物理像素）。
fn capture_rect_gdi(rect: PhysicalRect) -> Result<Vec<u8>> {
    let width = i32::try_from(rect.width)
        .map_err(|_| PlatformError::Os(format!("抓取宽度过大：{}", rect.width)))?;
    let height = i32::try_from(rect.height)
        .map_err(|_| PlatformError::Os(format!("抓取高度过大：{}", rect.height)))?;
    let byte_len = rect.width as usize * rect.height as usize * 4;

    unsafe {
        let screen = GetDC(0);
        if screen == 0 {
            return Err(PlatformError::win32("获取屏幕 DC", GetLastError()));
        }
        let screen = ScreenDc(screen);

        let memory = CreateCompatibleDC(screen.0);
        if memory == 0 {
            return Err(PlatformError::win32("创建内存 DC", GetLastError()));
        }
        let memory = MemoryDc(memory);

        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // 负高度 = top-down DIB，省一次行翻转。
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [std::mem::zeroed()],
        };

        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bitmap = CreateDIBSection(screen.0, &info, DIB_RGB_COLORS, &mut bits, 0, 0);
        if bitmap == 0 || bits.is_null() {
            return Err(PlatformError::win32("创建 DIB 段", GetLastError()));
        }
        let selected = SelectedBitmap {
            dc: memory.0,
            bitmap,
            previous: SelectObject(memory.0, bitmap as HGDIOBJ),
        };

        if BitBlt(
            memory.0,
            0,
            0,
            width,
            height,
            screen.0,
            rect.x,
            rect.y,
            SRCCOPY | CAPTUREBLT,
        ) == 0
        {
            return Err(PlatformError::win32("BitBlt 抓屏", GetLastError()));
        }

        // DIB 是 BGRA，对外一律 RGBA；alpha 补 255（桌面不透明）。
        let source = std::slice::from_raw_parts(bits as *const u8, byte_len);
        let mut rgba = source.to_vec();
        rgba.as_chunks_mut::<4>().0.iter_mut().for_each(|pixel| {
            pixel.swap(0, 2);
            pixel[3] = 0xFF;
        });

        drop(selected);
        drop(memory);
        drop(screen);
        Ok(rgba)
    }
}

/// `GetDC(0)` 的 RAII 释放。
struct ScreenDc(HDC);

impl Drop for ScreenDc {
    fn drop(&mut self) {
        unsafe {
            ReleaseDC(0, self.0);
        }
    }
}

/// 内存 DC 的 RAII 释放。
struct MemoryDc(HDC);

impl Drop for MemoryDc {
    fn drop(&mut self) {
        unsafe {
            DeleteDC(self.0);
        }
    }
}

/// 选入 DIB 后必须换回旧对象再删位图，否则位图仍被 DC 引用、不会真正释放。
struct SelectedBitmap {
    dc: HDC,
    bitmap: windows_sys::Win32::Graphics::Gdi::HBITMAP,
    previous: HGDIOBJ,
}

impl Drop for SelectedBitmap {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.previous);
            DeleteObject(self.bitmap as HGDIOBJ);
        }
    }
}

// ── 剪贴板 ──────────────────────────────────────────────────────────────

fn png_clipboard_format() -> u32 {
    unsafe { RegisterClipboardFormatW(PNG_FORMAT_NAME.as_ptr()) }
}

/// 打开剪贴板，按 §9.5 重试 10 × 10 ms。
fn open_clipboard_retry() -> Result<()> {
    for _ in 0..CLIPBOARD_RETRIES {
        if unsafe { OpenClipboard(0) } != 0 {
            return Ok(());
        }
        std::thread::sleep(CLIPBOARD_RETRY_INTERVAL);
    }
    Err(PlatformError::Os(format!(
        "打开剪贴板超时（被其他程序占用 {CLIPBOARD_RETRIES} 次）"
    )))
}

/// 读 `CF_DIBV5`（也接受 `CF_DIB` 的 32 位 DIB）→ `RawImage`。
///
/// 只支持 32 位：截图与绝大多数截图工具的产物都是 32 位，低位深转换留给 M4 真需要时再做。
fn read_dibv5() -> Result<Option<RawImage>> {
    unsafe {
        if IsClipboardFormatAvailable(CF_DIBV5) == 0 {
            return Ok(None);
        }

        open_clipboard_retry()?;

        let handle = GetClipboardData(CF_DIBV5);
        if handle == 0 {
            CloseClipboard();
            return Err(PlatformError::win32("读取剪贴板 DIB", GetLastError()));
        }

        let locked = GlobalLock(handle as *mut std::ffi::c_void) as *const u8;
        if locked.is_null() {
            CloseClipboard();
            return Err(PlatformError::win32("锁定剪贴板数据", GetLastError()));
        }

        let result = parse_dib(locked);
        GlobalUnlock(handle as *mut std::ffi::c_void);
        CloseClipboard();
        result
    }
}

/// 解析 clipboard 里那块 DIB。`header` 指向头部，格式见 BITMAPINFOHEADER / V5HEADER 前 40 字节。
unsafe fn parse_dib(header: *const u8) -> Result<Option<RawImage>> {
    let read_u32 = |offset: usize| unsafe {
        let mut bytes = [0u8; 4];
        std::ptr::copy_nonoverlapping(header.add(offset), bytes.as_mut_ptr(), 4);
        u32::from_ne_bytes(bytes)
    };

    let header_size = read_u32(0) as usize;
    let width = read_u32(4) as i32;
    let height = read_u32(8) as i32;
    // offset 12 是 biPlanes(u16) + biBitCount(u16) 打包在一个 u32 里。
    let bit_count = (read_u32(12) >> 16) as u16;
    if width <= 0 || height == 0 || (header_size != 40 && header_size != 124) {
        return Err(PlatformError::Os(format!(
            "无法解析剪贴板 DIB（header={header_size} width={width} height={height}）"
        )));
    }
    if bit_count != 32 {
        return Err(PlatformError::NotImplemented("非 32 位剪贴板图片"));
    }

    let width = width as usize;
    let height_abs = height.unsigned_abs() as usize;
    let stride = width * 4;
    let total = stride
        .checked_mul(height_abs)
        .ok_or_else(|| PlatformError::Os("剪贴板图片尺寸溢出".into()))?;

    let source = unsafe { std::slice::from_raw_parts(header.add(header_size), total) };
    let mut rgba = Vec::with_capacity(total);
    let top_down = height < 0;
    for row in 0..height_abs {
        let source_row = if top_down { row } else { height_abs - 1 - row };
        let start = source_row * stride;
        for pixel in source[start..start + stride].as_chunks::<4>().0 {
            rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 0xFF]);
        }
    }

    RawImage::from_rgba(width as u32, height_abs as u32, rgba)
        .map(Some)
        .ok_or_else(|| PlatformError::Os("剪贴板图片长度不一致".into()))
}

/// 写 `CF_DIBV5`：124 字节 `BITMAPV5HEADER` + bottom-up 的 BGRA 像素。
///
/// 用 `BI_RGB` 而不是规格书「推荐」的 `BI_BITFIELDS`：32 位 BI_RGB DIB 是所有
/// 目标应用（Word / 微信 / 旧程序）都能吃的写法，掩码写错反而会全黑。
/// PNG 由调用方在后台补写（§9.5）。
fn write_dibv5(image: &RawImage) -> Result<()> {
    let header_len = std::mem::size_of::<BITMAPV5HEADER>();
    let pixel_len = image.rgba.len();
    let total = header_len
        .checked_add(pixel_len)
        .ok_or_else(|| PlatformError::Os("剪贴板图像过大".into()))?;

    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, total);
        if handle.is_null() {
            return Err(PlatformError::win32("分配剪贴板内存", GetLastError()));
        }
        let destination = GlobalLock(handle) as *mut u8;
        if destination.is_null() {
            GlobalFree(handle);
            return Err(PlatformError::win32("锁定剪贴板内存", GetLastError()));
        }

        let mut header: BITMAPV5HEADER = std::mem::zeroed();
        header.bV5Size = header_len as u32;
        header.bV5Width = image.width as i32;
        // 正高度 = bottom-up，与下面按行倒序写入保持一致。
        header.bV5Height = image.height as i32;
        header.bV5Planes = 1;
        header.bV5BitCount = 32;
        header.bV5Compression = BI_RGB;
        header.bV5SizeImage = pixel_len as u32;

        std::ptr::copy_nonoverlapping(
            &header as *const BITMAPV5HEADER as *const u8,
            destination,
            header_len,
        );

        let stride = image.width as usize * 4;
        for row in 0..image.height as usize {
            let source_row = (image.height as usize - 1 - row) * stride;
            let target = destination.add(header_len + row * stride);
            for x in 0..image.width as usize {
                let source = image.rgba.as_ptr().add(source_row + x * 4);
                let pixel = std::slice::from_raw_parts(source, 4);
                *target.add(x * 4) = pixel[2];
                *target.add(x * 4 + 1) = pixel[1];
                *target.add(x * 4 + 2) = pixel[0];
                *target.add(x * 4 + 3) = pixel[3];
            }
        }

        GlobalUnlock(handle);

        if let Err(err) = open_clipboard_retry() {
            GlobalFree(handle);
            return Err(err);
        }
        EmptyClipboard();

        // 成功后所有权归系统，**不能**再 GlobalFree。
        let stored = SetClipboardData(CF_DIBV5, handle as isize);
        CloseClipboard();
        if stored == 0 {
            GlobalFree(handle);
            return Err(PlatformError::win32("写入剪贴板", GetLastError()));
        }
    }

    Ok(())
}

/// 把 PNG 字节补进剪贴板。**不能 `EmptyClipboard`**：DIB 已经在里面，
/// 清空会把用户此刻可粘贴的内容抹掉（§9.5 的「补写」语义）。
fn write_png_clipboard(bytes: &[u8]) -> Result<()> {
    let format = png_clipboard_format();
    if format == 0 {
        return Err(PlatformError::win32("注册 PNG 格式", unsafe {
            GetLastError()
        }));
    }

    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
        if handle.is_null() {
            return Err(PlatformError::win32("分配 PNG 内存", GetLastError()));
        }
        let destination = GlobalLock(handle) as *mut u8;
        if destination.is_null() {
            GlobalFree(handle);
            return Err(PlatformError::win32("锁定 PNG 内存", GetLastError()));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), destination, bytes.len());
        GlobalUnlock(handle);

        if let Err(err) = open_clipboard_retry() {
            GlobalFree(handle);
            return Err(err);
        }
        let stored = SetClipboardData(format, handle as isize);
        CloseClipboard();
        if stored == 0 {
            GlobalFree(handle);
            return Err(PlatformError::win32("写入 PNG 剪贴板", GetLastError()));
        }
    }

    Ok(())
}

/// RGBA8 → PNG（`ColorType::Rgba`，不做调色板/灰度优化，保持像素无损）。
fn encode_png(image: &RawImage) -> std::result::Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, image.width, image.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|err| format!("写 PNG 头失败：{err}"))?;
        writer
            .write_image_data(&image.rgba)
            .map_err(|err| format!("写 PNG 数据失败：{err}"))?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixels(rect: PhysicalRect, color: [u8; 4]) -> wgc::MonitorPixels {
        let rgba = std::iter::repeat_n(color, (rect.width * rect.height) as usize)
            .flatten()
            .collect();
        wgc::MonitorPixels::new(rect, rgba)
    }

    #[test]
    fn compose_places_monitors_at_screen_positions() {
        // 主屏 2x2 @(0,0) 红色，副屏在左边 1x1 @(-1,0) 绿色。
        let bounds = PhysicalRect::new(-1, 0, 3, 2);
        let monitors = vec![
            pixels(PhysicalRect::new(0, 0, 2, 2), [255, 0, 0, 255]),
            pixels(PhysicalRect::new(-1, 0, 1, 1), [0, 255, 0, 255]),
        ];

        let out = compose_virtual_desktop(bounds, &monitors).unwrap();
        assert_eq!(out.len(), 3 * 2 * 4);

        let at = |x: usize, y: usize| -> [u8; 4] {
            let start = (y * 3 + x) * 4;
            out[start..start + 4].try_into().unwrap()
        };
        assert_eq!(at(0, 0), [0, 255, 0, 255], "副屏在虚拟桌面最左列");
        assert_eq!(at(1, 0), [255, 0, 0, 255]);
        assert_eq!(at(2, 0), [255, 0, 0, 255]);
        assert_eq!(at(0, 1), [0, 0, 0, 255], "副屏只有 1 行，空档填黑");
    }

    #[test]
    fn compose_rejects_short_buffers() {
        let missing = wgc::MonitorPixels::new(PhysicalRect::new(0, 0, 2, 2), vec![0; 8]);
        let err = compose_virtual_desktop(PhysicalRect::new(0, 0, 2, 2), &[missing]).unwrap_err();
        assert!(err.to_string().contains("长度不一致"), "{err}");
    }

    #[test]
    fn adaptive_skips_wgc_once_after_three_slow_frames() {
        let adaptive = Adaptive::default();
        let threshold = Duration::from_millis(90);
        let slow = Duration::from_millis(120);
        let fast = Duration::from_millis(9);

        assert_eq!(
            adaptive.choose(CapturePreference::Auto),
            CaptureBackend::Wgc
        );
        assert_eq!(adaptive.record_wgc(slow, threshold), 1);
        assert_eq!(adaptive.record_wgc(slow, threshold), 2);
        assert_eq!(adaptive.record_wgc(slow, threshold), 3, "第三次触发降级");
        assert_eq!(
            adaptive.choose(CapturePreference::Auto),
            CaptureBackend::Gdi
        );
        assert_eq!(
            adaptive.choose(CapturePreference::Auto),
            CaptureBackend::Wgc,
            "只跳过下一次，之后给 WGC 自愈机会"
        );

        let _ = adaptive.record_wgc(fast, threshold);
        assert_eq!(adaptive.slow_streak(), 0, "正常帧清零连续计数");
    }

    #[test]
    fn adaptive_fast_frames_never_degrade() {
        let adaptive = Adaptive::default();
        let threshold = Duration::from_millis(90);
        for _ in 0..10 {
            assert_eq!(adaptive.record_wgc(Duration::from_millis(8), threshold), 0);
        }
        assert_eq!(
            adaptive.choose(CapturePreference::Auto),
            CaptureBackend::Wgc
        );
    }

    #[test]
    fn forced_preference_ignores_adaptive_state() {
        let adaptive = Adaptive::default();
        adaptive.record_failure();
        assert_eq!(adaptive.choose(CapturePreference::Wgc), CaptureBackend::Wgc);
        assert_eq!(adaptive.choose(CapturePreference::Gdi), CaptureBackend::Gdi);
        // 失败标记没有被 Wgc 分支消费掉，Auto 下一次仍然跳过 WGC。
        assert_eq!(
            adaptive.choose(CapturePreference::Auto),
            CaptureBackend::Gdi
        );
    }

    #[test]
    fn png_encoder_writes_valid_header() {
        let image = RawImage::from_rgba(2, 2, vec![10; 16]).unwrap();
        let bytes = encode_png(&image).unwrap();

        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        // IHDR：长度(4) + "IHDR" + 宽(4) + 高(4) + 位深(1) + 颜色类型(1)
        assert_eq!(&bytes[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 2);
        assert_eq!(u32::from_be_bytes(bytes[20..24].try_into().unwrap()), 2);
        assert_eq!(bytes[24], 8, "位深 8");
        assert_eq!(bytes[25], 6, "颜色类型 RGBA");
    }
}
