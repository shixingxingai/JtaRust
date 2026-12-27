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
    WinAutostart, WinFileDialog, WinHotkeys, WinSingleInstance, WinTray, attach_console,
    remove_legacy_autostart, trim_working_set,
};
pub use window::{WinWindow, flush_dwm_composition};

use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use jta_rust_core::geom::{PhysicalPoint, PhysicalRect};
use jta_rust_platform::{
    Autostart, CaptureBackend, CapturePreference, CaptureSender, CapturedFrame, ClipboardImage,
    HotkeyId, HotkeyManager, ImageSender, KeyCombo, MonitorInfo, PlatformError, Pointer, RawImage,
    Result, ScreenCapture, ScrollDirection, ScrollInput, WindowId,
};
use windows_sys::Win32::Foundation::{GetLastError, GlobalFree, LPARAM, POINT, RECT, TRUE};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_EXTENDED_FRAME_BOUNDS, DwmFlush, DwmGetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BITMAPV5HEADER, BitBlt, CAPTUREBLT,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    EnumDisplayMonitors, GetDC, GetDIBits, GetMonitorInfoW, GetObjectW, HBITMAP, HDC, HGDIOBJ,
    HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput,
};
use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, PostMessageW,
    SetCursorPos, SetForegroundWindow, WHEEL_DELTA, WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WindowFromPoint,
};

/// `MONITORINFOF_PRIMARY`。windows-sys 0.52 没导出这个常量，按月 SDK 的定义手写。
const MONITORINFOF_PRIMARY: u32 = 1;

/// 抓屏设备空闲多久后释放（与 UI 侧覆盖层/GPU 的空闲回收保持一致）。
const WGC_IDLE_RELEASE: Duration = Duration::from_secs(60);

/// `CF_DIBV5`（wingdi.h 里固定为 17）。单独开 `Win32_System_Ole` feature 只为拿一个
/// u16 常量不值得，这里直接写值。
const CF_DIBV5: u32 = 17;
/// `CF_DIB`（wingdi.h 固定为 8）。
const CF_DIB: u32 = 8;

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
///
/// 返回进程生命周期的只读切片：字体约 10 MB，每个 egui `Context`（覆盖层/设置/每张贴图）
/// 都通过 `FontData::from_static` 借用同一份字节，避免按窗口重复拷贝。
pub fn system_cjk_font() -> Option<&'static [u8]> {
    // 用 `Box<[u8]>` 静态缓存而不是 Arc：字节只读且进程内唯一，
    // 各窗口借用同一份数据，不做 per-context 拷贝。
    static FONT: OnceLock<Option<Box<[u8]>>> = OnceLock::new();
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
                    .map(Vec::into_boxed_slice)
            })
    })
    .as_deref()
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
    /// 当前系统无法关闭 WGC 采集边框（Win10 ≤19045）：Auto 下永久固定走 GDI，
    /// 避免每次抓屏屏幕边缘都闪一下采集边框。
    wgc_unusable: bool,
}

