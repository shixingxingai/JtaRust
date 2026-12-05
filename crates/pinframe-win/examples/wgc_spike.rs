//! S0 spike：Windows.Graphics.Capture（WGC）首帧延迟与环境依赖。
//!
//! 这是**验证程序**，不进产物：`cargo run -p pinframe-win --example wgc_spike`。
//! 结论写进 `docs/s0-spike.md`；通过后再决定 WGC 是否接进生产路径（规格书 §9.1 / §14 S0）。

use std::time::{Duration, Instant};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, POINT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromPoint};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::Interface;

fn main() -> windows::core::Result<()> {
    let _ = unsafe {
        windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        )
    };

    // ── 冷启动阶段：进程第一次抓屏时这些都要付一次钱 ─────────────────────
    let cold = Instant::now();

    let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTONEAREST) };
    assert!(!monitor.is_invalid(), "拿不到主显示器句柄");

    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(monitor)? };
    let size = item.Size()?;
    println!(
        "目标 {}x{}；WinRT interop + CreateForMonitor {:?}",
        size.Width,
        size.Height,
        cold.elapsed()
    );

    let device_started = Instant::now();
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
        )?;
    }
    let device = device.expect("D3D11 设备为空");
    let dxgi: windows::Win32::Graphics::Dxgi::IDXGIDevice = device.cast()?;
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? };
    let direct_device: windows::Graphics::DirectX::Direct3D11::IDirect3DDevice =
        inspectable.cast()?;
    let context = unsafe { device.GetImmediateContext() }?;
    println!("D3D11 设备 + 立即上下文 {:?}", device_started.elapsed());

    // ── 热路径：预热后每次「新建会话 → 首帧 → 读回」的真实成本 ──────────
    println!("\n热路径（复用 device / item，每次新建 pool+session）：");
    let mut samples: Vec<Duration> = Vec::new();
    for round in 0..3 {
        let total = Instant::now();

        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &direct_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        // Win11 默认给捕获对象画一圈黄框，会录进截图里，必须关掉。
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(false);

        let (sender, receiver) = std::sync::mpsc::channel();
        let handler =
            TypedEventHandler::<Direct3D11CaptureFramePool, windows::core::IInspectable>::new(
                move |_pool, _args| {
                    let _ = sender.send(());
                    Ok(())
                },
            );
        pool.FrameArrived(&handler)?;
        let start = Instant::now();
        session.StartCapture()?;
        receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("5 秒内没有等到第一帧");
        let first_frame = start.elapsed();

        let frame = pool.TryGetNextFrame()?;
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };

        let read_started = Instant::now();
        let (width, height, non_zero, checksum) = readback(&device, &context, &texture)?;
        let readback_time = read_started.elapsed();

        let _ = session.Close();
        let _ = pool.Close();
        samples.push(first_frame + readback_time);
        println!(
            "  第 {} 轮：首帧 {:?}，读回 {:?}，合计 {:?}（{}x{}，非零像素={}，校验和={}）",
            round + 1,
            first_frame,
            readback_time,
            total.elapsed(),
            width,
            height,
            non_zero,
            checksum
        );
    }

    let best = samples.iter().min().copied().unwrap_or_default();
    println!("\n热路径最优（首帧 + 读回）：≈{best:?}");
    println!(
        "冷启动一次性成本（interop + device + context）：≈{:?}",
        cold.elapsed()
    );
    Ok(())
}

/// 拷到 staging 纹理再 Map，返回 (宽, 高, 是否有非零像素, 抽样校验和)。
fn readback(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
) -> windows::core::Result<(u32, u32, bool, u64)> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    let mut staging_desc = desc;
    staging_desc.Usage = D3D11_USAGE_STAGING;
    staging_desc.BindFlags = 0;
    staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    staging_desc.MiscFlags = 0;

    let mut staging = None;
    unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging))? };
    let staging = staging.expect("staging 纹理为空");

    unsafe { context.CopyResource(&staging, texture) };
    let mut mapped = Default::default();
    unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };

    let len = desc.Width as usize * desc.Height as usize * 4;
    let bytes = unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, len) };
    let non_zero = bytes.iter().any(|byte| *byte != 0);
    let checksum: u64 = bytes
        .iter()
        .step_by(4093)
        .map(|byte| u64::from(*byte))
        .sum();
    unsafe { context.Unmap(&staging, 0) };

    Ok((desc.Width, desc.Height, non_zero, checksum))
}
