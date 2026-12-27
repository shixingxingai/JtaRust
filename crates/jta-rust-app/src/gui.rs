//! M5 系统集成装配：热键 / 托盘 / 单实例 / 自启 / 设置 / 贴图入口。
//!
//! 平台细节都在 `jta-rust-win`；窗口与事件循环都在 `jta-rust-ui::hub`。
//! 这里只做「配置 → 逻辑键组合 → 动作」的映射，以及跨线程的状态簿记。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use jta_rust_core::geom::{PhysicalPoint, PhysicalRect};
use jta_rust_core::i18n::{Key, tr};
use jta_rust_core::long_capture::{
    FrameView, LongCaptureError, LongCaptureSession, PushOutcome, ScrollAxis, StitchConfig,
    downscale_rgba, preview_dimensions, resize_rgba_bilinear,
};
use jta_rust_platform::{
    Autostart, ClipboardImage, FileDialog, HotkeyId, HotkeyManager, KeyCombo, MenuItem, Notifier,
    Pointer, RawImage, SaveOptions, ScreenCapture, ScrollDirection, ScrollInput, SingleInstance,
    Tray, WindowExt,
};
use jta_rust_ui::hub::{self, OverlayJob, PinJob, SettingsJob, UiCommand};
use jta_rust_ui::long_capture::{
    LongCaptureAction, LongCaptureJob, LongCapturePhase, LongCaptureShared, LongCaptureWindowHost,
};
use jta_rust_ui::overlay::OverlayWindowHost;
use jta_rust_ui::pin::{PinPlacement, PinWindowHost, Rotation};
use jta_rust_win::{
    WinAutostart, WinBackend, WinFileDialog, WinHotkeys, WinSingleInstance, WinTray, WinWindow,
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::config::Config;
use crate::state::{AppEvent, AppState, Command, CommitTarget, HotkeyKind, Reducer};

const ID_CAPTURE: HotkeyId = HotkeyId(1);
const ID_REPEAT: HotkeyId = HotkeyId(2);
const ID_PIN: HotkeyId = HotkeyId(3);
const ID_TOGGLE_PINS: HotkeyId = HotkeyId(4);
const ID_FULLSCREEN: HotkeyId = HotkeyId(5);
const ID_SETTINGS: HotkeyId = HotkeyId(6);
const ID_QUIT: HotkeyId = HotkeyId(7);

static HOTKEYS: OnceLock<Mutex<Option<WinHotkeys>>> = OnceLock::new();
static PIN_WINDOWS: OnceLock<Mutex<HashMap<u64, PinEntry>>> = OnceLock::new();
static PIN_PIXELS: AtomicU64 = AtomicU64::new(0);
static LAST_RECT: Mutex<Option<PhysicalRect>> = Mutex::new(None);
static PINS_HIDDEN: OnceLock<Mutex<bool>> = OnceLock::new();
static SINGLETON: OnceLock<WinSingleInstance> = OnceLock::new();
static TRAY: OnceLock<Arc<WinTray>> = OnceLock::new();
static CONFIG: OnceLock<RwLock<Config>> = OnceLock::new();
/// 进程级平台后端：WGC worker / COM / D3D11 只创建一次（§8.3 / §9.1）。
/// 设置里改抓屏后端时整体替换，下一次抓取重新预热。
static BACKEND: OnceLock<Mutex<WinBackend>> = OnceLock::new();
static REDUCER: OnceLock<Mutex<Reducer>> = OnceLock::new();
static PIN_STORE: OnceLock<Mutex<PinStore>> = OnceLock::new();

/// 贴图位置持久化（PIN-04 / §9.4）：按图片内容哈希记住上次的几何。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct StoredPlacement {
    x: i32,
    y: i32,
    #[serde(default = "one")]
    scale: f32,
    #[serde(default = "one")]
    opacity: f32,
    #[serde(default)]
    rotation: u16,
    #[serde(default = "one")]
    shadow: f32,
    /// 所属显示器与相对该屏左上角的偏移（§3.2-3 / §9.4）。
    #[serde(default)]
    monitor_id: Option<u32>,
    #[serde(default)]
    offset_x: Option<i32>,
    #[serde(default)]
    offset_y: Option<i32>,
}

fn one() -> f32 {
    1.0
}

impl From<PinPlacement> for StoredPlacement {
    fn from(value: PinPlacement) -> Self {
        Self {
            x: value.x,
            y: value.y,
            scale: value.scale,
            opacity: value.opacity,
            rotation: value.rotation.degrees(),
            shadow: value.shadow,
            monitor_id: value.monitor_id,
            offset_x: None,
            offset_y: None,
        }
    }
}

impl From<StoredPlacement> for PinPlacement {
    fn from(value: StoredPlacement) -> Self {
        Self {
            x: value.x,
            y: value.y,
            scale: value.scale.clamp(0.1, 8.0),
            opacity: value.opacity.clamp(0.1, 1.0),
            rotation: Rotation::from_degrees(value.rotation),
            shadow: value.shadow.clamp(0.0, 1.0),
            monitor_id: value.monitor_id,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PinStore {
    #[serde(default)]
    placements: HashMap<String, StoredPlacement>,
}

fn pin_store_path() -> Result<std::path::PathBuf> {
    Ok(crate::paths::config_dir()?.join("pins.toml"))
}

fn pin_store() -> &'static Mutex<PinStore> {
    PIN_STORE.get_or_init(|| {
        let loaded = pin_store_path()
            .ok()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| toml::from_str::<PinStore>(&text).ok())
            .unwrap_or_default();
        Mutex::new(loaded)
    })
}

fn monitor_at(point: jta_rust_core::geom::PhysicalPoint) -> Option<jta_rust_platform::MonitorInfo> {
    jta_rust_win::WinBackend::new()
        .monitor_at(point)
        .ok()
        .flatten()
}

fn monitor_by_id(id: u32) -> Option<jta_rust_platform::MonitorInfo> {
    jta_rust_win::WinBackend::new()
        .monitors()
        .ok()?
        .into_iter()
        .find(|monitor| monitor.id == id)
}

fn stored_placement(key: u64) -> Option<PinPlacement> {
    let store = pin_store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let stored = *store.placements.get(&key.to_string())?;
    let mut placement = PinPlacement::from(stored);
    // 按 monitor_id 保持相对该屏左上角的偏移；屏不在时保留绝对坐标，
    // 由 `create_pending` 再夹回当前虚拟桌面（§3.2-3 / §9.4）。
    if let (Some(id), Some(offset_x), Some(offset_y)) =
        (stored.monitor_id, stored.offset_x, stored.offset_y)
        && let Some(monitor) = monitor_by_id(id)
    {
        placement.x = monitor.x + offset_x;
        placement.y = monitor.y + offset_y;
        placement.monitor_id = Some(id);
    }
    Some(placement)
}

fn save_placement(key: u64, placement: PinPlacement) {
    let Ok(path) = pin_store_path() else {
        return;
    };
    let mut stored = StoredPlacement::from(placement);
    if let Some(monitor) = monitor_at(PhysicalPoint::new(placement.x, placement.y)) {
        stored.monitor_id = Some(monitor.id);
        stored.offset_x = Some(placement.x - monitor.x);
        stored.offset_y = Some(placement.y - monitor.y);
    }
    let snapshot = {
        let mut store = pin_store()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        store.placements.insert(key.to_string(), stored);
        // 只保留 128 条，避免文件无限增长；哈希表无序，淘汰的是任意一条旧键。
        if store.placements.len() > 128
            && let Some(oldest) = store.placements.keys().next().cloned()
        {
            store.placements.remove(&oldest);
        }
        PinStore {
            placements: store.placements.clone(),
        }
    };
    if let Some(parent) = path.parent()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        warn!(%err, "创建贴图状态目录失败");
        return;
    }
    match toml::to_string(&snapshot) {
        Ok(text) => {
            if let Err(err) = std::fs::write(&path, text) {
                warn!(%err, "写入贴图位置失败");
            }
        }
        Err(err) => warn!(%err, "序列化贴图位置失败"),
    }
}

