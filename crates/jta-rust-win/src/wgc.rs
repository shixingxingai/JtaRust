//! `Windows.Graphics.Capture`（WGC）逐显示器抓取。
//!
//! **为什么要一个常驻线程**：WGC 的一次性成本（COM 初始化 + D3D11 设备 + WinRT interop）
//! 实测约 150 ms（`docs/s0-spike.md`）。这段成本必须发生在启动预热，而不是用户按下热键时，
//! 所以设备与 interop 放在一个长期存活的 worker 线程里，热键路径只投递任务并等首帧。
//!
//! 线程内自己枚举显示器（`HMONITOR` 是线程内的原生句柄，不往上层泄漏），
//! 每台显示器各抓一帧后交给 `lib.rs` 拼接成虚拟桌面坐标系。
//!
//! 依赖说明：WGC 是 WinRT API，`windows-sys` 只覆盖 Win32，因此这里用官方 `windows`
//! crate；其余 Win32 调用仍在 `windows-sys` 上（见根 `Cargo.toml` 与规格书 §7.1）。

use std::cell::RefCell;
use std::collections::HashMap;
use std::mem::size_of;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use jta_rust_core::geom::PhysicalRect;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};
use windows::core::{BOOL, Interface};

/// 等首帧的上限。§9.1 的热键预算是 45~120 ms，超出就说明这次 WGC 没戏，
/// 直接回退 GDI 比让用户盯着旧画面强。
const FRAME_TIMEOUT: Duration = Duration::from_millis(500);

/// Win10（≤19045）没有 `GraphicsCaptureSession.IsBorderRequired`（需 build 20348+）：
/// 调用失败时系统会在整个捕获会话期间给被抓显示器画一圈彩色采集边框，Win10 上
/// 表现为每次抓屏屏幕边缘闪一下。Auto 路径不允许这种闪屏，带这个标记回退 GDI。
pub(crate) const BORDER_UNSUPPORTED: &str = "系统不支持关闭 WGC 采集边框";

/// 预热等待上限（含线程启动 + 设备创建）。
const WARM_TIMEOUT: Duration = Duration::from_secs(5);

/// 一台显示器的一次抓取结果（通常的 BGRA→RGBA 已转换完成）。
#[derive(Debug)]
pub(crate) struct MonitorPixels {
    /// 该显示器在 `ScreenSpace` 下的矩形（物理像素）。
    pub rect: PhysicalRect,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl MonitorPixels {
    /// 单测构造用：尺寸必须与 `rgba` 长度一致。
    #[cfg(test)]
    pub fn new(rect: PhysicalRect, rgba: Vec<u8>) -> Self {
        Self {
            rect,
            width: rect.width,
            height: rect.height,
            rgba,
        }
    }
}

/// 一次虚拟桌面抓取的原始结果（未拼接）。
#[derive(Debug)]
pub(crate) struct WgcFrame {
    pub bounds: PhysicalRect,
    pub monitors: Vec<MonitorPixels>,
    /// 各屏首帧耗时的最大值——自适应降级按它判定（§9.1）。
    pub first_frame: Duration,
    pub readback: Duration,
    /// 建池 + 建会话 + 关会话的累计时间（不含线程启动，也不含首帧等待）。
    pub setup: Duration,
}

enum Job {
    Warm(Sender<Result<(), String>>),
    Capture {
        include_cursor: bool,
        /// 是否允许「系统无法关闭采集边框」时仍然使用 WGC（仅用户显式指定 wgc）。
        allow_border: bool,
        reply: Sender<Result<WgcFrame, String>>,
    },
}

/// WGC worker 的句柄。线程在第一次 `start` 时创建，之后常驻。
pub(crate) struct WgcWorker {
    jobs: Sender<Job>,
}

impl WgcWorker {
    pub fn start() -> Self {
        let (jobs, queue) = channel();
        // 线程创建失败是启动期的硬错误：返回一个发不出任务的 worker，
        // 上层每次捕获都会回退 GDI，功能不受影响。
        match std::thread::Builder::new()
            .name("jta-rust-wgc".into())
            .spawn(move || worker(queue))
        {
            Ok(_) => Self { jobs },
            Err(err) => {
                tracing::error!(%err, "创建 WGC 线程失败，将一直走 GDI");
                let (jobs, _dead) = channel();
                Self { jobs }
            }
        }
    }

