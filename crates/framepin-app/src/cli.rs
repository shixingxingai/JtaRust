//! 命令行入口（规格书 §6.6）。
//!
//! 无参数 = GUI。带参数时**不建窗口**，在控制台里跑完就退出，
//! 这样脚本、快捷方式、第三方工具可以直接调用，也不会因为起窗口抢焦点。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use framepin_core::geom::PhysicalRect;
use framepin_core::i18n::{Key, tr};
use framepin_platform::{
    CapturePreference, ClipboardImage, FileDialog, Pointer, RawImage, SaveOptions, ScreenCapture,
    SingleInstance,
};
use framepin_win::{WinBackend, WinFileDialog, WinOptions, WinSingleInstance};

/// 等一次抓取的上限。4K 三屏在慢机上也要几秒余量，超过就是真的卡住了。
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Gui,
    Probe,
    Capture,
    CaptureFull,
    /// `--pin <file>`：把本地 PNG/JPG 贴到屏幕（SYS-08）。
    PinFile(String),
    Version,
    Help,
    ResetConfig,
}

impl Command {
    fn label(&self) -> &'static str {
        match self {
            Command::Probe => "--probe",
            Command::Capture => "--capture",
            Command::CaptureFull => "--capture-full",
            Command::PinFile(_) => "--pin",
            Command::Version => "--version",
            Command::Help => "--help",
            Command::ResetConfig => "--reset-config",
            Command::Gui => "GUI",
        }
    }
}

/// 纯函数，方便单测：参数非法返回人话，不要 panic。
pub fn parse(args: &[String]) -> std::result::Result<Command, String> {
    let mut chosen: Option<Command> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let parsed = if arg == "--pin" {
            let file = iter
                .next()
                .ok_or_else(|| "--pin 后面需要跟一个图片路径".to_string())?;
            Command::PinFile(file.clone())
        } else {
            match arg.as_str() {
                "--probe" => Command::Probe,
                "--capture" => Command::Capture,
                "--capture-full" => Command::CaptureFull,
                "--version" | "-V" => Command::Version,
                "--help" | "-h" => Command::Help,
                "--reset-config" => Command::ResetConfig,
                other => return Err(format!("未知参数：{other}")),
            }
        };
        if let Some(previous) = &chosen {
            return Err(format!(
                "一次只能指定一个模式（已有 {}，又给了 {arg}）",
                previous.label()
            ));
        }
        chosen = Some(parsed);
    }
    Ok(chosen.unwrap_or(Command::Gui))
}

pub fn run() -> Result<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = match parse(&args) {
        Ok(command) => command,
        Err(message) => {
            eprintln!("{message}\n");
            print_help();
            return Ok(2);
        }
    };

    // §6.6 / §9.7：截图、全屏、贴图参数在单实例约束下必须转发给已有实例。
    // `--probe` 是开发诊断（要读本进程的控制台与耗时），`--version/--help/--reset-config`
    // 是本进程直接处理的例外。
    let forwardable = matches!(
        &command,
        Command::Capture | Command::CaptureFull | Command::PinFile(_)
    );
    let _single_guard = if forwardable {
        let single = WinSingleInstance::new(Arc::new(|_args: Vec<String>| {}));
        match single.acquire() {
            Ok(true) => Some(single),
            Ok(false) => {
                single
                    .forward(&args)
                    .context("把命令行转发给已有实例失败")?;
                println!("已转发给正在运行的 FramePin 实例");
                return Ok(0);
            }
            Err(err) => {
                // 单实例检查失败不应阻断用户显式发起的截图。
                eprintln!("单实例检查失败（{err}），本次按独立进程执行");
                None
            }
        }
    } else {
        None
    };

    match command {
        Command::Help => {
            print_help();
            Ok(0)
        }
        Command::Version => {
            println!(
                "FramePin {} ({} {})",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH
            );
            Ok(0)
        }
        Command::ResetConfig => reset_config(),
        Command::Gui => {
            crate::gui::run()?;
            Ok(0)
        }
        Command::Probe => probe(),
        Command::Capture => capture_overlay(),
        Command::CaptureFull => capture_full(),
        Command::PinFile(path) => pin_file(&path),
    }
}