/// 图片内容哈希：按 64 字节采样，避免 4K 贴图每次贴图都扫 32 MB。
fn image_fingerprint(image: &jta_rust_platform::RawImage) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut mix = |byte: u8| {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for byte in image.width.to_le_bytes() {
        mix(byte);
    }
    for byte in image.height.to_le_bytes() {
        mix(byte);
    }
    for byte in image.rgba.iter().step_by(64) {
        mix(*byte);
    }
    mix(*image.rgba.last().unwrap_or(&0));
    hash
}

struct PinEntry {
    window: Arc<WinWindow>,
    pixels: u64,
}

fn pin_windows() -> &'static Mutex<HashMap<u64, PinEntry>> {
    PIN_WINDOWS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn pins_hidden_slot() -> &'static Mutex<bool> {
    PINS_HIDDEN.get_or_init(|| Mutex::new(false))
}

fn reducer() -> &'static Mutex<Reducer> {
    REDUCER.get_or_init(|| Mutex::new(Reducer::default()))
}

fn config() -> Config {
    CONFIG
        .get()
        .map(|lock| {
            lock.read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        })
        .unwrap_or_default()
}

fn replace_config(next: Config) {
    if let Some(lock) = CONFIG.get() {
        *lock
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
    }
}

/// 取进程级后端。第一次调用时按当前配置创建；之后的截图共享同一个 WGC worker。
fn backend() -> WinBackend {
    let lock = BACKEND.get_or_init(|| Mutex::new(backend_from_config(&config())));
    lock.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// 抓屏配置变化后替换后端；旧 worker 会在最后一个 clone 释放后退出。
fn replace_backend(next: &Config) {
    let backend = backend_from_config(next);
    if let Some(lock) = BACKEND.get() {
        *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = backend;
    } else {
        let _ = BACKEND.set(Mutex::new(backend));
    }
}

/// 面向用户的错误文案：不要把 Win32 错误码原样弹给用户（§6.3）。
fn user_text(detail: impl Into<String>) -> String {
    let detail = detail.into();
    if detail.contains("Win32 错误码") || detail.contains("0x") {
        "系统调用失败。请重启 JtaRust；若仍失败，请更新显卡驱动后重试。".to_owned()
    } else {
        detail
    }
}

fn user_message(err: &anyhow::Error) -> String {
    user_text(format!("{err:#}"))
}

/// 托盘气泡。没有托盘（CLI 或早期启动失败）时只落日志。
fn notify(title: &str, body: &str) {
    if let Some(tray) = TRAY.get()
        && let Err(err) = tray.notify(title, body)
    {
        warn!(%err, "托盘通知失败");
    }
}

/// 跑一次状态迁移。返回的 `Command` 里只有需要这里执行的部分会被执行；
/// 抓屏/建窗等重活由调用方在拿到 `true` 后自己启动，避免 reducer 依赖平台。
fn transition(event: AppEvent) -> (AppState, Vec<Command>) {
    let mut guard = reducer()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let before = guard.state();
    let commands = guard.dispatch(event);
    let after = guard.state();
    if before != after {
        tracing::debug!(?before, ?after, "状态迁移");
    }
    (after, commands)
}

/// 托盘显隐所有贴图（SYS-01），通过 DWM cloaking 避免闪烁（§9.1）。
pub fn toggle_pins() -> bool {
    let guard = pin_windows().lock().ok();
    let Some(windows) = guard else { return false };
    if windows.is_empty() {
        return false;
    }
    let Ok(mut hidden) = pins_hidden_slot().lock() else {
        return false;
    };
    *hidden = !*hidden;
    for entry in windows.values() {
        entry.window.set_cloaked(*hidden);
    }
    tracing::info!(hidden = *hidden, pins = windows.len(), "托盘切换贴图显隐");
    *hidden
}

/// 抓屏前把贴图从合成器里摘掉（§5.1 / §9.1）：WGC/GDI 不会把贴图拍进冻结帧。
///
/// 支持 `WDA_EXCLUDEFROMCAPTURE` 的系统只设抓屏排除，窗口仍可见；旧 Win10 会回退
/// `ShowWindow` 隐藏。为免贴图在用户眼前「消失再弹出」，覆盖层路径把恢复推迟到
/// 覆盖层首帧已上屏之后（由 `AppOverlayHost::after_show` 在覆盖层下面恢复）；
/// 抓屏失败/覆盖层没打开时由 Drop 兜底恢复，绝不让贴图一直藏着。
struct CaptureCloak {
    defer_until_covered: bool,
}

/// 覆盖层路径下贴图的抓屏隐藏是否还在等覆盖层上屏后恢复。
static PINS_AWAITING_REVEAL: AtomicBool = AtomicBool::new(false);

impl CaptureCloak {
    fn hide_pins() {
        let windows = pin_windows()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if windows.is_empty() {
            return;
        }
        for entry in windows.values() {
            entry.window.set_capture_hidden(true);
        }
        // 等 DWM 合成一轮，确保 WDA 排除或 ShowWindow 隐藏已反映到屏幕 DC 再抓屏。
        drop(windows);
        jta_rust_win::flush_dwm_composition();
    }

    fn reveal_pins() {
        // 只撤掉「抓屏排除」，用户自己隐藏的贴图仍保持隐藏。
        let windows = pin_windows()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if windows.is_empty() {
            return;
        }
        for entry in windows.values() {
            entry.window.set_capture_hidden(false);
        }
        drop(windows);
        jta_rust_win::flush_dwm_composition();
    }

    /// 一次性抓取（全屏复制）：抓完立刻恢复。
    fn begin() -> Self {
        Self::hide_pins();
        Self {
            defer_until_covered: false,
        }
    }

    /// 进覆盖层的截图：贴图恢复推迟到覆盖层首帧上屏后。
    fn begin_covered() -> Self {
        Self::hide_pins();
        PINS_AWAITING_REVEAL.store(true, Ordering::Release);
        Self {
            defer_until_covered: true,
        }
    }
}

impl Drop for CaptureCloak {
    fn drop(&mut self) {
        if self.defer_until_covered {
            // 正常显示过覆盖层时 after_show 已恢复并清掉标记；这里只在
            // 抓屏/开窗失败时兜底，避免贴图永久隐藏。
            if PINS_AWAITING_REVEAL.swap(false, Ordering::AcqRel) {
                Self::reveal_pins();
            }
        } else {
            Self::reveal_pins();
        }
    }
}

/// 覆盖层首帧已上屏：把抓屏前藏起来的贴图在覆盖层下面恢复；返回是否做了恢复。
fn reveal_capture_hidden_pins() -> bool {
    if !PINS_AWAITING_REVEAL.swap(false, Ordering::AcqRel) {
        return false;
    }
    CaptureCloak::reveal_pins();
    true
}

/// 覆盖层窗口的平台钩子：句柄绑定 + IME 候选框定位（ANN-03）。
#[derive(Default)]
struct AppOverlayHost {
    window: Mutex<Option<WinWindow>>,
}

impl OverlayWindowHost for AppOverlayHost {
    fn attach(
        &self,
        handle: raw_window_handle::RawWindowHandle,
    ) -> std::result::Result<(), String> {
        let window = WinWindow::attach(handle).map_err(|err| err.to_string())?;
        // 覆盖层不进任务栏/Alt-Tab，并保持置顶（§9.2）。
        window.set_skip_taskbar(true);
        window.set_always_on_top(true);
        if let Ok(mut guard) = self.window.lock() {
            *guard = Some(window);
        }
        Ok(())
    }

    fn set_ime_position(&self, x: i32, y: i32) {
        if let Ok(guard) = self.window.lock()
            && let Some(window) = guard.as_ref()
        {
            tracing::trace!(x, y, "IME 候选框定位");
            window.set_ime_position(x, y);
        }
    }

    fn after_show(&self) {
        // winit 显示窗口时会重写 GWL_EXSTYLE：补回 TOOLWINDOW，避免任务栏按钮闪现。
        if let Ok(guard) = self.window.lock()
            && let Some(window) = guard.as_ref()
        {
            window.reapply_after_show(false);
            // 先确保覆盖层冻结帧本身已被 DWM 合成上屏，再在覆盖层下面恢复被隐藏的贴图，
            // 避免恢复瞬间用户看到实时桌面上的贴图跳变（旧 Win10 ShowWindow 回退路径）。
            jta_rust_win::flush_dwm_composition();
            if reveal_capture_hidden_pins() {
                window.raise();
                jta_rust_win::flush_dwm_composition();
            }
        }
    }

    fn set_bounds(&self, x: i32, y: i32, width: u32, height: u32) -> bool {
        if let Ok(guard) = self.window.lock()
            && let Some(window) = guard.as_ref()
        {
            window.set_bounds(x, y, width, height);
            return true;
        }
        false
    }
}

/// 长截图 HUD/预览窗口的平台钩子：置顶、跳过任务栏、采集时对抓屏隐形。
#[derive(Default)]
struct AppLongCaptureHost {
    window: Mutex<Option<WinWindow>>,
}

impl LongCaptureWindowHost for AppLongCaptureHost {
    fn attach(
        &self,
        handle: raw_window_handle::RawWindowHandle,
        hud: bool,
    ) -> std::result::Result<(), String> {
        let window = WinWindow::attach(handle).map_err(|err| err.to_string())?;
        if hud {
            window.set_skip_taskbar(true);
            window.set_always_on_top(true);
            // HUD 只用于显示进度和按钮，绝不能抢走目标窗口的焦点：
            // 自动滚动依赖「焦点/悬停窗口」接收滚轮。
            window.set_no_activate(true);
        }
        if let Ok(mut guard) = self.window.lock() {
            *guard = Some(window);
        }
        Ok(())
    }

    fn set_capture_hidden(&self, on: bool) {
        if let Ok(guard) = self.window.lock()
            && let Some(window) = guard.as_ref()
        {
            window.set_capture_hidden(on);
        }
    }
}

pub struct AppPinHost;
impl PinWindowHost for AppPinHost {
    fn attach(
        &self,
        key: u64,
        pixels: u64,
        handle: raw_window_handle::RawWindowHandle,
    ) -> std::result::Result<(), String> {
        let window = WinWindow::attach(handle).map_err(|err| err.to_string())?;
        // PIN-03：贴图不进任务栏 / Alt-Tab、点击不抢焦点。
        window.set_skip_taskbar(true);
        window.set_no_activate(true);
        if let Ok(mut guard) = pin_windows().lock() {
            guard.insert(
                key,
                PinEntry {
                    window: Arc::new(window),
                    pixels,
                },
            );
        }
        PIN_PIXELS.fetch_add(pixels, Ordering::Relaxed);
        Ok(())
    }

    fn set_click_through(&self, key: u64, on: bool) {
        if let Ok(guard) = pin_windows().lock()
            && let Some(entry) = guard.get(&key)
        {
            entry.window.set_click_through(on);
        }
    }

    fn set_always_on_top(&self, key: u64, on: bool) {
        if let Ok(guard) = pin_windows().lock()
            && let Some(entry) = guard.get(&key)
        {
            entry.window.set_always_on_top(on);
        }
    }

    fn set_cloaked(&self, key: u64, on: bool) {
        if let Ok(guard) = pin_windows().lock()
            && let Some(entry) = guard.get(&key)
        {
            entry.window.set_cloaked(on);
        }
    }

    fn raise(&self, key: u64) {
        if let Ok(guard) = pin_windows().lock()
            && let Some(entry) = guard.get(&key)
        {
            entry.window.raise();
        }
    }

    fn cursor_position(&self) -> Option<(i32, i32)> {
        jta_rust_win::cursor_position().map(|point| (point.x, point.y))
    }

    fn persist(&self, key: u64, placement: PinPlacement) {
        save_placement(key, placement);
    }

    fn detached(&self, key: u64) {
        if let Ok(mut guard) = pin_windows().lock()
            && let Some(entry) = guard.remove(&key)
        {
            PIN_PIXELS.fetch_sub(entry.pixels, Ordering::Relaxed);
        }
    }

    fn after_show(&self, key: u64) {
        // winit 显示窗口时会重写 GWL_EXSTYLE（带回 WS_EX_APPWINDOW）：
        // 补回 TOOLWINDOW + NOACTIVATE（PIN-03），并清掉任务栏按钮。
        if let Ok(guard) = pin_windows().lock()
            && let Some(entry) = guard.get(&key)
        {
            entry.window.reapply_after_show(true);
        }
    }

    fn present_layered(&self, key: u64, rect: PhysicalRect, bgra: &[u8], show: bool) -> bool {
        if let Ok(guard) = pin_windows().lock()
            && let Some(entry) = guard.get(&key)
        {
            return entry.window.present_layered(
                rect.x,
                rect.y,
                rect.width.max(1),
                rect.height.max(1),
                bgra,
                show,
            );
        }
        false
    }

    fn set_bounds(&self, key: u64, x: i32, y: i32, width: u32, height: u32) -> bool {
        // 单次 SetWindowPos 原子移动+改尺寸，缩放/旋转不留中间帧。
        if let Ok(guard) = pin_windows().lock()
            && let Some(entry) = guard.get(&key)
        {
            entry.window.set_bounds(x, y, width, height);
            return true;
        }
        false
    }
}

pub fn run() -> Result<()> {
    // GUI 路径必须自己初始化日志：`main` 只负责 CLI 输出，不碰订阅器。
    let log_dir = crate::paths::log_dir()?;
    let _log_guard = crate::logging::init(&log_dir)?;

    let config_path = crate::paths::config_path()?;
    let loaded = Config::load_or_create(&config_path)?;
    info!(
        version = env!("CARGO_PKG_VERSION"),
        config_version = loaded.config_version,
        "JtaRust GUI 启动"
    );
    let _ = CONFIG.set(RwLock::new(loaded.clone()));

    // 冷启动不预热 WGC / GPU：两者都会常驻占用显存与私有内存。
    // 首次截图在 `capture_flow` 里按需预热（GPU 预热与抓屏并行），内存随用随取。
    let _ = BACKEND.set(Mutex::new(backend_from_config(&loaded)));

    if loaded.general.single_instance {
        let single = WinSingleInstance::new(Arc::new(|args: Vec<String>| {
            handle_forwarded(&args);
        }));
        if !single.acquire()? {
            let args: Vec<String> = std::env::args().skip(1).collect();
            single.forward(&args)?;
            info!("已有实例在运行，命令行已转发");
            return Ok(());
        }
        let _ = SINGLETON.set(single);
    }

    // 托盘必须先于热键：注册失败/冲突要用气泡告诉用户，而不是只写日志。
    let tray_sink: Arc<dyn Fn(u32) + Send + Sync> = Arc::new(|id: u32| {
        if id < 100 {
            handle_action(HotkeyId(id));
        }
    });
    let tray = Arc::new(WinTray::new(tray_sink));
    tray.set_menu(vec![
        MenuItem {
            id: ID_CAPTURE.0,
            label: tr(Key::TrayCapture).into(),
            enabled: true,
        },
        MenuItem {
            id: ID_PIN.0,
            label: tr(Key::TrayPinClipboard).into(),
            enabled: true,
        },
        MenuItem {
            id: ID_TOGGLE_PINS.0,
            label: tr(Key::TrayTogglePins).into(),
            enabled: true,
        },
        MenuItem {
            id: 99,
            label: tr(Key::TrayHistory).into(),
            enabled: false,
        },
        MenuItem {
            id: ID_SETTINGS.0,
            label: tr(Key::TraySettings).into(),
            enabled: true,
        },
        MenuItem {
            id: ID_QUIT.0,
            label: tr(Key::TrayExit).into(),
            enabled: true,
        },
    ])?;
    let _ = TRAY.set(tray);

    let sink: Arc<dyn Fn(HotkeyId) + Send + Sync> = Arc::new(handle_action);
    install_hotkeys(&loaded, sink.clone(), true)?;

    // 旧品牌自启项指向旧 exe；迁移配置后清理，避免开机启动一个已不存在的程序。
    jta_rust_win::remove_legacy_autostart();

    if loaded.general.start_with_windows {
        let autostart = WinAutostart;
        if let Err(err) = autostart.enable() {
            warn!(%err, "设置开机自启失败");
            notify(tr(Key::NotifyAutostartFailed), &user_text(err.to_string()));
        }
    }

    info!("GUI 就绪，进入主事件循环");
    let result = hub::run();
    info!("GUI 退出");
    result
}

/// 第二个实例转发的参数：支持截图 / 全屏 / 贴图，其余只记录。
fn handle_forwarded(args: &[String]) {
    let Ok(command) = crate::cli::parse(args) else {
        warn!(?args, "其他实例传来的参数无法解析");
        return;
    };
    match command {
        crate::cli::Command::Capture => request_capture(false),
        crate::cli::Command::CaptureFull => request_fullscreen(),
        crate::cli::Command::PinFile(path) => spawn_pin_file(&path),
        other => warn!(?args, ?other, "其他实例传来的模式暂不支持"),
    }
}

fn backend_from_config(config: &Config) -> WinBackend {
    WinBackend::with_options(jta_rust_win::WinOptions {
        preference: config.capture.preference(),
        include_cursor: config.capture.include_cursor,
        wgc_slow_threshold: Duration::from_millis(config.capture.wgc_slow_threshold_ms.max(1)),
    })
}

fn install_hotkeys(
    config: &Config,
    sink: Arc<dyn Fn(HotkeyId) + Send + Sync>,
    report_failures: bool,
) -> Result<()> {
    // 先撤掉旧注册，否则 probe_conflict 会把「自己上次注册的键」当成冲突（SYS-05 热生效）。
    let slot = HOTKEYS.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock()
        && let Some(mut old) = guard.take()
    {
        old.unregister_all();
        drop(old);
    }

    let mut manager = WinHotkeys::new(sink);
    let combos = [
        (ID_CAPTURE, &config.hotkeys.capture),
        (ID_REPEAT, &config.hotkeys.repeat_last),
        (ID_PIN, &config.hotkeys.pin_clipboard),
        (ID_TOGGLE_PINS, &config.hotkeys.toggle_pins),
        (ID_FULLSCREEN, &config.hotkeys.capture_full),
        (ID_SETTINGS, &config.hotkeys.open_settings),
    ];
    let mut failures = Vec::new();
    for (id, value) in combos {
        let Some(combo) = KeyCombo::parse(value) else {
            warn!(%value, "热键配置无法解析，已跳过");
            failures.push(format!("{value}：格式无法识别"));
            continue;
        };
        if let Ok(Some(reason)) = manager.probe_conflict(combo) {
            warn!(%value, %reason, "全局热键冲突");
            failures.push(format!("{value}：{reason}"));
            continue;
        }
        if let Err(err) = manager.register(id, combo) {
            warn!(%err, %value, "全局热键注册失败");
            failures.push(format!("{value}：{err}"));
        }
    }
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(manager);
    }
    if report_failures && !failures.is_empty() {
        notify(
            tr(Key::NotifyHotkeyTitle),
            &format!("{}\n{}", failures.join("\n"), tr(Key::NotifyHotkeyBody)),
        );
    }
    Ok(())
}