    /// 阻塞预热：把 COM / D3D11 设备 / interop 建好。失败信息用于日志与降级决策。
    pub fn warm(&self) -> Result<(), String> {
        let (reply, receiver) = channel();
        self.jobs
            .send(Job::Warm(reply))
            .map_err(|_| "WGC 线程已退出".to_string())?;
        receiver
            .recv_timeout(WARM_TIMEOUT)
            .map_err(|_| "WGC 预热超时".to_string())?
    }

    pub fn capture(&self, include_cursor: bool, allow_border: bool) -> Result<WgcFrame, String> {
        let (reply, receiver) = channel();
        self.jobs
            .send(Job::Capture {
                include_cursor,
                allow_border,
                reply,
            })
            .map_err(|_| "WGC 线程已退出".to_string())?;
        receiver
            .recv_timeout(FRAME_TIMEOUT * 4)
            .map_err(|_| "等待 WGC 抓取超时".to_string())?
    }
}

fn worker(queue: Receiver<Job>) {
    let context = Context::new().map_err(|err| {
        tracing::warn!(%err, "WGC 初始化失败");
        err
    });

    for job in queue {
        match job {
            Job::Warm(reply) => {
                let result = context.as_ref().map(|_| ()).map_err(|err| err.clone());
                let _ = reply.send(result);
            }
            Job::Capture {
                include_cursor,
                allow_border,
                reply,
            } => {
                let result = match &context {
                    Ok(context) => context.capture(include_cursor, allow_border),
                    Err(err) => Err(err.clone()),
                };
                let _ = reply.send(result);
            }
        }
    }
}

/// worker 线程独占的 WGC 环境。
struct Context {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    direct: IDirect3DDevice,
    interop: IGraphicsCaptureItemInterop,
    /// `CreateForMonitor` 实测 30~35 ms，是 WGC 最贵的一步；同一个显示器句柄
    /// 不变就复用捕获对象。显示器热插拔 / 改分辨率后句柄或矩形会变，条目被刷新。
    items: RefCell<HashMap<isize, CachedItem>>,
}

struct CachedItem {
    rect: PhysicalRect,
    item: GraphicsCaptureItem,
}

impl Context {
    fn new() -> Result<Self, String> {
        // FreeThreaded 帧池不依赖消息泵，MTA 足够；已经在别的套间里也无妨。
        if let Err(err) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
            tracing::debug!(%err, "WGC 线程 COM 初始化返回错误，继续尝试");
        }

        // §9.1：RDP 会话里 WGC 可能出黑帧，启动时一次性判定后固定走 GDI。
        if unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0 {
            return Err("远程桌面会话，按 §9.1 固定走 GDI".into());
        }

        let supported = GraphicsCaptureSession::IsSupported()
            .map_err(|err| format!("查询 WGC 支持失败：{err}"))?;
        if !supported {
            return Err("系统不支持 Windows.Graphics.Capture（需 Win10 1803+）".into());
        }

        let mut device = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        }
        .map_err(|err| format!("创建 D3D11 设备失败：{err}"))?;
        let device = device.ok_or("D3D11 设备为空")?;