impl Adaptive {
    /// 决定这次走哪条路。`Auto` 下判据只有一条：上次是否被判定「WGC 太慢」。
    fn choose(&self, preference: CapturePreference) -> CaptureBackend {
        match preference {
            CapturePreference::Wgc => CaptureBackend::Wgc,
            CapturePreference::Gdi => CaptureBackend::Gdi,
            CapturePreference::Auto => {
                let mut inner = self.lock();
                if inner.wgc_unusable {
                    CaptureBackend::Gdi
                } else if inner.skip_wgc_once {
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

    /// 系统层能力缺失（Win10 无法关闭 WGC 采集边框）：Auto 永远不再尝试 WGC，
    /// 否则每次抓屏都会重新踩一次边框闪烁。用户显式 `backend = "wgc"` 仍可用。
    fn record_unusable(&self) {
        let mut inner = self.lock();
        inner.wgc_unusable = true;
        inner.skip_wgc_once = false;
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
    /// 第一次抓取 / 预热时才创建；空闲超时后释放，下一次抓取再重建。
    wgc: Arc<Mutex<Option<Arc<wgc::WgcWorker>>>>,
    /// 抓取代际：每次取 `worker()` 递增；空闲看门狗据此判断期间是否有新抓取。
    wgc_generation: Arc<AtomicU64>,
    /// 同一时间只允许一个空闲看门狗线程。
    wgc_watchdog: Arc<AtomicBool>,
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
            wgc: Arc::new(Mutex::new(None)),
            wgc_generation: Arc::new(AtomicU64::new(0)),
            wgc_watchdog: Arc::new(AtomicBool::new(false)),
            png_writer: Arc::new(Mutex::new(None)),
        }
    }

    pub fn name(&self) -> &'static str {
        "windows"
    }

    pub fn options(&self) -> WinOptions {
        self.options
    }

    /// 阻塞预热 WGC（CLI 一次性进程用；GUI 常驻进程按需初始化，不在启动阶段预热）。
    pub fn warm_up(&self) -> std::result::Result<(), String> {
        self.worker().warm()
    }

    fn worker(&self) -> Arc<wgc::WgcWorker> {
        // 代际递增发生在取 worker 时：空闲看门狗睡眠期间只要有新抓取，
        // 就不会误释放仍在使用的设备。
        self.wgc_generation.fetch_add(1, Ordering::AcqRel);
        let mut guard = self
            .wgc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .get_or_insert_with(|| Arc::new(wgc::WgcWorker::start()))
            .clone()
    }

    /// 一次抓取结束后启动空闲看门狗：`WGC_IDLE_RELEASE` 内没有新抓取就释放
    /// WGC 线程与 D3D11 设备，避免常驻进程长期占用几十 MB 私有内存。
    fn schedule_wgc_idle_release(&self) {
        if self.wgc_watchdog.swap(true, Ordering::AcqRel) {
            return;
        }
        let wgc = self.wgc.clone();
        let generation = self.wgc_generation.clone();
        let watchdog = self.wgc_watchdog.clone();
        let spawned = std::thread::Builder::new()
            .name("jta-rust-wgc-idle".into())
            .spawn(move || {
                // 每 10 秒核对一次代际：期间有新抓取就重新计时，连续空闲
                // `WGC_IDLE_RELEASE` 后才释放设备（避免把刚用过的设备拆掉重建）。
                let mut observed = generation.load(Ordering::Acquire);
                let mut idle = Duration::ZERO;
                loop {
                    std::thread::sleep(Duration::from_secs(10));
                    let current = generation.load(Ordering::Acquire);
                    if current != observed {
                        observed = current;
                        idle = Duration::ZERO;
                        continue;
                    }
                    idle += Duration::from_secs(10);
                    if idle >= WGC_IDLE_RELEASE {
                        let released = wgc
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .take()
                            .is_some();
                        if released {
                            tracing::info!(
                                seconds = WGC_IDLE_RELEASE.as_secs(),
                                "WGC 空闲超时，已释放抓屏设备"
                            );
                        }
                        break;
                    }
                }
                watchdog.store(false, Ordering::Release);
            });
        if let Err(err) = spawned {
            tracing::debug!(%err, "无法创建 WGC 空闲看门狗线程");
            self.wgc_watchdog.store(false, Ordering::Release);
        }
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
                    let border_unsupported = err.to_string().contains(wgc::BORDER_UNSUPPORTED);
                    tracing::warn!(%err, border_unsupported, "WGC 抓取失败，回退 GDI");
                    if border_unsupported {
                        tracing::warn!(
                            "系统无法关闭 WGC 采集边框（Win10），之后 Auto 固定走 GDI；\
                             需要 WGC 可在配置里显式设 [capture] backend = \"wgc\""
                        );
                        self.adaptive.record_unusable();
                    } else {
                        self.adaptive.record_failure();
                    }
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
        // 只有用户显式 `backend = "wgc"` 才允许带采集边框抓取；Auto 下边框闪屏视为不可用。
        let allow_border = self.options.preference == CapturePreference::Wgc;
        let frame = self
            .worker()
            .capture(self.options.include_cursor, allow_border)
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
            .name("jta-rust-capture".into())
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
                backend.schedule_wgc_idle_release();
            })
            .map_err(|err| PlatformError::Os(format!("创建捕获线程失败：{err}")))?;
        Ok(())
    }