fn handle_action(id: HotkeyId) {
    match id {
        ID_CAPTURE => request_capture(false),
        ID_REPEAT => request_capture(true),
        ID_PIN => request_pin_from_clipboard(),
        ID_TOGGLE_PINS => {
            toggle_pins();
        }
        ID_FULLSCREEN => request_fullscreen(),
        ID_SETTINGS => request_settings(),
        ID_QUIT => hub::request_quit(),
        _ => {}
    }
}

fn request_capture(repeat: bool) {
    let (state, commands) = transition(AppEvent::Hotkey(HotkeyKind::Capture));
    if state != AppState::Selecting || !commands.contains(&Command::Capture) {
        notify(tr(Key::AppName), tr(Key::NotifyCaptureBusy));
        return;
    }
    spawn_capture(repeat);
}

fn request_pin_from_clipboard() {
    // 尽早后台预热 GPU（60 秒空闲回收后首次 F3 尤其需要），与读剪贴板并行。
    jta_rust_ui::overlay::prewarm_gpu();
    let (state, commands) = transition(AppEvent::Hotkey(HotkeyKind::Pin));
    if state != AppState::Pinning || !commands.contains(&Command::CreatePin) {
        notify(tr(Key::NotifyPinFailedTitle), tr(Key::NotifyCaptureBusy));
        return;
    }
    spawn_pin_from_clipboard();
}