        let dxgi: windows::Win32::Graphics::Dxgi::IDXGIDevice = device
            .cast()
            .map_err(|err| format!("取 DXGI 设备失败：{err}"))?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .map_err(|err| format!("创建 WinRT Direct3D 设备失败：{err}"))?;
        let direct: IDirect3DDevice = inspectable
            .cast()
            .map_err(|err| format!("转换为 IDirect3DDevice 失败：{err}"))?;
        let context = unsafe { device.GetImmediateContext() }
            .map_err(|err| format!("取 D3D11 立即上下文失败：{err}"))?;

        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|err| format!("取 GraphicsCaptureItem interop 失败：{err}"))?;

        Ok(Self {
            device,
            context,
            direct,
            interop,
            items: RefCell::new(HashMap::new()),
        })
    }

    fn capture(&self, include_cursor: bool, allow_border: bool) -> Result<WgcFrame, String> {
        let targets = enumerate_monitors()?;
        if targets.is_empty() {
            return Err("没有可捕获的显示器".into());
        }

        let bounds = targets
            .iter()
            .fold(PhysicalRect::ZERO, |acc, (_, rect)| acc.union(*rect));

        // 拓扑变化（热插拔、改分辨率）后旧条目不能再信：按当前枚举保留。
        self.items.borrow_mut().retain(|key, cached| {
            targets
                .iter()
                .any(|(handle, rect)| *key == handle_key(*handle) && cached.rect == *rect)
        });

        let mut monitors = Vec::with_capacity(targets.len());
        let mut first_frame = Duration::ZERO;
        let mut readback = Duration::ZERO;
        let mut setup = Duration::ZERO;
        for (handle, rect) in targets {
            let (pixels, first, read, setup_time) =
                self.capture_monitor(handle, rect, include_cursor, allow_border)?;
            first_frame = first_frame.max(first);
            readback += read;
            setup += setup_time;
            monitors.push(pixels);
        }

        Ok(WgcFrame {
            bounds,
            monitors,
            first_frame,
            readback,
            setup,
        })
    }

    fn capture_monitor(
        &self,
        handle: HMONITOR,
        rect: PhysicalRect,
        include_cursor: bool,
        allow_border: bool,
    ) -> Result<(MonitorPixels, Duration, Duration, Duration), String> {
        let lookup_started = Instant::now();
        let cached = self.lookup_item(handle, rect);
        let reused = cached.is_some();
        let item = match cached {
            Some(item) => item,
            None => self.create_item(handle, rect)?,
        };
        // 命中缓存时这一步接近 0；未命中则把 CreateForMonitor 的 30~35 ms 记进去。
        let item_time = lookup_started.elapsed();

        let mut result = match self.capture_with_item(
            &item,
            rect,
            include_cursor,
            allow_border,
            Instant::now(),
            reused,
        ) {
            Ok(result) => result,
            // 不支持关闭采集边框是系统能力问题，重建捕获对象无济于事。
            Err(err) if reused && !err.contains(BORDER_UNSUPPORTED) => {
                // 缓存的捕获对象可能已随拓扑变化失效：丢掉重建一次再试。
                tracing::debug!(%err, "复用捕获对象失败，重建后重试");
                self.items.borrow_mut().remove(&handle_key(handle));
                let rebuild_started = Instant::now();
                let item = self.create_item(handle, rect)?;
                let rebuild_time = rebuild_started.elapsed();
                let mut result = self
                    .capture_with_item(
                        &item,
                        rect,
                        include_cursor,
                        allow_border,
                        Instant::now(),
                        false,
                    )
                    .map_err(|err| format!("重建捕获对象后仍失败：{err}"))?;
                result.3 += rebuild_time;
                result
            }
            Err(err) => return Err(err),
        };
        result.3 += item_time;
        Ok(result)
    }

    fn lookup_item(&self, handle: HMONITOR, rect: PhysicalRect) -> Option<GraphicsCaptureItem> {
        let items = self.items.borrow();
        items
            .get(&handle_key(handle))
            .filter(|cached| cached.rect == rect)
            .map(|cached| cached.item.clone())
    }

    fn create_item(
        &self,
        handle: HMONITOR,
        rect: PhysicalRect,
    ) -> Result<GraphicsCaptureItem, String> {
        let phase = Instant::now();
        let item: GraphicsCaptureItem = unsafe { self.interop.CreateForMonitor(handle) }
            .map_err(|err| format!("为显示器创建捕获对象失败：{err}"))?;
        tracing::debug!(item_ms = phase.elapsed().as_millis() as u64, "创建捕获对象");
        self.items.borrow_mut().insert(
            handle_key(handle),
            CachedItem {
                rect,
                item: item.clone(),
            },
        );
        Ok(item)
    }

    fn capture_with_item(
        &self,
        item: &GraphicsCaptureItem,
        rect: PhysicalRect,
        include_cursor: bool,
        allow_border: bool,
        setup_started: Instant,
        reused: bool,
    ) -> Result<(MonitorPixels, Duration, Duration, Duration), String> {
        let phase = Instant::now();
        let size = item
            .Size()
            .map_err(|err| format!("读取捕获对象尺寸失败：{err}"))?;
        let item_ms = phase.elapsed().as_millis() as u64;
        let phase = Instant::now();

        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &self.direct,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .map_err(|err| format!("创建帧池失败：{err}"))?;
        let pool_ms = phase.elapsed().as_millis() as u64;
        let phase = Instant::now();
        let session = pool
            .CreateCaptureSession(item)
            .map_err(|err| format!("创建捕获会话失败：{err}"))?;
        let session_ms = phase.elapsed().as_millis() as u64;
        tracing::debug!(item_ms, pool_ms, session_ms, reused, "WGC 会话建立各阶段");

        // Win11 默认给被捕获对象画黄框，会录进截图里；光标默认不抓（§9.6）。
        // Win10（≤19045）没有这个 API：调用失败时系统会在会话期间给显示器画
        // 一圈采集边框。Auto 路径（allow_border=false）直接报错交回上层固定降级 GDI；
        // 用户显式指定 WGC 时保留抓屏能力（边框可见）。
        if session.SetIsBorderRequired(false).is_err() && !allow_border {
            let _ = session.Close();
            let _ = pool.Close();
            return Err(BORDER_UNSUPPORTED.to_owned());
        }
        let _ = session.SetIsCursorCaptureEnabled(include_cursor);

        let (arrived_tx, arrived_rx) = channel();
        let handler =
            TypedEventHandler::<Direct3D11CaptureFramePool, windows::core::IInspectable>::new(
                move |_pool, _args| {
                    let _ = arrived_tx.send(());
                    Ok(())
                },
            );
        pool.FrameArrived(&handler)
            .map_err(|err| format!("注册帧回调失败：{err}"))?;

        let setup_time = setup_started.elapsed();
        let started = Instant::now();
        session
            .StartCapture()
            .map_err(|err| format!("启动捕获失败：{err}"))?;
        arrived_rx
            .recv_timeout(FRAME_TIMEOUT)
            .map_err(|_| format!("{} ms 内没有等到首帧", FRAME_TIMEOUT.as_millis()))?;
        let first_frame = started.elapsed();

        let frame = pool
            .TryGetNextFrame()
            .map_err(|err| format!("取帧失败：{err}"))?;
        let access: IDirect3DDxgiInterfaceAccess = frame
            .Surface()
            .map_err(|err| format!("取帧表面失败：{err}"))?
            .cast()
            .map_err(|err| format!("帧表面转换失败：{err}"))?;
        // `Surface()` 是 WinRT 的 IDirect3DSurface，不能直接 cast 成纹理，
        // 必须经 DxgiInterfaceAccess（S0 spike 踩过：E_NOINTERFACE）。
        let texture: ID3D11Texture2D =
            unsafe { access.GetInterface() }.map_err(|err| format!("取 D3D11 纹理失败：{err}"))?;

        let read_started = Instant::now();
        let (width, height, rgba) = readback(&self.device, &self.context, &texture)?;
        let readback_time = read_started.elapsed();

        let _ = session.Close();
        let _ = pool.Close();

        if width != rect.width || height != rect.height {
            tracing::debug!(
                captured = format_args!("{width}x{height}"),
                monitor = %rect,
                "WGC 帧尺寸与显示器矩形不一致，按实际尺寸拼接"
            );
        }

        Ok((
            MonitorPixels {
                rect,
                width,
                height,
                rgba,
            },
            first_frame,
            readback_time,
            setup_time,
        ))
    }
}