fn print_help() {
    println!(
        "FramePin {} — 截图 + 贴图\n\
         \n\
         用法：framepin [选项]\n\
         \n\
         不带参数            常驻托盘，监听全局热键与托盘菜单\n\
         --probe             打印显示器/虚拟桌面信息，实测一次抓屏耗时\n\
         --capture           冻结屏幕并打开选区覆盖层（等同按 F1）；拖拽选区后回车或双击复制\n\
         --capture-full      截取光标所在显示器并复制到剪贴板（不进覆盖层）\n\
         --pin <file>        把本地 PNG/JPG 贴到屏幕（Esc 关闭，Shift+Esc 关全部）\n\
         --reset-config      备份配置文件并重建默认设置\n\
         --version, -V       打印版本\n\
         --help, -h          显示本帮助",
        env!("CARGO_PKG_VERSION")
    );
}

/// `#RRGGBB` → RGB；不合法时回退产品强调色（§9.6 `[annotate]`）。
fn parse_color(value: &str) -> [u8; 3] {
    let value = value.trim().trim_start_matches('#');
    if value.len() != 6 {
        return [0xFF, 0x3B, 0x30];
    }
    let channel =
        |range: std::ops::Range<usize>| u8::from_str_radix(&value[range], 16).unwrap_or(0xFF);
    [channel(0..2), channel(2..4), channel(4..6)]
}

fn init_logging() -> Result<crate::logging::LogGuard> {
    let dir = crate::paths::log_dir()?;
    crate::logging::init(&dir)
}

fn load_config() -> Result<crate::config::Config> {
    let path = crate::paths::config_path()?;
    crate::config::Config::load_or_create(&path)
}

/// 按配置装配后端（`[capture] backend` / `include_cursor` / 降级阈值）。
fn backend_from_config(config: &crate::config::Config) -> WinBackend {
    WinBackend::with_options(WinOptions {
        preference: config.capture.preference(),
        include_cursor: config.capture.include_cursor,
        wgc_slow_threshold: Duration::from_millis(config.capture.wgc_slow_threshold_ms.max(1)),
    })
}

fn probe() -> Result<i32> {
    let _guard = init_logging()?;
    let config = load_config()?;
    let backend = backend_from_config(&config);

    let monitors = backend.monitors().context("枚举显示器失败")?;
    println!("平台后端：{}", backend.name());
    println!("抓取偏好：{}", backend.options().preference);

    // 预热与计时分开：冷启动（COM + D3D11 + interop）约 150 ms，不该算进热键路径。
    if backend.options().preference != CapturePreference::Gdi {
        let warm = std::time::Instant::now();
        match backend.warm_up() {
            Ok(()) => println!("WGC 预热：ok，用时 {} ms", warm.elapsed().as_millis()),
            Err(err) => println!("WGC 预热：失败（{err}），抓取将走 GDI"),
        }
    }
    println!("显示器：{} 台", monitors.len());
    for monitor in &monitors {
        println!(
            "  id=0x{:08x} {}x{} @({}, {}) 缩放 {:.0}%{}",
            monitor.id,
            monitor.width,
            monitor.height,
            monitor.x,
            monitor.y,
            monitor.scale * 100.0,
            if monitor.primary { "（主屏）" } else { "" }
        );
    }

    let bounds = backend.virtual_desktop_bounds()?;
    println!("虚拟桌面：{bounds}");

    let started = std::time::Instant::now();
    let frame = capture_once(&backend)?;
    let elapsed = started.elapsed();

    println!(
        "抓取：{}x{} origin=({}, {}) 后端={} 长度校验={}",
        frame.width,
        frame.height,
        frame.origin_x,
        frame.origin_y,
        frame.backend,
        if frame.is_len_consistent() {
            "ok"
        } else {
            "不一致"
        }
    );
    let checksum: u64 = frame
        .rgba
        .iter()
        .step_by(4093)
        .map(|byte| u64::from(*byte))
        .sum();
    println!(
        "耗时：{} ms（含线程启动）；抽样校验和 {checksum}",
        elapsed.as_millis()
    );

    // 第二次抓取才是热键真实会走的路（含 WGC 会话重建，不含线程启动与设备创建）。
    let warm = std::time::Instant::now();
    let second = capture_once(&backend)?;
    println!(
        "热路径（第二次抓取）：{} ms，后端={}，尺寸 {}x{}",
        warm.elapsed().as_millis(),
        second.backend,
        second.width,
        second.height
    );

    let cursor = backend.cursor_position()?;
    if let Some(monitor) = backend.monitor_at(cursor)? {
        println!(
            "光标：({}, {}) 在 {}x{} @({}, {}) 上",
            cursor.x, cursor.y, monitor.width, monitor.height, monitor.x, monitor.y
        );
    }

    // 排障用：设 FRAMEPIN_DUMP=<path.bmp> 把这次冻结帧落盘，人眼确认没抓错/没串色。
    if let Some(path) = std::env::var_os("FRAMEPIN_DUMP") {
        let (width, height, rgba) = match std::env::var("FRAMEPIN_DUMP_RECT")
            .ok()
            .and_then(|spec| parse_rect(&spec))
        {
            Some(rect) => crop_rgba(
                frame.width,
                frame.height,
                frame.origin_x,
                frame.origin_y,
                &frame.rgba,
                rect,
            )
            .unwrap_or_else(|| (frame.width, frame.height, frame.rgba.to_vec())),
            None => (frame.width, frame.height, frame.rgba.to_vec()),
        };
        let image = RawImage::from_rgba(width, height, rgba).context("冻结帧长度不一致")?;
        let path = std::path::PathBuf::from(path);
        write_bmp(&path, &image)?;
        println!("已写出 BMP：{}（{}x{}）", path.display(), width, height);
    }

    // 顺带自检剪贴板通道：`--capture-full` 之后跑一次 probe 就能确认 DIB 写进去又能读回来。
    match backend.read_image() {
        Ok(Some(image)) => println!(
            "剪贴板：有图 {}x{}，PNG 格式={}",
            image.width,
            image.height,
            if backend.has_png() { "有" } else { "无" }
        ),
        Ok(None) => println!("剪贴板：当前无 CF_DIBV5 图片"),
        Err(err) => println!("剪贴板：读取失败（{err}）"),
    }

    Ok(0)
}