fn request_settings() {
    let (_, commands) = transition(AppEvent::TrayShowSettings);
    if commands.contains(&Command::OpenSettings) {
        spawn_settings();
    }
}

fn capture_once(backend: &WinBackend) -> Result<jta_rust_platform::CapturedFrame> {
    let (sender, receiver) = std::sync::mpsc::channel();
    backend.request_virtual_desktop(sender)?;
    receiver
        .recv_timeout(Duration::from_secs(5))
        .context("等待捕获线程超时")?
        .map_err(anyhow::Error::from)
}

fn crop(
    frame: &jta_rust_platform::CapturedFrame,
    rect: PhysicalRect,
) -> Result<jta_rust_platform::RawImage> {
    let (width, height, rgba) = crate::cli::crop_rgba(
        frame.width,
        frame.height,
        frame.origin_x,
        frame.origin_y,
        &frame.rgba,
        rect,
    )
    .with_context(|| format!("选区 {rect} 不在冻结帧 {} 内", frame.bounds()))?;
    jta_rust_platform::RawImage::from_rgba(width, height, rgba).context("裁剪结果长度不一致")
}

fn finish_image(
    frame: &jta_rust_platform::CapturedFrame,
    result: jta_rust_ui::overlay::CaptureResult,
    font: Option<&[u8]>,
) -> Result<jta_rust_platform::RawImage> {
    *LAST_RECT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(result.rect);
    let cropped = crop(frame, result.rect)?;
    let rgba = jta_rust_core::annotation::render_annotations(
        &cropped.rgba,
        cropped.width,
        cropped.height,
        jta_rust_core::geom::PhysicalPoint::new(result.rect.x, result.rect.y),
        &result.doc,
        font,
    )
    .map_err(anyhow::Error::msg)?;
    jta_rust_platform::RawImage::from_rgba(cropped.width, cropped.height, rgba)
        .context("成品图长度不一致")
}

fn spawn_capture(repeat: bool) {
    let _ = std::thread::Builder::new()
        .name("jta-rust-capture".into())
        .spawn(move || {
            // §6.3：单次截图失败/panic 不得退出常驻进程。
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| capture_flow(repeat)));
            match result {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    warn!(%err, "截图流程失败");
                    notify(tr(Key::NotifyCaptureFailedTitle), &user_message(&err));
                    transition(AppEvent::CaptureAborted);
                }
                Err(_) => {
                    tracing::error!("截图线程发生 panic，已拦截");
                    notify(
                        tr(Key::NotifyCaptureFailedTitle),
                        tr(Key::NotifyCaptureFailedBody),
                    );
                    transition(AppEvent::CaptureAborted);
                }
            }
        });
}