fn handle_key(handle: HMONITOR) -> isize {
    handle.0 as isize
}

/// 枚举显示器并带回 `HMONITOR` 句柄（只在 worker 线程内使用）。
fn enumerate_monitors() -> Result<Vec<(HMONITOR, PhysicalRect)>, String> {
    let mut collected: Vec<(HMONITOR, PhysicalRect)> = Vec::new();
    let data = LPARAM(&mut collected as *mut Vec<(HMONITOR, PhysicalRect)> as isize);
    unsafe { EnumDisplayMonitors(None, None, Some(collect_monitor), data) }
        .ok()
        .map_err(|err| format!("枚举显示器失败：{err}"))?;
    collected.sort_by_key(|(_, rect)| (rect.x, rect.y));
    Ok(collected)
}

unsafe extern "system" fn collect_monitor(
    handle: HMONITOR,
    _dc: HDC,
    _clip: *mut RECT,
    data: LPARAM,
) -> BOOL {
    // 回调跨 FFI，任何 panic 都会中止进程，所以这里只做不会失败的 push。
    let collected = unsafe { &mut *(data.0 as *mut Vec<(HMONITOR, PhysicalRect)>) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(handle, &mut info) }.as_bool() {
        let rect = info.rcMonitor;
        collected.push((
            handle,
            PhysicalRect::new(
                rect.left,
                rect.top,
                (rect.right - rect.left).max(0) as u32,
                (rect.bottom - rect.top).max(0) as u32,
            ),
        ));
    }
    BOOL(1)
}