/// `--pin <file>`：解码本地 PNG/JPG，按配置预算创建贴图窗口（SYS-08）。
fn pin_file(path: &str) -> Result<i32> {
    let _guard = init_logging()?;
    let config = load_config()?;
    let decoded = image::open(path).with_context(|| format!("读取图片失败：{path}"))?;
    let rgba = decoded.to_rgba8();
    let image = RawImage::from_rgba(rgba.width(), rgba.height(), rgba.into_raw())
        .context("图片解码结果长度不一致")?;
    if !framepin_ui::pin::budget_allows(
        0,
        0,
        &image,
        config.pin.max_windows as usize,
        config.pin.max_total_megapixels,
    ) {
        anyhow::bail!("图片尺寸超出贴图总像素预算");
    }
    let backend = backend_from_config(&config);
    let cursor = framepin_win::cursor_position()
        .map(|point| framepin_core::geom::PhysicalPoint::new(point.x, point.y));
    let monitor_id = cursor
        .and_then(|point| backend.monitor_at(point).ok().flatten())
        .map(|monitor| monitor.id);
    let item = framepin_ui::pin::PinImage {
        image,
        position: cursor,
        placement: None,
        monitor_id,
        persist_key: None,
    };
    let clipboard = framepin_win::clipboard_writer();
    let options = framepin_ui::pin::PinOptions {
        font: framepin_win::system_cjk_font(),
        opacity: config.pin.default_opacity,
        shadow: config.pin.shadow,
        scale_step: config.pin.scale_step,
        host: Some(Arc::new(crate::gui::AppPinHost)),
        copy: Some(Arc::new(move |image| {
            if let Err(err) = clipboard.write_image(image) {
                eprintln!("贴图复制失败：{err}");
            }
        })),
        save: None,
    };
    framepin_ui::pin::run_pins(vec![item], options)?;
    Ok(0)
}