    fn request_window(&self, _id: WindowId, _tx: CaptureSender) -> Result<()> {
        Err(PlatformError::NotImplemented("窗口抓取"))
    }

    fn request_region(&self, region: PhysicalRect, tx: ImageSender) -> Result<()> {
        // 只抓目标矩形本身：不再抓全虚拟桌面再裁剪（小选区也付出整块三屏内存），
        // 也不为每帧建立 WGC 捕获会话（Win10 边框与启动延迟的主要来源）。
        std::thread::Builder::new()
            .name("jta-rust-region".into())
            .spawn(move || {
                let result = capture_region_gdi_no_cursor(region);
                let _ = tx.send(result);
            })
            .map_err(|err| PlatformError::Os(format!("创建区域捕获线程失败：{err}")))?;
        Ok(())
    }

    fn request_region_no_cursor(&self, region: PhysicalRect, tx: ImageSender) -> Result<()> {
        // 长截图调用方（capture_region_once）本身就在后台采集线程里同步等结果：
        // 直接在当前线程抓目标区域再投递，不再每帧额外 spawn 一个 OS 线程。
        // BitBlt 本身不合成鼠标光标，天然满足「不把光标拼进长图」。
        let result = capture_region_gdi_no_cursor(region);
        let _ = tx.send(result);
        Ok(())
    }
}

impl ScrollInput for WinBackend {
    fn scroll_at(
        &self,
        point: PhysicalPoint,
        notches: i32,
        direction: ScrollDirection,
    ) -> Result<()> {
        if notches == 0 {
            return Ok(());
        }
        let notches = notches.clamp(-20, 20);
        let under = unsafe {
            WindowFromPoint(POINT {
                x: point.x,
                y: point.y,
            })
        };
        if under == 0 {
            return Err(PlatformError::Os("选区中心没有可接收滚轮的窗口".into()));
        }
        // 优先用消息投递：不移动用户光标、不抢焦点，目标窗口是否在前台都能收到。
        // 注意：一条 WM_MOUSEWHEEL 只代表「一格」，即使 wParam 里写多倍 delta，
        // WPF/Chromium 也只按一格处理；因此这里按 notches 逐条投递。
        let message = match direction {
            ScrollDirection::Vertical => WM_MOUSEWHEEL,
            ScrollDirection::Horizontal => WM_MOUSEHWHEEL,
        };
        let sign = notches.signum();
        let delta = match direction {
            // Windows 正滚轮 = 向上；对外约定正数 = 向页尾滚动。
            ScrollDirection::Vertical => -sign * WHEEL_DELTA as i32,
            ScrollDirection::Horizontal => sign * WHEEL_DELTA as i32,
        };
        let wparam = ((delta as i16 as u16) as usize) << 16;
        let lparam = (((point.y as i16 as u16) as usize) << 16) | (point.x as i16 as u16) as usize;
        let count = notches.unsigned_abs().min(20);
        let mut posted_all = true;
        for index in 0..count {
            if unsafe { PostMessageW(under, message, wparam, lparam as isize) } == 0 {
                posted_all = false;
                break;
            }
            // 连续 PostMessage 会被 WPF 合并成一次滚动；留出一帧让每条消息各自生效。
            if index + 1 < count {
                std::thread::sleep(Duration::from_millis(16));
            }
        }
        if !posted_all {
            // 极少数窗口没有消息循环/被 UIPI 拦住：退回真实输入作为兜底。
            // 这条路径会移动光标并把目标窗口提到前台，只在前者失败时使用。
            let root = unsafe { GetAncestor(under, GA_ROOT) };
            let target = if root == 0 { under } else { root };
            unsafe {
                let _ = SetForegroundWindow(target);
                if SetCursorPos(point.x, point.y) == 0 {
                    return Err(PlatformError::win32("移动光标", GetLastError()));
                }
            }
            std::thread::sleep(Duration::from_millis(30));
            for index in 0..count {
                let input = INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: 0,
                            dy: 0,
                            mouseData: delta as u32,
                            dwFlags: match direction {
                                ScrollDirection::Vertical => MOUSEEVENTF_WHEEL,
                                ScrollDirection::Horizontal => MOUSEEVENTF_HWHEEL,
                            },
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                let sent = unsafe { SendInput(1, &input, std::mem::size_of::<INPUT>() as i32) };
                if sent == 0 {
                    return Err(PlatformError::win32("发送滚轮事件", unsafe {
                        GetLastError()
                    }));
                }
                if index + 1 < count {
                    std::thread::sleep(Duration::from_millis(16));
                }
            }
        }
        Ok(())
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

    fn window_at(&self, p: PhysicalPoint) -> Result<Option<jta_rust_platform::WindowHit>> {
        unsafe {
            let point = POINT { x: p.x, y: p.y };
            let under = WindowFromPoint(point);
            if under == 0 {
                return Ok(None);
            }
            let root = GetAncestor(under, GA_ROOT);
            let hwnd = if root == 0 { under } else { root };
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            // 排除自身窗口（覆盖层、贴图、设置），避免点到自己。
            if pid == GetCurrentProcessId() {
                return Ok(None);
            }
            // DWM 扩展边框才是用户看到的窗口边缘（CAP-05）。
            let mut rect: RECT = std::mem::zeroed();
            let mut size = std::mem::size_of::<RECT>() as u32;
            let dwm_ok = DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS as u32,
                &mut rect as *mut RECT as *mut std::ffi::c_void,
                size,
            ) == 0;
            if !dwm_ok && GetWindowRect(hwnd, &mut rect) == 0 {
                return Err(PlatformError::win32("读取窗口矩形", GetLastError()));
            }
            let mut title = [0u16; 256];
            let length = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
            size = length.max(0) as u32;
            Ok(Some(jta_rust_platform::WindowHit {
                id: WindowId(hwnd as usize as u64),
                rect: PhysicalRect::new(
                    rect.left,
                    rect.top,
                    (rect.right - rect.left).max(0) as u32,
                    (rect.bottom - rect.top).max(0) as u32,
                ),
                title: (length > 0).then(|| String::from_utf16_lossy(&title[..size as usize])),
            }))
        }
    }
}