fn capture_flow(repeat: bool) -> Result<()> {
    jta_rust_ui::overlay::prewarm_gpu();
    let config = config();
    let backend = backend();
    // 抓屏期间贴图不进冻结帧；旧 Win10 的 ShowWindow 回退隐藏保持到覆盖层首帧
    // 上屏后，由 AppOverlayHost::after_show 在覆盖层下面恢复（Drop 兜底失败路径）。
    let _cloak = CaptureCloak::begin_covered();
    let frame = capture_once(&backend)?;
    let font = jta_rust_win::system_cjk_font();
    let mut options = jta_rust_ui::overlay::OverlayOptions {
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
            Some(Arc::new(move |text: &str| {
                if let Err(err) = clipboard.write_text(text) {
                    warn!(%err, "复制色值失败");
                }
            }))
        },
        window_at: {
            let pointer = backend.clone();
            Some(Arc::new(move |point| {
                pointer.window_at(point).ok().flatten().map(|hit| hit.rect)
            }))
        },
        ime_position: None,
        host: Some(Arc::new(AppOverlayHost::default())),
    };

    if repeat {
        options.preselect = LAST_RECT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .filter(|rect| frame.bounds().contains_rect(*rect))
            .or_else(|| {
                jta_rust_win::cursor_monitor_bounds(&frame.monitors)
                    .and_then(|rect| rect.intersection(frame.bounds()))
            });
    }
    let outcome = show_overlay(&frame, options)?;

    let (target, result) = match &outcome {
        jta_rust_ui::overlay::Outcome::Cancelled => {
            transition(AppEvent::OverlayCancelled);
            jta_rust_win::trim_working_set();
            return Ok(());
        }
        jta_rust_ui::overlay::Outcome::Selected(result) => {
            (CommitTarget::Clipboard, result.clone())
        }
        jta_rust_ui::overlay::Outcome::Save(result) => (CommitTarget::Save, result.clone()),
        jta_rust_ui::overlay::Outcome::Pin(result) => (CommitTarget::Pin, result.clone()),
        jta_rust_ui::overlay::Outcome::LongCapture(result) => {
            let result = result.clone();
            // 长截图自己会重新抓帧；先释放整屏冻结帧，给长图腾内存。
            drop(frame);
            remember_style(result.style);
            transition(AppEvent::PointerUp { valid: true });
            transition(AppEvent::LongCaptureStart);
            let pinned = run_long_capture(&result, &config, &backend, font);
            transition(AppEvent::LongCaptureDone);
            match pinned {
                Ok(Some((image, origin))) => create_pin(image, Some(origin), true),
                Ok(None) => {}
                Err(err) => {
                    warn!(%err, "长截图失败");
                    notify(tr(Key::NotifyCaptureFailedTitle), &user_message(&err));
                }
            }
            jta_rust_win::trim_working_set();
            return Ok(());
        }
    };
    remember_style(result.style);

    // 覆盖层关闭时选区已经确定：先补一次 PointerUp(valid)，再提交。
    // （应用级状态不跟踪拖拽细节，但 Commit 只允许从 Annotating 发起。）
    transition(AppEvent::PointerUp { valid: true });
    transition(AppEvent::Commit(target));
    // 先记下选区原点：finish_image 会消费 result，而贴图要以选区位置（不是光标）定位。
    let pin_origin = PhysicalPoint::new(result.rect.x, result.rect.y);
    let image = finish_image(&frame, result, font)?;
    // 冻结帧已经裁剪成成品图，尽早释放整屏 RGBA，避免和剪贴板 DIB 同时占内存。
    drop(frame);
    match target {
        CommitTarget::Clipboard => {
            backend.write_image(&image).context("写入剪贴板失败")?;
        }
        CommitTarget::Save => {
            let format = jta_rust_core::export::encode_for_format(&config.output.format);
            let options = SaveOptions {
                default_name: crate::save::suggested_name(&config)?,
                extension: format.to_owned(),
                filter_name: tr(Key::SaveDialogFilter).to_owned(),
            };
            let Some(path) = WinFileDialog.save_file(&options)? else {
                notify(tr(Key::AppName), tr(Key::NotifySaveCancelled));
                transition(AppEvent::CommitDone);
                return Ok(());
            };
            if let Err(err) = crate::save::save_image_to(&path, &image, &config) {
                notify(tr(Key::NotifyCaptureFailedTitle), &user_message(&err));
                transition(AppEvent::CommitDone);
                return Err(err);
            }
            if config.output.copy_path_after_save
                && let Err(err) = backend.write_text(&path.display().to_string())
            {
                warn!(%err, "复制文件路径失败");
            }
            info!(path = %path.display(), "已保存截图");
        }
        CommitTarget::Pin => create_pin(image, Some(pin_origin), false),
    }
    transition(AppEvent::CommitDone);
    jta_rust_win::trim_working_set();
    Ok(())
}

fn show_overlay(
    frame: &jta_rust_platform::CapturedFrame,
    options: jta_rust_ui::overlay::OverlayOptions,
) -> Result<jta_rust_ui::overlay::Outcome> {
    let frozen = jta_rust_ui::overlay::FrozenFrame::from(frame.clone());
    let (sender, receiver) = std::sync::mpsc::channel();
    hub::dispatch(UiCommand::Overlay(Box::new(OverlayJob {
        frame: frozen,
        options,
        reply: sender,
    })))?;
    receiver
        .recv_timeout(Duration::from_secs(300))
        .context("等待覆盖层结果超时")?
}

/// 长截图主流程：HUD → 自动滚动采集 → 拼接 → 预览/动作。
fn run_long_capture(
    result: &jta_rust_ui::overlay::CaptureResult,
    config: &Config,
    backend: &WinBackend,
    font: Option<&'static [u8]>,
) -> Result<Option<(RawImage, PhysicalPoint)>> {
    let rect = result.rect;
    if rect.width < 32 || rect.height < 32 {
        anyhow::bail!("长截图选区太小，请重新框选");
    }
    let center = PhysicalPoint::new(
        rect.x + rect.width as i32 / 2,
        rect.y + rect.height as i32 / 2,
    );
    let scale = backend
        .monitor_at(center)
        .ok()
        .flatten()
        .map(|monitor| monitor.scale)
        .unwrap_or(1.0);
    let factor = config.long_capture.quality().downscale_factor();
    let trim_physical = if config.long_capture.include_scrollbar {
        0
    } else {
        let configured = config.long_capture.scrollbar_width;
        let auto = (17.0 * scale).round() as u32;
        let width = if configured > 0 { configured } else { auto };
        width.min(rect.width / 4)
    };
    let trim_frame = if trim_physical == 0 {
        0
    } else {
        trim_physical.div_ceil(factor)
    };
    let viewport_w = rect.width.div_ceil(factor);
    let viewport_h = rect.height.div_ceil(factor);
    if viewport_w <= trim_frame + 8 || viewport_h < 24 {
        anyhow::bail!("长截图选区太窄或被滚动条裁掉太多");
    }
    let min_overlap = 16.min(viewport_h / 8).max(4);
    let stitch_config = StitchConfig {
        axis: ScrollAxis::Vertical,
        min_overlap,
        max_overlap: viewport_h.saturating_sub(4).max(min_overlap),
        max_frames: config.long_capture.max_frames.clamp(1, 200) as usize,
        trim_edge: trim_frame,
        max_output_bytes: config.long_capture.max_output_bytes(),
    };
    let desktop = backend.virtual_desktop_bounds()?;
    let shared = Arc::new(Mutex::new(LongCaptureShared::new()));
    hub::dispatch(UiCommand::LongCapture(Box::new(LongCaptureJob {
        shared: shared.clone(),
        region: rect,
        desktop,
        font,
        host: Some(Arc::new(AppLongCaptureHost::default())),
    })))?;

    // 覆盖层/HUD 的隐藏与 DWM 合成都需要一点时间，先让画面稳定再抓首帧。
    std::thread::sleep(Duration::from_millis(150));
    let outcome = capture_scroll_and_preview(
        rect,
        center,
        factor,
        viewport_h,
        stitch_config,
        config,
        backend,
        &shared,
    );
    if let Err(err) = &outcome
        && let Ok(mut shared) = shared.lock()
    {
        shared.phase = LongCapturePhase::Failed(user_message(err));
        shared.busy = false;
        shared.processing = false;
        shared.touch();
        // 错误窗保留给用户确认；托盘同时给出一次通知。
    }
    outcome
}

