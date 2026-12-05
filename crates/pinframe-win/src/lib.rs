//! Windows 平台实现。
//!
//! M1 切片：显示器枚举、GDI 截屏、剪贴板写入。WGC 捕获与热键/托盘/自启仍待后续里程碑。
//!
//! 依赖选择见根 `Cargo.toml`：`windows-sys` 固定在 0.52（raw-dylib 之前的版本线），
//! 因为本机 GNU 工具链调 `dlltool` 会被 raw-dylib 链接方式卡住（规格书 §7.1 / R16）。
//! 因此这里只能写 `unsafe` 的 Win32 调用，**不得**把句柄泄漏到上层。

use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::sync::Arc;
use std::sync::Once;
use std::time::{Duration, Instant};

use pinframe_core::geom::{PhysicalPoint, PhysicalRect};
use pinframe_platform::{
    Autostart, CaptureBackend, CaptureSender, CapturedFrame, ClipboardImage, HotkeyId,
    HotkeyManager, KeyCombo, MonitorInfo, PlatformError, Pointer, RawImage, Result, ScreenCapture,
    WindowId,
};
use windows_sys::Win32::Foundation::{GetLastError, GlobalFree, HWND, LPARAM, POINT, RECT, TRUE};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BITMAPV5HEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC,
    GetMonitorInfoW, HDC, HGDIOBJ, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint, ReleaseDC, SRCCOPY, SelectObject,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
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

/// 剪贴板是全局独占资源，被别的进程占用时按规格书 §9.5 重试：10 次 × 10 ms。
const CLIPBOARD_RETRIES: u32 = 10;
const CLIPBOARD_RETRY_INTERVAL: Duration = Duration::from_millis(10);

static DPI_AWARE: Once = Once::new();

#[derive(Debug, Default, Clone, Copy)]
pub struct WinBackend;

impl WinBackend {
    pub fn new() -> Self {
        // 进程级 DPI 感知必须在任何窗口/显示器查询之前设置（§3.1）。
        DPI_AWARE.call_once(|| unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        });
        Self
    }

    pub fn name(&self) -> &'static str {
        "windows"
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

        let rgba = capture_rect_gdi(bounds)?;

        Ok(CapturedFrame {
            width: bounds.width,
            height: bounds.height,
            origin_x: bounds.x,
            origin_y: bounds.y,
            rgba: Arc::from(rgba.into_boxed_slice()),
            monitors,
            backend: CaptureBackend::Gdi,
            captured_at: started,
        })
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
        let backend = *self;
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
        write_dibv5(image)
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
    let mut info: MONITORINFO = unsafe { zeroed() };
    info.cbSize = size_of::<MONITORINFO>() as u32;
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
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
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
            bmiColors: [zeroed()],
        };

        let mut bits: *mut c_void = std::ptr::null_mut();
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
        let mut rgba = Vec::with_capacity(byte_len);
        for pixel in source.as_chunks::<4>().0 {
            rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 0xFF]);
        }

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

/// 读 `CF_DIBV5`（也接受 `CF_DIB` 的 32 位 DIB）→ `RawImage`。
///
/// 只支持 32 位：截图与绝大多数截图工具的产物都是 32 位，低位深转换留给 M4 真需要时再做。
fn read_dibv5() -> Result<Option<RawImage>> {
    unsafe {
        if IsClipboardFormatAvailable(CF_DIBV5) == 0 {
            return Ok(None);
        }

        let mut opened = false;
        for _ in 0..CLIPBOARD_RETRIES {
            if OpenClipboard(0) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(CLIPBOARD_RETRY_INTERVAL);
        }
        if !opened {
            return Err(PlatformError::Os(format!(
                "打开剪贴板超时（被其他程序占用 {} 次）",
                CLIPBOARD_RETRIES
            )));
        }

        let handle = GetClipboardData(CF_DIBV5);
        if handle == 0 {
            CloseClipboard();
            return Err(PlatformError::win32("读取剪贴板 DIB", GetLastError()));
        }

        let locked = GlobalLock(handle as *mut c_void) as *const u8;
        if locked.is_null() {
            CloseClipboard();
            return Err(PlatformError::win32("锁定剪贴板数据", GetLastError()));
        }

        let result = parse_dib(locked);
        GlobalUnlock(handle as *mut c_void);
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
/// 不写 PNG：v1 不做延迟渲染，异步 PNG 补写在 M2 与编码线程一起做（§9.5）。
fn write_dibv5(image: &RawImage) -> Result<()> {
    let header_len = size_of::<BITMAPV5HEADER>();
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

        let mut header: BITMAPV5HEADER = zeroed();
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

        let mut opened = false;
        for _ in 0..CLIPBOARD_RETRIES {
            if OpenClipboard(0) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(CLIPBOARD_RETRY_INTERVAL);
        }
        if !opened {
            GlobalFree(handle);
            return Err(PlatformError::Os(format!(
                "打开剪贴板超时（被其他程序占用 {} 次）",
                CLIPBOARD_RETRIES
            )));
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

/// 仅供集成测试构造 `HWND` 之外的 Win32 调用占位，避免在 lib 里留死代码告警。
#[allow(dead_code)]
fn _assert_handle_size(hwnd: HWND) -> isize {
    hwnd
}