impl ClipboardImage for WinBackend {
    fn read_image(&self) -> Result<Option<RawImage>> {
        // §9.5 的读取顺序：PNG → CF_DIBV5 → CF_DIB → CF_BITMAP。
        // 某个格式存在但损坏时继续尝试下一个，最后才把错误抛给上层。
        let mut last_error = None;
        for result in [
            read_png_clipboard(),
            read_dib_clipboard(CF_DIBV5),
            read_dib_clipboard(CF_DIB),
            read_bitmap_clipboard(),
        ] {
            match result {
                Ok(Some(image)) => return Ok(Some(image)),
                Ok(None) => {}
                Err(err) => last_error = Some(err),
            }
        }
        match last_error {
            Some(err) => Err(err),
            None => Ok(None),
        }
    }

    fn write_image(&self, image: &RawImage) -> Result<()> {
        write_dibv5(image)?;

        // PNG 编码（1080p 约 40~80 ms）放后台补写：规格里的「剪贴板可用」以 DIB 就绪为准（§9.5）。
        self.join_png_writer();
        let image = image.clone();
        let spawned = std::thread::Builder::new()
            .name("jta-rust-png".into())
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

fn capture_region_gdi_no_cursor(region: PhysicalRect) -> Result<RawImage> {
    if region.width == 0 || region.height == 0 {
        return Err(PlatformError::Os(format!("抓取区域尺寸为 0：{region}")));
    }
    let rgba = capture_rect_gdi(region)?;
    RawImage::from_rgba(region.width, region.height, rgba)
        .ok_or_else(|| PlatformError::Os("区域抓图结果长度不一致".into()))
}

/// 用 `BitBlt(SRCCOPY | CAPTUREBLT)` 抓 `rect`（`ScreenSpace` 物理像素）。
fn capture_rect_gdi(rect: PhysicalRect) -> Result<Vec<u8>> {
    // 读屏幕 DC 前先等一次 DWM 合成：让 WDA 排除/窗口显隐/滚动像素更新反映到屏幕表面，
    // 降低抓到滚动中途撕裂帧或尚未生效的贴图显隐状态的概率。
    unsafe {
        let _ = DwmFlush();
    }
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

/// 读剪贴板里的 `PNG` 格式（Chrome / QQ / Firefox 常只提供这一种）。
fn read_png_clipboard() -> Result<Option<RawImage>> {
    let format = png_clipboard_format();
    if format == 0 || unsafe { IsClipboardFormatAvailable(format) } == 0 {
        return Ok(None);
    }
    unsafe {
        open_clipboard_retry()?;
        let handle = GetClipboardData(format);
        if handle == 0 {
            CloseClipboard();
            return Err(PlatformError::win32("读取剪贴板 PNG", GetLastError()));
        }
        let len = GlobalSize(handle as *mut std::ffi::c_void);
        let locked = GlobalLock(handle as *mut std::ffi::c_void) as *const u8;
        if locked.is_null() || len == 0 {
            CloseClipboard();
            return Err(PlatformError::Os("剪贴板 PNG 数据为空或无法锁定".into()));
        }
        let bytes = std::slice::from_raw_parts(locked, len).to_vec();
        GlobalUnlock(handle as *mut std::ffi::c_void);
        CloseClipboard();
        decode_png(&bytes).map(Some)
    }
}

fn decode_png(bytes: &[u8]) -> Result<RawImage> {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder
        .read_info()
        .map_err(|err| PlatformError::Os(format!("PNG 头解析失败：{err}")))?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| PlatformError::Os("PNG 尺寸超出解码上限".into()))?;
    let mut buffer = vec![0u8; size];
    let info = reader
        .next_frame(&mut buffer)
        .map_err(|err| PlatformError::Os(format!("PNG 解码失败：{err}")))?;
    let width = info.width;
    let height = info.height;
    let channels = match info.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Indexed => {
            return Err(PlatformError::NotImplemented("索引色 PNG 剪贴板"));
        }
    };
    let bytes_per_sample = match info.bit_depth {
        png::BitDepth::Eight => 1,
        png::BitDepth::Sixteen => 2,
        _ => {
            return Err(PlatformError::NotImplemented("不支持的 PNG 位深"));
        }
    };
    let pixel_bytes = channels * bytes_per_sample;
    let expected = width as usize * height as usize * pixel_bytes;
    if buffer.len() < expected {
        return Err(PlatformError::Os("PNG 解码结果长度不一致".into()));
    }
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for pixel in buffer[..expected].chunks(pixel_bytes) {
        let sample = |index: usize| -> u8 {
            let offset = index * bytes_per_sample;
            pixel[offset]
        };
        let (r, g, b, a) = match channels {
            1 => (sample(0), sample(0), sample(0), 255),
            2 => (sample(0), sample(0), sample(0), sample(1)),
            3 => (sample(0), sample(1), sample(2), 255),
            _ => (sample(0), sample(1), sample(2), sample(3)),
        };
        rgba.extend_from_slice(&[r, g, b, a]);
    }
    RawImage::from_rgba(width, height, rgba)
        .ok_or_else(|| PlatformError::Os("PNG 转 RGBA 后长度不一致".into()))
}

/// 读 `CF_DIBV5` / `CF_DIB` → `RawImage`。支持 24/32 位、bottom-up/top-down。
fn read_dib_clipboard(format: u32) -> Result<Option<RawImage>> {
    unsafe {
        if IsClipboardFormatAvailable(format) == 0 {
            return Ok(None);
        }
        open_clipboard_retry()?;
        let handle = GetClipboardData(format);
        if handle == 0 {
            CloseClipboard();
            return Err(PlatformError::win32("读取剪贴板 DIB", GetLastError()));
        }
        let len = GlobalSize(handle as *mut std::ffi::c_void);
        let locked = GlobalLock(handle as *mut std::ffi::c_void) as *const u8;
        if locked.is_null() || len < 40 {
            CloseClipboard();
            return Err(PlatformError::Os("剪贴板 DIB 数据为空".into()));
        }
        let bytes = std::slice::from_raw_parts(locked, len);
        let result = parse_dib(bytes);
        GlobalUnlock(handle as *mut std::ffi::c_void);
        CloseClipboard();
        result
    }
}

/// 解析 clipboard 里那块 DIB。`bytes` 是完整数据（含头），所有偏移都做边界检查。
fn parse_dib(bytes: &[u8]) -> Result<Option<RawImage>> {
    fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
        let slice = bytes.get(offset..offset + 4)?;
        Some(u32::from_ne_bytes(slice.try_into().ok()?))
    }
    fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
        let slice = bytes.get(offset..offset + 2)?;
        Some(u16::from_ne_bytes(slice.try_into().ok()?))
    }

    let header_size =
        read_u32(bytes, 0).ok_or_else(|| PlatformError::Os("DIB 头被截断".into()))? as usize;
    let width = read_u32(bytes, 4).unwrap_or(0) as i32;
    let height = read_u32(bytes, 8).unwrap_or(0) as i32;
    let planes = read_u16(bytes, 12).unwrap_or(0);
    let bit_count = read_u16(bytes, 14).unwrap_or(0);
    let compression = read_u32(bytes, 16).unwrap_or(0);
    if header_size < 40
        || header_size > bytes.len()
        || width <= 0
        || height == 0
        || planes != 1
        || !matches!(bit_count, 24 | 32)
        || !matches!(compression, 0 | 3)
    {
        return Err(PlatformError::Os(format!(
            "无法解析剪贴板 DIB（header={header_size} width={width} height={height} bits={bit_count} compression={compression}）"
        )));
    }
    if bit_count == 24 && compression != 0 {
        return Err(PlatformError::NotImplemented("24 位压缩 DIB"));
    }

    let width = width as usize;
    let height_abs = height.unsigned_abs() as usize;
    let stride = (width * bit_count as usize).div_ceil(32) * 4;
    let total = stride
        .checked_mul(height_abs)
        .ok_or_else(|| PlatformError::Os("剪贴板图片尺寸溢出".into()))?;
    let pixels = bytes
        .get(header_size..header_size + total)
        .ok_or_else(|| PlatformError::Os("剪贴板 DIB 像素数据被截断".into()))?;

    let mut rgba = Vec::with_capacity(width * height_abs * 4);
    let top_down = height < 0;
    for row in 0..height_abs {
        let source_row = if top_down { row } else { height_abs - 1 - row };
        let start = source_row * stride;
        let row_bytes = &pixels[start..start + stride];
        if bit_count == 32 {
            for pixel in row_bytes.as_chunks::<4>().0 {
                rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 0xFF]);
            }
        } else {
            for pixel in row_bytes.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 0xFF]);
            }
        }
    }

    RawImage::from_rgba(width as u32, height_abs as u32, rgba)
        .map(Some)
        .ok_or_else(|| PlatformError::Os("剪贴板图片长度不一致".into()))
}