/// 采集 + 预览动作循环。光标还原只在采集阶段生效，预览时用户可以正常操作。
#[allow(clippy::too_many_arguments)]
fn capture_scroll_and_preview(
    rect: PhysicalRect,
    center: PhysicalPoint,
    factor: u32,
    viewport_h: u32,
    stitch_config: StitchConfig,
    config: &Config,
    backend: &WinBackend,
    shared: &Arc<Mutex<LongCaptureShared>>,
) -> Result<Option<(RawImage, PhysicalPoint)>> {
    let mut session = LongCaptureSession::new(stitch_config)?;
    let mut notches = 1i32;
    let target_step = (viewport_h as f32 * config.long_capture.scroll_step_ratio()).max(24.0);
    let mut per_notch: Option<u32> = None;
    let mut max_notches = 4i32;
    let mut truncated = false;
    let mut no_scroll = false;
    let mut canceled = false;
    let mut no_scroll_streak = 0u32;

    {
        let first = capture_region_once(backend, rect)?;
        let outcome = push_captured_frame(&mut session, &first, factor)
            .map_err(|err| anyhow::anyhow!("长截图首帧无效：{err}"))?;
        update_long_progress(shared, &session, outcome);
        drop(first);

        'outer: loop {
            let (cancel, finish) = {
                let shared = shared
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                (shared.cancel_requested, shared.finish_requested)
            };
            if cancel {
                canceled = true;
                break;
            }
            if finish {
                break;
            }
            if session.frame_count() >= stitch_config.max_frames {
                truncated = true;
                break;
            }
            if let Err(err) = backend.scroll_at(center, notches, ScrollDirection::Vertical) {
                warn!(%err, "长截图自动滚动失败");
                truncated = true;
                break;
            }
            tracing::debug!(notches, "长截图已发送滚轮");
            std::thread::sleep(config.long_capture.settle());

            let mut attempt = 0u32;
            let mut progressed = false;
            loop {
                let (cancel, finish) = {
                    let shared = shared
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    (shared.cancel_requested, shared.finish_requested)
                };
                if cancel {
                    canceled = true;
                    break 'outer;
                }
                if finish {
                    break 'outer;
                }
                let image = match capture_region_once(backend, rect) {
                    Ok(image) => image,
                    Err(err) => {
                        warn!(%err, "长截图抓帧失败");
                        truncated = true;
                        break;
                    }
                };
                match push_captured_frame(&mut session, &image, factor) {
                    Ok(outcome) => {
                        no_scroll_streak = 0;
                        tracing::debug!(
                            frames = session.frame_count(),
                            step = outcome.step,
                            overlap = ?outcome.overlap,
                            total = outcome.total_length,
                            "长截图帧已拼接"
                        );
                        if outcome.step > 0 {
                            // 单格滚轮的实际像素是目标速度的基准；用它限制最大格数，
                            // 避免「12 格」在某些应用里直接跳过整个视口导致没有重叠。
                            if per_notch.is_none() && notches == 1 {
                                let measured = outcome.step.max(1);
                                per_notch = Some(measured);
                                let ratio = config.long_capture.scroll_step_ratio();
                                // 用「单格实测像素」限制最大格数，并额外留出至少 40% 视口的重叠；
                                // 否则某些应用一次滚轮就跳过大半屏，直接失去重叠。
                                let cap_ratio = ratio.min(0.6);
                                max_notches = ((viewport_h as f32 * cap_ratio / measured as f32)
                                    .floor() as i32)
                                    .clamp(1, 12);
                                tracing::debug!(
                                    per_notch = measured,
                                    max_notches,
                                    "长截图自适应速度上限"
                                );
                            }
                            if outcome.step > viewport_h.saturating_sub(16) && notches > 1 {
                                max_notches = (notches - 1).max(1);
                                notches = max_notches;
                                tracing::debug!(max_notches, "长截图步长过大，已降低滚轮格数");
                            } else {
                                let next = (notches as f32 * target_step / outcome.step as f32)
                                    .round()
                                    .clamp(1.0, max_notches as f32)
                                    as i32;
                                notches = next;
                            }
                        }
                        update_long_progress(shared, &session, outcome);
                        progressed = true;
                        break;
                    }
                    Err(LongCaptureError::NoScroll { .. }) => {
                        tracing::debug!("长截图：帧没有变化");
                        no_scroll_streak += 1;
                        if no_scroll_streak >= 2 {
                            no_scroll = session.frame_count() <= 1;
                            break;
                        }
                        attempt += 1;
                        if attempt > 2 {
                            no_scroll = true;
                            break;
                        }
                        // 平滑滚动/惯性可能还没结束：不重复发送滚轮，等一等再抓。
                        std::thread::sleep(Duration::from_millis(250));
                    }
                    Err(LongCaptureError::NoOverlap { .. }) => {
                        tracing::debug!("长截图：帧没有可识别的重叠");
                        attempt += 1;
                        if attempt > 1 {
                            truncated = true;
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(150));
                    }
                    Err(
                        LongCaptureError::FrameBudgetExceeded { .. }
                        | LongCaptureError::MemoryBudgetExceeded { .. },
                    ) => {
                        truncated = true;
                        break;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            if !progressed {
                break;
            }
        }
    }

    if canceled {
        if let Ok(mut shared) = shared.lock() {
            shared.closed = true;
            shared.busy = false;
            shared.processing = false;
            shared.touch();
        }
        notify(tr(Key::AppName), tr(Key::LongCaptureCancelled));
        return Ok(None);
    }

    if let Ok(mut shared) = shared.lock() {
        shared.processing = true;
        shared.touch();
    }
    let stitched = session.finish()?;
    let (width, height, rgba) = stitched.into_parts();
    let image = RawImage::from_rgba(width, height, rgba).context("长截图尺寸不一致")?;
    let (preview_w, preview_h) = preview_dimensions(width, height, 8192);
    let (_, _, preview_rgba) =
        resize_rgba_bilinear(width, height, image.rgba.as_ref(), preview_w, preview_h)?;
    let preview =
        RawImage::from_rgba(preview_w, preview_h, preview_rgba).context("长截图预览尺寸不一致")?;
    {
        let mut shared = shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        shared.phase = LongCapturePhase::Preview {
            preview,
            source_width: width,
            source_height: height,
        };
        shared.frames = session.frame_count();
        shared.length = height;
        shared.truncated = truncated;
        shared.no_scroll = no_scroll || session.frame_count() <= 1;
        shared.processing = false;
        shared.busy = false;
        shared.touch();
    }

    let origin = PhysicalPoint::new(rect.x, rect.y);
    let deadline = std::time::Instant::now() + Duration::from_secs(600);
    loop {
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
        let (closed, actions) = {
            let mut shared = shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !shared.actions.is_empty() {
                shared.busy = true;
            }
            (shared.closed, std::mem::take(&mut shared.actions))
        };
        if closed && actions.is_empty() {
            break;
        }
        for action in actions {
            let notice = match action {
                LongCaptureAction::Save => match save_long_capture(&image, config) {
                    Ok(Some(path)) => {
                        format!("{}：{}", tr(Key::LongCaptureSaved), path.display())
                    }
                    Ok(None) => tr(Key::NotifySaveCancelled).to_owned(),
                    Err(err) => user_message(&err),
                },
                LongCaptureAction::Copy => match backend.write_image(&image) {
                    Ok(()) => tr(Key::LongCaptureCopied).to_owned(),
                    Err(err) => user_message(&anyhow::Error::from(err)),
                },
                LongCaptureAction::Pin => {
                    // 不在这里先把预览窗关掉：让预览保持可见，由 Hub 等新贴图首帧
                    // 写入分层窗口并 flush DWM 后再发 PinPresented 关闭预览。
                    // 若预算拒绝/建窗失败，预览窗继续保留，长图结果不会丢失。
                    if let Ok(mut shared) = shared.lock() {
                        shared.hold_for_pin_transition();
                    }
                    return Ok(Some((image.clone(), origin)));
                }
                LongCaptureAction::Share => match share_long_capture(&image, config, backend) {
                    Ok(path) => format!("{}：{}", tr(Key::LongCaptureShared), path.display()),
                    Err(err) => user_message(&err),
                },
            };
            if let Ok(mut shared) = shared.lock() {
                shared.busy = false;
                shared.notice = Some(notice);
                shared.touch();
            }
        }
    }
    Ok(None)
}

fn capture_region_once(backend: &WinBackend, region: PhysicalRect) -> Result<RawImage> {
    let (sender, receiver) = std::sync::mpsc::channel();
    backend.request_region_no_cursor(region, sender)?;
    receiver
        .recv_timeout(Duration::from_secs(5))
        .context("等待区域抓取超时")?
        .map_err(anyhow::Error::from)
}

/// 把抓屏结果按质量档位缩放后送入拼接会话。
fn push_captured_frame(
    session: &mut LongCaptureSession,
    image: &RawImage,
    factor: u32,
) -> std::result::Result<PushOutcome, LongCaptureError> {
    if factor > 1 {
        let (width, height, rgba) =
            downscale_rgba(image.width, image.height, image.rgba.as_ref(), factor)?;
        session.push(FrameView::new(width, height, &rgba)?)
    } else {
        session.push(FrameView::new(
            image.width,
            image.height,
            image.rgba.as_ref(),
        )?)
    }
}

fn update_long_progress(
    shared: &Arc<Mutex<LongCaptureShared>>,
    session: &LongCaptureSession,
    outcome: PushOutcome,
) {
    if let Ok(mut shared) = shared.lock() {
        shared.frames = session.frame_count();
        shared.length = outcome.total_length;
        shared.step = outcome.step;
        shared.touch();
    }
}

/// 长图另存为：JPG 不支持超过 65535 像素的高度，超高时自动改用 PNG。
fn save_long_capture(image: &RawImage, config: &Config) -> Result<Option<std::path::PathBuf>> {
    let format = jta_rust_core::export::encode_for_format(&config.output.format);
    let tall = image.height > u16::MAX as u32;
    let extension = if tall { "png" } else { format };
    let suggested = crate::save::suggested_name(config)?;
    let default_name = if tall {
        std::path::Path::new(&suggested)
            .with_extension("png")
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("JtaRust.{extension}"))
    } else {
        suggested
    };
    let options = SaveOptions {
        default_name,
        extension: extension.to_owned(),
        filter_name: tr(Key::SaveDialogFilter).to_owned(),
    };
    let Some(mut path) = WinFileDialog.save_file(&options)? else {
        return Ok(None);
    };
    if tall
        && !path
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(".png")
    {
        path.set_extension("png");
    }
    crate::save::save_image_to(&path, image, config)?;
    info!(path = %path.display(), "长截图已保存");
    Ok(Some(path))
}

/// 分享：保存到默认目录，复制路径并打开资源管理器选中文件。
fn share_long_capture(
    image: &RawImage,
    config: &Config,
    backend: &WinBackend,
) -> Result<std::path::PathBuf> {
    let mut effective = config.clone();
    if effective.output.format.eq_ignore_ascii_case("jpg") && image.height > u16::MAX as u32 {
        effective.output.format = "png".into();
    }
    let path = crate::save::save_image(image, &effective)?;
    if let Err(err) = backend.write_text(&path.display().to_string()) {
        warn!(%err, "复制长截图路径失败");
    }
    match std::process::Command::new("explorer.exe")
        .arg(format!("/select,{}", path.display()))
        .spawn()
    {
        Ok(_) => {}
        Err(err) => warn!(%err, "打开资源管理器失败"),
    }
    Ok(path)
}

fn request_fullscreen() {
    let (state, commands) = transition(AppEvent::Hotkey(HotkeyKind::Capture));
    if state != AppState::Selecting || !commands.contains(&Command::Capture) {
        notify(tr(Key::AppName), tr(Key::NotifyCaptureBusy));
        return;
    }
    spawn_fullscreen();
}

fn spawn_fullscreen() {
    let _ = std::thread::Builder::new()
        .name("jta-rust-full".into())
        .spawn(move || {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
                    let _cloak = CaptureCloak::begin();
                    let backend = backend();
                    let frame = capture_once(&backend)?;
                    let target = jta_rust_win::cursor_monitor_bounds(&frame.monitors)
                        .unwrap_or_else(|| frame.bounds());
                    let image = crop(&frame, target)?;
                    backend.write_image(&image).context("写入剪贴板失败")?;
                    Ok(())
                }));
            match result {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    warn!(%err, "全屏截图失败");
                    notify(tr(Key::NotifyFullscreenFailedTitle), &user_message(&err));
                }
                Err(_) => {
                    tracing::error!("全屏截图线程发生 panic，已拦截");
                    notify(
                        tr(Key::NotifyFullscreenFailedTitle),
                        tr(Key::NotifyCaptureFailedBody),
                    );
                }
            }
            transition(AppEvent::CaptureFinished);
        });
}