/// 拷到 staging 纹理再 `Map`，转成紧排的 RGBA8。
///
/// 必须按 `RowPitch` 逐行读：D3D11 的 staging 行尾可能有填充，
/// 按 `Width * 4` 当 stride 会读串行（spike 里刚好没padding，生产代码不能赌）。
fn readback(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
) -> Result<(u32, u32, Vec<u8>), String> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    if desc.Width == 0 || desc.Height == 0 {
        return Err("WGC 帧尺寸为 0".into());
    }

    let mut staging_desc = desc;
    staging_desc.Usage = D3D11_USAGE_STAGING;
    staging_desc.BindFlags = 0;
    staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    staging_desc.MiscFlags = 0;
    staging_desc.ArraySize = 1;
    staging_desc.MipLevels = 1;

    let mut staging = None;
    unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
        .map_err(|err| format!("创建 staging 纹理失败：{err}"))?;
    let staging = staging.ok_or("staging 纹理为空")?;

    unsafe { context.CopyResource(&staging, texture) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .map_err(|err| format!("映射 staging 纹理失败：{err}"))?;

    let width = desc.Width;
    let height = desc.Height;
    let row_len = width as usize * 4;
    let mut rgba = Vec::with_capacity(row_len * height as usize);
    for row in 0..height as usize {
        let base = unsafe { (mapped.pData as *const u8).add(row * mapped.RowPitch as usize) };
        let pixels = unsafe { std::slice::from_raw_parts(base, row_len) };
        let start = rgba.len();
        rgba.extend_from_slice(pixels);
        // 原地换 B/R：比逐像素 push 四个字节快一个量级（1080p 差 20~40 ms）。
        rgba[start..]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .for_each(|pixel| {
                pixel.swap(0, 2);
                pixel[3] = 0xFF;
            });
    }

    unsafe { context.Unmap(&staging, 0) };
    Ok((width, height, rgba))
}