/// 冻结屏幕 → 覆盖层选区 → 裁剪 → 剪贴板。等价于规格书的 CAP-01/CAP-03 交互，
/// 只是触发方式暂时是命令行（全局热键在 M5）。
fn capture_overlay() -> Result<i32> {
    let _guard = init_logging()?;
    // 与抓屏并行预热 GPU：适配器枚举 ~270 ms，放在抓屏前启动能把这段遮掉大半。
    framepin_ui::overlay::prewarm_gpu();
    let config = load_config()?;
    let backend = backend_from_config(&config);

    let frame = capture_once(&backend)?;
    // 带上显示器矩形：覆盖层里 `Ctrl+Shift+A` 要按光标所在屏全选（CAP-06）。
    let frozen = framepin_ui::overlay::FrozenFrame::from(frame.clone());

    let started = std::time::Instant::now();
    // 同一份字体同时给 egui 预览与 tiny-skia/ab_glyph 导出，避免「编辑时与导出后不一致」。
    let font = framepin_win::system_cjk_font();
    let options = framepin_ui::overlay::OverlayOptions {
        font,
        color: parse_color(&config.annotate.default_color),
        width: u32::from(config.annotate.default_width).clamp(1, 20),
        magnifier_zoom: config.capture.magnifier_zoom,
        auto_copy_on_enter: config.capture.auto_copy_on_enter,
        font_size: f32::from(config.annotate.font_size).clamp(8.0, 96.0),
        recent_colors: config
            .annotate
            .recent_colors
            .iter()
            .map(|value| parse_color(value))
            .collect(),
        preselect: None,
        copy_text: {
            let clipboard = backend.clone();
            Some(std::sync::Arc::new(move |text: &str| {
                if let Err(err) = clipboard.write_text(text) {
                    eprintln!("复制色值失败：{err}");
                }
            }))
        },
        window_at: {
            let pointer = backend.clone();
            Some(std::sync::Arc::new(move |point| {
                pointer.window_at(point).ok().flatten().map(|hit| hit.rect)
            }))
        },
        ime_position: None,
        // CLI 是独立进程，拿不到窗口句柄；IME 定位只在常驻 GUI 里接线。
        host: None,
    };
    let outcome = framepin_ui::overlay::run(frozen, options).context("覆盖层运行失败")?;
    let (result, save, pin) = match outcome {
        framepin_ui::overlay::Outcome::Cancelled => {
            println!("已取消（未写入剪贴板）");
            return Ok(0);
        }
        framepin_ui::overlay::Outcome::Selected(result) => (result, false, false),
        framepin_ui::overlay::Outcome::Save(result) => (result, true, false),
        framepin_ui::overlay::Outcome::Pin(result) => (result, false, true),
        framepin_ui::overlay::Outcome::LongCapture(_) => {
            println!("长截图需要常驻 GUI 模式（无参数启动 FramePin）");
            return Ok(0);
        }
    };
    let rect = result.rect;

    let (width, height, cropped) = crop_rgba(
        frame.width,
        frame.height,
        frame.origin_x,
        frame.origin_y,
        &frame.rgba,
        rect,
    )
    .with_context(|| format!("选区 {rect} 不在冻结帧 {} 内", frame.bounds()))?;
    // M3：提交时按 z 序用 CPU 光栅化标注，越界图元由 core 裁掉（ANN-10）。
    let rgba = framepin_core::annotation::render_annotations(
        &cropped,
        width,
        height,
        framepin_core::geom::PhysicalPoint::new(rect.x, rect.y),
        &result.doc,
        font,
    )
    .map_err(anyhow::Error::msg)
    .context("标注光栅化失败")?;
    let image = RawImage::from_rgba(width, height, rgba).context("成品图长度不一致")?;

    if save {
        // OUT-02：只落盘，不动剪贴板（「另存为」的语义）。
        let format = framepin_core::export::encode_for_format(&config.output.format);
        let options = SaveOptions {
            default_name: crate::save::suggested_name(&config)?,
            extension: format.to_owned(),
            filter_name: tr(Key::SaveDialogFilter).to_owned(),
        };
        let Some(path) = WinFileDialog.save_file(&options)? else {
            println!("已取消保存");
            return Ok(0);
        };
        crate::save::save_image_to(&path, &image, &config).context("另存为失败")?;
        if config.output.copy_path_after_save
            && let Err(err) = backend.write_text(&path.display().to_string())
        {
            eprintln!("复制文件路径失败：{err}");
        }
        println!(
            "已保存：{}（{}x{}，标注 {} 个，覆盖层用时 {} ms）",
            path.display(),
            width,
            height,
            result.doc.len(),
            started.elapsed().as_millis()
        );
    } else if pin {
        // CLI 是一次性进程：没有常驻贴图窗口，退化成「复制成品图」并给出提示。
        backend.write_image(&image).context("写入剪贴板失败")?;
        backend.flush_async();
        println!(
            "已生成贴图内容（{}x{}，标注 {} 个）；CLI 模式请运行无参 GUI 后用 Ctrl+T 贴到屏幕",
            width,
            height,
            result.doc.len()
        );
    } else {
        backend.write_image(&image).context("写入剪贴板失败")?;
        // 进程即将退出，必须等 PNG 补写落袋，否则线程被直接杀掉（§9.5 双格式）。
        backend.flush_async();
        println!(
            "已复制选区：{}x{} @({}, {})，标注 {} 个，覆盖层用时 {} ms",
            width,
            height,
            rect.x,
            rect.y,
            result.doc.len(),
            started.elapsed().as_millis()
        );
    }
    Ok(0)
}