fn spawn_pin_from_clipboard() {
    let _ = std::thread::Builder::new()
        .name("jta-rust-pin".into())
        .spawn(move || {
            let backend = backend();
            match backend.read_image() {
                Ok(Some(image)) => create_pin(image, None, false),
                Ok(None) => {
                    warn!("剪贴板里没有图片，无法贴图");
                    notify(
                        tr(Key::NotifyPinFailedTitle),
                        tr(Key::NotifyNoClipboardImage),
                    );
                    transition(AppEvent::PinCreated(false));
                }
                Err(err) => {
                    warn!(%err, "读取剪贴板失败");
                    notify(
                        tr(Key::NotifyPinFailedTitle),
                        tr(Key::NotifyReadClipboardFailed),
                    );
                    transition(AppEvent::PinCreated(false));
                }
            }
        });
}

fn spawn_pin_file(path: &str) {
    jta_rust_ui::overlay::prewarm_gpu();
    let path = path.to_owned();
    let _ = std::thread::Builder::new()
        .name("jta-rust-pin-file".into())
        .spawn(move || match image::open(&path) {
            Ok(decoded) => {
                let rgba = decoded.to_rgba8();
                match jta_rust_platform::RawImage::from_rgba(
                    rgba.width(),
                    rgba.height(),
                    rgba.into_raw(),
                ) {
                    Some(image) => create_pin(image, None, false),
                    None => {
                        notify(
                            tr(Key::NotifyPinFailedTitle),
                            tr(Key::NotifyNoClipboardImage),
                        );
                        transition(AppEvent::PinCreated(false));
                    }
                }
            }
            Err(err) => {
                warn!(%err, "读取图片失败");
                notify(
                    tr(Key::NotifyPinFailedTitle),
                    &format!("{} {err}", tr(Key::NotifyReadClipboardFailed)),
                );
                transition(AppEvent::PinCreated(false));
            }
        });
}

/// 创建贴图。
///
/// `anchor` 是**图片内容**左上角的屏幕物理坐标：
/// - 覆盖层点「贴图」时传选区原点，保证成品与预览像素级对齐（不受光标位置影响）；
/// - 剪贴板 / 文件贴图传 `None`，沿用「出现在光标处 + 恢复上次位置」的行为。
fn create_pin(
    image: jta_rust_platform::RawImage,
    anchor: Option<PhysicalPoint>,
    close_long_capture_on_pin: bool,
) {
    let ok = dispatch_pin(image, anchor, close_long_capture_on_pin);
    transition(AppEvent::PinCreated(ok));
}

/// 只负责预算检查与投递，不碰应用状态；长截图预览里点「贴图」时复用它。
fn dispatch_pin(
    image: RawImage,
    anchor: Option<PhysicalPoint>,
    close_long_capture_on_pin: bool,
) -> bool {
    jta_rust_ui::overlay::prewarm_gpu();
    let config = config();
    let windows = pin_windows()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .len();
    let pixels = PIN_PIXELS.load(Ordering::Relaxed);
    if !jta_rust_ui::pin::budget_allows(
        windows,
        pixels,
        &image,
        config.pin.max_windows as usize,
        config.pin.max_total_megapixels,
    ) {
        warn!("贴图数量或总像素超出预算，已拒绝创建");
        notify(tr(Key::NotifyPinFailedTitle), tr(Key::NotifyPinBudget));
        return false;
    }
    let cursor = jta_rust_win::cursor_position();
    let origin = anchor
        .or_else(|| cursor.map(|point| jta_rust_core::geom::PhysicalPoint::new(point.x, point.y)));
    let monitor_id = origin
        .and_then(|point| backend().monitor_at(point).ok().flatten())
        .map(|monitor| monitor.id);
    let fingerprint = image_fingerprint(&image);
    // 覆盖层贴图是「所见即所得」：位置、缩放、旋转都以选区为准，
    // 不恢复同内容图片的历史 placement，否则最终贴图会偏离刚才的预览。
    let placement = if anchor.is_some() {
        None
    } else {
        stored_placement(fingerprint)
    };
    let item = jta_rust_ui::pin::PinImage {
        image: image.clone(),
        position: origin,
        placement,
        monitor_id,
        persist_key: Some(fingerprint),
    };
    let clipboard = backend();
    let options = jta_rust_ui::pin::PinOptions {
        font: jta_rust_win::system_cjk_font(),
        opacity: config.pin.default_opacity,
        shadow: config.pin.shadow,
        scale_step: config.pin.scale_step,
        host: Some(Arc::new(AppPinHost)),
        copy: Some(Arc::new(move |image| {
            if let Err(err) = clipboard.write_image(image) {
                warn!(%err, "贴图复制失败");
            }
        })),
        save: Some(Arc::new(move |image| {
            if let Err(err) = crate::save::save_image(image, &config) {
                warn!(%err, "贴图保存失败");
            }
        })),
    };
    let dispatched = hub::dispatch(UiCommand::Pins(PinJob {
        images: vec![item],
        options,
        close_long_capture_on_pin,
    }));
    if let Err(err) = dispatched {
        warn!(%err, "投递贴图任务失败");
        notify(tr(Key::NotifyPinFailedTitle), &user_text(err.to_string()));
        return false;
    }
    true
}