/// 读 `CF_BITMAP`：用 `GetDIBits` 转成 32 位 top-down RGBA，兼容 24 位位图。
fn read_bitmap_clipboard() -> Result<Option<RawImage>> {
    const CF_BITMAP: u32 = 2;
    unsafe {
        if IsClipboardFormatAvailable(CF_BITMAP) == 0 {
            return Ok(None);
        }
        open_clipboard_retry()?;
        let handle = GetClipboardData(CF_BITMAP);
        if handle == 0 {
            CloseClipboard();
            return Err(PlatformError::win32("读取剪贴板位图", GetLastError()));
        }
        let mut bitmap: BITMAP = std::mem::zeroed();
        let copied = GetObjectW(
            handle as HGDIOBJ,
            std::mem::size_of::<BITMAP>() as i32,
            &mut bitmap as *mut BITMAP as *mut std::ffi::c_void,
        );
        if copied == 0 || bitmap.bmWidth <= 0 || bitmap.bmHeight <= 0 {
            CloseClipboard();
            return Err(PlatformError::Os("剪贴板位图信息无效".into()));
        }
        let width = bitmap.bmWidth;
        let height = bitmap.bmHeight;
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut pixels = vec![0u8; width as usize * height as usize * 4];
        let dc = GetDC(0);
        if dc == 0 {
            CloseClipboard();
            return Err(PlatformError::win32("获取屏幕 DC", GetLastError()));
        }
        let lines = GetDIBits(
            dc,
            handle as HBITMAP,
            0,
            height as u32,
            pixels.as_mut_ptr() as *mut std::ffi::c_void,
            &mut info,
            DIB_RGB_COLORS,
        );
        ReleaseDC(0, dc);
        CloseClipboard();
        if lines == 0 {
            return Err(PlatformError::win32("GetDIBits", GetLastError()));
        }
        let mut rgba = pixels;
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
            pixel[3] = 0xFF;
        }
        RawImage::from_rgba(width as u32, height as u32, rgba)
            .map(Some)
            .ok_or_else(|| PlatformError::Os("剪贴板位图长度不一致".into()))
    }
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
        // §6.1：PNG 后台补写用 Fast，不追求最小体积；DIB 已经可粘贴。
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|err| format!("写 PNG 头失败：{err}"))?;
        writer
            .write_image_data(&image.rgba)
            .map_err(|err| format!("写 PNG 数据失败：{err}"))?;
    }
    Ok(out)
}