fn capture_full() -> Result<i32> {
    let _guard = init_logging()?;
    let config = load_config()?;
    let backend = backend_from_config(&config);

    let frame = capture_once(&backend)?;
    let cursor = backend.cursor_position()?;
    let target = backend
        .monitor_at(cursor)?
        .map_or_else(|| frame.bounds(), |monitor| monitor.bounds());

    let started = std::time::Instant::now();
    let (width, height, rgba) = crop_rgba(
        frame.width,
        frame.height,
        frame.origin_x,
        frame.origin_y,
        &frame.rgba,
        target,
    )
    .with_context(|| format!("目标区域 {target} 不在冻结帧 {} 内", frame.bounds()))?;
    let image =
        RawImage::from_rgba(width, height, rgba).context("裁剪结果长度不一致（内部错误）")?;
    backend.write_image(&image).context("写入剪贴板失败")?;
    backend.flush_async();

    println!(
        "已复制到剪贴板：{}x{}（裁剪 + 写 DIB + PNG 补写用时 {} ms）",
        width,
        height,
        started.elapsed().as_millis()
    );
    Ok(0)
}

fn capture_once(backend: &WinBackend) -> Result<framepin_platform::CapturedFrame> {
    let (sender, receiver) = std::sync::mpsc::channel();
    backend.request_virtual_desktop(sender)?;
    receiver
        .recv_timeout(CAPTURE_TIMEOUT)
        .context("等待捕获线程超时")?
        .map_err(anyhow::Error::from)
}

/// 解析 `x,y,w,h` 形式的矩形（排障用，屏幕坐标）。
fn parse_rect(spec: &str) -> Option<PhysicalRect> {
    let parts: Vec<i64> = spec
        .split(',')
        .map(|part| part.trim().parse::<i64>().ok())
        .collect::<Option<Vec<_>>>()?;
    match parts.as_slice() {
        [x, y, w, h]
            if *w > 0 && *h > 0 && *w <= i64::from(u32::MAX) && *h <= i64::from(u32::MAX) =>
        {
            Some(PhysicalRect::new(
                *x as i32, *y as i32, *w as u32, *h as u32,
            ))
        }
        _ => None,
    }
}

/// 写 32 位 BMP（bottom-up BGRA）。只给排障用：`FRAMEPIN_DUMP` 指定路径即落盘，
/// 不参与正常流程，也不进规格书的功能清单。
pub fn write_bmp(path: &std::path::Path, image: &RawImage) -> Result<()> {
    let pixel_len = image.rgba.len();
    let file_len = 54 + pixel_len;
    let mut out = Vec::with_capacity(file_len);

    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_len as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());

    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(image.width as i32).to_le_bytes());
    out.extend_from_slice(&(image.height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(pixel_len as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    let stride = image.width as usize * 4;
    for row in (0..image.height as usize).rev() {
        let start = row * stride;
        for pixel in image.rgba[start..start + stride].as_chunks::<4>().0 {
            out.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 0xFF]);
        }
    }

    std::fs::write(path, out).with_context(|| format!("写 BMP 失败：{}", path.display()))
}

/// 从整块冻结帧里裁出 `rect`（`ScreenSpace`），返回 `(width, height, RGBA)`。
///
/// 与 `PhysicalRect::intersection` 同语义：越界部分裁掉，完全不相交时返回 `None`。
/// 单独抽成纯函数是为了能脱离桌面单测（M1 起就在这条路径上）。
pub fn crop_rgba(
    frame_width: u32,
    frame_height: u32,
    origin_x: i32,
    origin_y: i32,
    rgba: &[u8],
    rect: PhysicalRect,
) -> Option<(u32, u32, Vec<u8>)> {
    if rgba.len() != frame_width as usize * frame_height as usize * 4 {
        return None;
    }
    let frame = PhysicalRect::new(origin_x, origin_y, frame_width, frame_height);
    let clipped = frame.intersection(rect)?;
    let left = (clipped.x - origin_x) as usize;
    let top = (clipped.y - origin_y) as usize;
    let width = clipped.width as usize;
    let height = clipped.height as usize;

    let frame_stride = frame_width as usize * 4;
    let mut out = Vec::with_capacity(width * height * 4);
    for row in 0..height {
        let start = (top + row) * frame_stride + left * 4;
        out.extend_from_slice(&rgba[start..start + width * 4]);
    }
    Some((clipped.width, clipped.height, out))
}