fn spawn_settings() {
    let config = config();
    let view = jta_rust_ui::settings::SettingsView {
        capture_hotkey: config.hotkeys.capture.clone(),
        repeat_hotkey: config.hotkeys.repeat_last.clone(),
        pin_hotkey: config.hotkeys.pin_clipboard.clone(),
        toggle_pins_hotkey: config.hotkeys.toggle_pins.clone(),
        fullscreen_hotkey: config.hotkeys.capture_full.clone(),
        settings_hotkey: config.hotkeys.open_settings.clone(),
        save_dir: config.output.save_dir.clone(),
        format: config.output.format.clone(),
        jpg_quality: config.output.jpg_quality,
        filename_template: config.output.filename_template.clone(),
        copy_path_after_save: config.output.copy_path_after_save,
        default_color: config.annotate.default_color.clone(),
        default_width: u32::from(config.annotate.default_width),
        default_opacity: config.pin.default_opacity,
        max_megapixels: config.pin.max_total_megapixels,
        scale_step: config.pin.scale_step,
        start_with_windows: WinAutostart
            .is_enabled()
            .unwrap_or(config.general.start_with_windows),
        single_instance: config.general.single_instance,
        theme: config.general.theme.clone(),
        capture_backend: config.capture.backend.clone(),
        include_cursor: config.capture.include_cursor,
        long_scroll_step: config.long_capture.scroll_step_ratio(),
        long_settle_ms: config.long_capture.settle_ms.clamp(80, 1500) as u32,
        long_include_scrollbar: config.long_capture.include_scrollbar,
        long_quality: config.long_capture.quality().as_str().to_string(),
        long_max_megapixels: config.long_capture.max_megapixels.clamp(8, 192),
        history_enabled: config.history.enabled,
        history_max_items: config.history.max_items,
    };
    let config_path = match crate::paths::config_path() {
        Ok(path) => path,
        Err(err) => {
            warn!(%err, "无法解析配置路径");
            notify(
                tr(Key::NotifyOpenSettingsFailed),
                tr(Key::NotifyOpenSettingsFailed),
            );
            return;
        }
    };
    let sink: Arc<dyn Fn(HotkeyId) + Send + Sync> = Arc::new(handle_action);
    let on_save = Arc::new(move |next: jta_rust_ui::settings::SettingsView| {
        let mut updated = config.clone();
        updated.hotkeys.capture = next.capture_hotkey;
        updated.hotkeys.repeat_last = next.repeat_hotkey;
        updated.hotkeys.pin_clipboard = next.pin_hotkey;
        updated.hotkeys.toggle_pins = next.toggle_pins_hotkey;
        updated.hotkeys.capture_full = next.fullscreen_hotkey;
        updated.hotkeys.open_settings = next.settings_hotkey;
        updated.output.save_dir = next.save_dir;
        updated.output.format = if next.format.eq_ignore_ascii_case("jpg") {
            "jpg".into()
        } else {
            "png".into()
        };
        updated.output.jpg_quality = next.jpg_quality.clamp(1, 100);
        updated.output.filename_template = next.filename_template;
        updated.output.copy_path_after_save = next.copy_path_after_save;
        updated.annotate.default_color = next.default_color;
        updated.annotate.default_width = next.default_width.clamp(1, 20) as u8;
        updated.pin.default_opacity = next.default_opacity.clamp(0.1, 1.0);
        updated.pin.max_total_megapixels = next.max_megapixels.clamp(1, 128);
        updated.pin.scale_step = next.scale_step.clamp(0.01, 0.5);
        let autostart = if next.start_with_windows {
            WinAutostart.enable()
        } else {
            WinAutostart.disable()
        };
        if let Err(err) = autostart {
            warn!(%err, "设置开机自启失败");
            notify(tr(Key::NotifyAutostartFailed), &user_text(err.to_string()));
            updated.general.start_with_windows = WinAutostart.is_enabled().unwrap_or(false);
        } else {
            updated.general.start_with_windows = next.start_with_windows;
        }
        updated.general.single_instance = next.single_instance;
        updated.general.theme = next.theme;
        updated.capture.backend =
            jta_rust_platform::CapturePreference::parse(&next.capture_backend)
                .map(|value| value.as_str().to_string())
                .unwrap_or_else(|| "auto".into());
        updated.capture.include_cursor = next.include_cursor;
        updated.long_capture.scroll_step = next.long_scroll_step.clamp(0.2, 0.9);
        updated.long_capture.settle_ms = u64::from(next.long_settle_ms.clamp(80, 1500));
        updated.long_capture.include_scrollbar = next.long_include_scrollbar;
        updated.long_capture.quality = if next.long_quality.eq_ignore_ascii_case("standard") {
            "standard".into()
        } else {
            "high".into()
        };
        updated.long_capture.max_megapixels = next.long_max_megapixels.clamp(8, 192);
        updated.history.enabled = next.history_enabled;
        updated.history.max_items = next.history_max_items.clamp(1, 200);
        if let Err(err) = updated.save(&config_path) {
            warn!(%err, "保存设置失败");
            notify(
                tr(Key::NotifySaveSettingsFailed),
                &user_text(err.to_string()),
            );
            return;
        }
        replace_config(updated.clone());
        replace_backend(&updated);
        if let Err(err) = install_hotkeys(&updated, sink.clone(), true) {
            warn!(%err, "重新注册热键失败");
            notify(
                tr(Key::NotifyHotkeyApplyFailed),
                &user_text(err.to_string()),
            );
        } else {
            info!("设置已保存并热生效");
        }
    });
    let options = jta_rust_ui::settings::SettingsOptions {
        view,
        on_save,
        font: jta_rust_win::system_cjk_font(),
    };
    if let Err(err) = hub::dispatch(UiCommand::Settings(Box::new(SettingsJob { options }))) {
        warn!(%err, "投递设置窗口失败");
        notify(
            tr(Key::NotifyOpenSettingsFailed),
            &user_text(err.to_string()),
        );
    }
}

fn parse_color(value: &str) -> [u8; 3] {
    let value = value.trim().trim_start_matches('#');
    if value.len() != 6 {
        return [0xFF, 0x3B, 0x30];
    }
    let channel =
        |range: std::ops::Range<usize>| u8::from_str_radix(&value[range], 16).unwrap_or(0xFF);
    [channel(0..2), channel(2..4), channel(4..6)]
}

fn hex_color(color: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", color[0], color[1], color[2])
}

/// 记住本次标注的样式：默认色/线宽 + 最近使用色（ANN-09 / §9.6）。
fn remember_style(style: jta_rust_core::annotation::ShapeStyle) {
    let Ok(path) = crate::paths::config_path() else {
        return;
    };
    let mut updated = config();
    updated.annotate.default_color = hex_color(style.color);
    updated.annotate.default_width = style.width.clamp(1, 20) as u8;
    let mut recent: Vec<[u8; 3]> = updated
        .annotate
        .recent_colors
        .iter()
        .map(|value| parse_color(value))
        .collect();
    jta_rust_core::annotation::push_recent_color(&mut recent, style.color);
    updated.annotate.recent_colors = recent.iter().map(|color| hex_color(*color)).collect();
    if let Err(err) = updated.save(&path) {
        warn!(%err, "保存标注样式失败");
        return;
    }
    replace_config(updated);
}