/// 从虚拟桌面帧中裁剪一个严格位于范围内的矩形（单测辅助；生产区域直抓见 `capture_region_gdi_no_cursor`）。
#[cfg(test)]
fn crop_frame(frame: &CapturedFrame, region: PhysicalRect) -> Result<RawImage> {
    if !frame.bounds().contains_rect(region) {
        return Err(PlatformError::Os(format!(
            "区域 {region} 超出抓取范围 {}",
            frame.bounds()
        )));
    }
    let src_stride = frame.width as usize * 4;
    let row_bytes = region.width as usize * 4;
    let x = (region.x - frame.origin_x) as usize;
    let mut rgba = Vec::with_capacity(row_bytes * region.height as usize);
    for row in 0..region.height as usize {
        let y = (region.y - frame.origin_y) as usize + row;
        let start = y * src_stride + x * 4;
        rgba.extend_from_slice(&frame.rgba[start..start + row_bytes]);
    }
    RawImage::from_rgba(region.width, region.height, rgba)
        .ok_or_else(|| PlatformError::Os("区域裁剪结果长度不一致".into()))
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
    fn crops_region_from_virtual_desktop_frame() {
        // 3×2 帧：每个像素存 (x, y) 便于校验偏移。
        let mut rgba = Vec::new();
        for y in 0..2u8 {
            for x in 0..3u8 {
                rgba.extend_from_slice(&[x, y, 0, 255]);
            }
        }
        let frame = CapturedFrame {
            width: 3,
            height: 2,
            origin_x: -1,
            origin_y: 10,
            rgba: Arc::from(rgba.into_boxed_slice()),
            monitors: Vec::new(),
            backend: CaptureBackend::Gdi,
            captured_at: Instant::now(),
        };
        let out = crop_frame(&frame, PhysicalRect::new(0, 11, 2, 1)).unwrap();
        assert_eq!((out.width, out.height), (2, 1));
        assert_eq!(&*out.rgba, &[1, 1, 0, 255, 2, 1, 0, 255]);
    }

    #[test]
    fn crop_rejects_region_outside_frame() {
        let frame = CapturedFrame {
            width: 2,
            height: 2,
            origin_x: 0,
            origin_y: 0,
            rgba: Arc::from(vec![0u8; 16].into_boxed_slice()),
            monitors: Vec::new(),
            backend: CaptureBackend::Gdi,
            captured_at: Instant::now(),
        };
        assert!(crop_frame(&frame, PhysicalRect::new(1, 1, 4, 4)).is_err());
    }

    #[test]
    fn region_capture_rejects_zero_size_without_touching_screen_dc() {
        assert!(capture_region_gdi_no_cursor(PhysicalRect::new(0, 0, 0, 100)).is_err());
        assert!(capture_region_gdi_no_cursor(PhysicalRect::new(0, 0, 100, 0)).is_err());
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
    fn adaptive_unusable_wgc_sticks_to_gdi_but_forced_wgc_still_works() {
        let adaptive = Adaptive::default();
        adaptive.record_unusable();
        assert_eq!(
            adaptive.choose(CapturePreference::Auto),
            CaptureBackend::Gdi,
            "无法关闭采集边框后 Auto 永久降级 GDI，不再每屏闪边框"
        );
        assert_eq!(
            adaptive.choose(CapturePreference::Auto),
            CaptureBackend::Gdi
        );
        assert_eq!(
            adaptive.choose(CapturePreference::Wgc),
            CaptureBackend::Wgc,
            "显式指定 wgc 仍保留原抓取能力"
        );
        assert_eq!(adaptive.choose(CapturePreference::Gdi), CaptureBackend::Gdi);
        assert_eq!(
            adaptive.choose(CapturePreference::Auto),
            CaptureBackend::Gdi,
            "强制 WGC 的尝试不会清掉不可用标记"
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

    fn dib_header(header_size: u32, width: i32, height: i32, bits: u16) -> Vec<u8> {
        let mut bytes = vec![0u8; header_size as usize];
        bytes[0..4].copy_from_slice(&header_size.to_le_bytes());
        bytes[4..8].copy_from_slice(&width.to_le_bytes());
        bytes[8..12].copy_from_slice(&height.to_le_bytes());
        bytes[12..14].copy_from_slice(&1u16.to_le_bytes());
        bytes[14..16].copy_from_slice(&bits.to_le_bytes());
        bytes[16..20].copy_from_slice(&0u32.to_le_bytes());
        bytes
    }

    #[test]
    fn parse_dib_reads_32bit_top_down_and_rejects_truncated() {
        let mut bytes = dib_header(40, 2, -2, 32);
        // 两行，每行 2 个 BGRA：红、绿 / 蓝、白。
        bytes.extend_from_slice(&[
            0, 0, 255, 0, 0, 255, 0, 0, // B,G,R,A（alpha 会被补成 255）
            255, 0, 0, 0, 255, 255, 255, 0,
        ]);
        let image = parse_dib(&bytes).unwrap().unwrap();
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(&image.rgba[0..4], &[255, 0, 0, 255]);
        assert_eq!(&image.rgba[8..12], &[0, 0, 255, 255]);
        assert_eq!(&image.rgba[12..16], &[255, 255, 255, 255]);

        assert!(parse_dib(&bytes[..50]).is_err(), "截断的 DIB 必须拒绝");
        let bad_header = dib_header(40, 2, 2, 16);
        assert!(parse_dib(&bad_header).is_err(), "不支持的位深必须拒绝");
    }

    #[test]
    fn parse_dib_reads_24bit_bottom_up_with_stride() {
        let mut bytes = dib_header(40, 1, 1, 24);
        // 1x1 24bpp 行按 4 字节对齐：B,G,R,pad。
        bytes.extend_from_slice(&[0, 0, 255, 0]);
        let image = parse_dib(&bytes).unwrap().unwrap();
        assert_eq!((image.width, image.height), (1, 1));
        assert_eq!(image.rgba.as_ref(), &[255, 0, 0, 255]);
    }

    #[test]
    fn decode_png_supports_rgba_and_rgb() {
        for color in [png::ColorType::Rgba, png::ColorType::Rgb] {
            let mut out = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut out, 2, 1);
                encoder.set_color(color);
                encoder.set_depth(png::BitDepth::Eight);
                let mut writer = encoder.write_header().unwrap();
                let data: Vec<u8> = if color == png::ColorType::Rgba {
                    vec![255, 0, 0, 255, 0, 255, 0, 128]
                } else {
                    vec![255, 0, 0, 0, 255, 0]
                };
                writer.write_image_data(&data).unwrap();
            }
            let image = decode_png(&out).unwrap();
            assert_eq!((image.width, image.height), (2, 1));
            assert_eq!(&image.rgba[0..4], &[255, 0, 0, 255]);
            let alpha = image.rgba[7];
            assert_eq!(
                alpha,
                if color == png::ColorType::Rgba {
                    128
                } else {
                    255
                }
            );
        }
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