fn reset_config() -> Result<i32> {
    let path = crate::paths::config_path()?;
    if !path.exists() {
        println!("配置不存在，无需重置：{}", path.display());
        return Ok(0);
    }
    // §6.6：重置必须**先备份再重建**，不能直接删掉用户的热键与保存目录。
    let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    let stamp = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        now.year(),
        now.month() as u8,
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    );
    let backup = path.with_extension(format!("toml.bak-{stamp}"));
    std::fs::rename(&path, &backup).with_context(|| format!("备份配置失败：{}", path.display()))?;
    crate::config::Config::default().save(&path)?;
    println!(
        "已备份并重建配置：{}\n备份：{}",
        path.display(),
        backup.display()
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn empty_args_means_gui() {
        assert_eq!(parse(&[]).unwrap(), Command::Gui);
    }

    #[test]
    fn recognises_modes() {
        assert_eq!(parse(&args(&["--probe"])).unwrap(), Command::Probe);
        assert_eq!(
            parse(&args(&["--capture-full"])).unwrap(),
            Command::CaptureFull
        );
        assert_eq!(parse(&args(&["-V"])).unwrap(), Command::Version);
        assert_eq!(parse(&args(&["-h"])).unwrap(), Command::Help);
    }

    #[test]
    fn rejects_unknown_and_conflicting_args() {
        assert!(parse(&args(&["--nope"])).is_err());
        assert!(parse(&args(&["--probe", "--capture-full"])).is_err());
        assert!(parse(&args(&["--capture", "--capture-full"])).is_err());
    }

    #[test]
    fn crop_extracts_sub_rect() {
        // 2x2 帧，origin (-10, -20)，每像素 RGBA 编号 1..=4。
        let rgba: Vec<u8> = (1..=16u8).collect();
        let (width, height, out) =
            crop_rgba(2, 2, -10, -20, &rgba, PhysicalRect::new(-10, -20, 1, 1)).unwrap();
        assert_eq!((width, height), (1, 1));
        assert_eq!(out, vec![1, 2, 3, 4]);
    }

    #[test]
    fn crop_handles_negative_origin_and_clipping() {
        // 2x2 帧，origin (-5, -5)：请求从 (-6,-6) 起 2x2，应被裁到帧内左上 1x1。
        let rgba: Vec<u8> = (1..=16u8).collect();
        let (width, height, out) =
            crop_rgba(2, 2, -5, -5, &rgba, PhysicalRect::new(-6, -6, 2, 2)).unwrap();
        assert_eq!((width, height), (1, 1));
        assert_eq!(out, vec![1, 2, 3, 4]);
    }

    #[test]
    fn parses_rect_spec() {
        assert_eq!(
            parse_rect("100,200,300,400"),
            Some(PhysicalRect::new(100, 200, 300, 400))
        );
        assert_dbg_none(parse_rect("100,200"));
        assert_dbg_none(parse_rect("0,0,0,10"));
        assert_dbg_none(parse_rect("a,b,c,d"));
    }

    fn assert_dbg_none(value: Option<PhysicalRect>) {
        assert!(value.is_none());
    }

    #[test]
    fn bmp_has_expected_header_and_size() {
        let image = RawImage::from_rgba(2, 1, vec![1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        let dir = std::env::temp_dir().join(format!("framepin-bmp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("probe.bmp");

        write_bmp(&path, &image).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(&bytes[0..2], b"BM");
        assert_eq!(bytes.len(), 54 + 8);
        assert_eq!(bytes[18..22], 2u32.to_le_bytes(), "宽度");
        assert_eq!(bytes[22..26], 1u32.to_le_bytes(), "高度");
        assert_eq!(bytes[28..30], 32u16.to_le_bytes(), "位深");
        // 唯一一行，像素按 BGR 倒序写入。
        assert_eq!(&bytes[54..], &[3, 2, 1, 255, 7, 6, 5, 255]);
    }

    #[test]
    fn crop_rejects_disjoint_or_bad_length() {
        let rgba: Vec<u8> = (1..=16u8).collect();
        assert!(
            crop_rgba(2, 2, 0, 0, &rgba, PhysicalRect::new(100, 100, 4, 4)).is_none(),
            "完全不相交应返回 None"
        );
        assert!(
            crop_rgba(2, 2, 0, 0, &rgba[..12], PhysicalRect::new(0, 0, 1, 1)).is_none(),
            "长度不符应拒绝"
        );
    }
}
