//! 平台能力边界。
//!
//! 这里的类型刻意不暴露任何平台句柄（`HWND`、`ID3D11Texture2D`、`NSView`），
//! 上层只看到像素与坐标。v2 增加 macOS 时新增一个实现 crate，本文件不改。
//!
//! 形状对齐规格书 §7.3：`CapturedFrame.rgba` 用 `Arc<[u8]>`（三屏 4K ≈ 99 MB，
//! 按值传会多次大拷贝），捕获只暴露异步入口（同步实现阻塞 45~150 ms，违反
//! §8.3「主线程 ≤5 ms」）。

use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::Instant;

use jta_rust_core::geom::{PhysicalPoint, PhysicalRect};
use raw_window_handle::RawWindowHandle;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, PlatformError>;

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("{0} 尚未实现")]
    NotImplemented(&'static str),
    #[error("系统调用失败：{0}")]
    Os(String),
    #[error("权限不足：{0}")]
    PermissionDenied(String),
}

impl PlatformError {
    /// 把 Win32 的 `GetLastError` 包成可读错误。`what` 面向日志，写「做了什么」。
    pub fn win32(what: &str, code: u32) -> Self {
        Self::Os(format!("{what}失败（Win32 错误码 {code}）"))
    }
}

/// 本次抓取走的后端。自适应降级（§9.1）和日志都要它。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CaptureBackend {
    Wgc,
    Gdi,
}

impl CaptureBackend {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wgc => "wgc",
            Self::Gdi => "gdi",
        }
    }
}

impl std::fmt::Display for CaptureBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 抓取后端的**配置偏好**（§9.6 `[capture] backend`）。
///
/// 与 `CaptureBackend` 分开：后者是「这次实际走了哪条路」，前者是「用户要求走哪条」。
/// `Auto` 交给平台层做自适应降级（§9.1），`Wgc` / `Gdi` 是排障用的强制项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CapturePreference {
    #[default]
    Auto,
    Wgc,
    Gdi,
}

impl CapturePreference {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Wgc => "wgc",
            Self::Gdi => "gdi",
        }
    }

    /// 配置里写了不认识的值时返回 `None`，由调用方决定警告还是回退。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "wgc" => Some(Self::Wgc),
            "gdi" => Some(Self::Gdi),
            _ => None,
        }
    }
}

impl std::str::FromStr for CapturePreference {
    type Err = ();

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Self::parse(value).ok_or(())
    }
}

impl std::fmt::Display for CapturePreference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 显示器描述。坐标与尺寸均为物理像素（`ScreenSpace`，可为负）。
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorInfo {
    pub id: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub primary: bool,
    pub name: Option<String>,
}

impl MonitorInfo {
    pub fn bounds(&self) -> PhysicalRect {
        PhysicalRect::new(self.x, self.y, self.width, self.height)
    }
}

/// 一次抓取的结果。`origin_*` 是 `ScreenSpace` 下的虚拟桌面包围盒左上角（可为负）。
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    /// RGBA8，长度必须等于 `width * height * 4`。
    pub rgba: Arc<[u8]>,
    pub monitors: Vec<MonitorInfo>,
    pub backend: CaptureBackend,
    pub captured_at: Instant,
}

impl CapturedFrame {
    pub fn bounds(&self) -> PhysicalRect {
        PhysicalRect::new(self.origin_x, self.origin_y, self.width, self.height)
    }

    /// 帧内像素下标检查用的总字节数。
    pub fn expected_len(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }

    pub fn is_len_consistent(&self) -> bool {
        self.rgba.len() == self.expected_len()
    }
}

/// 裸图像，用于剪贴板读写。
#[derive(Debug, Clone)]
pub struct RawImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
}

impl RawImage {
    /// 长度不符时返回 `None`——宁可拒绝，也不要让下游按错的 stride 读内存。
    pub fn from_rgba(width: u32, height: u32, rgba: Vec<u8>) -> Option<Self> {
        let expected = width as usize * height as usize * 4;
        if width == 0 || height == 0 || rgba.len() != expected {
            return None;
        }
        Some(Self {
            width,
            height,
            rgba: Arc::from(rgba.into_boxed_slice()),
        })
    }
}

/// 异步捕获的回传通道。失败也走通道，调用方只需处理一种消息。
pub type CaptureSender = Sender<Result<CapturedFrame>>;

/// 区域抓取的回传通道（长截图预研用，见 `jta_rust_core::long_capture`）。
pub type ImageSender = Sender<Result<RawImage>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HotkeyId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyCode {
    Function(u8),
    Character(char),
    Escape,
    Enter,
    Space,
    Tab,
}

/// 逻辑按键组合。平台层负责映射到 `VK_*` / 虚拟键码，上层不碰具体键码。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyCombo {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    pub key: KeyCode,
}

impl KeyCombo {
    /// 解析配置里的 `Ctrl+Shift+F3` / `F1` / `Shift+F1`（逻辑修饰键，§5.6）。
    pub fn parse(value: &str) -> Option<Self> {
        let mut combo = Self {
            ctrl: false,
            alt: false,
            shift: false,
            meta: false,
            key: KeyCode::Escape,
        };
        let mut key = None;
        for part in value.split('+') {
            match part.trim().to_ascii_lowercase().as_str() {
                "ctrl" | "control" => combo.ctrl = true,
                "alt" => combo.alt = true,
                "shift" => combo.shift = true,
                "meta" | "win" | "cmd" => combo.meta = true,
                other if other.starts_with('f') => {
                    let number: u8 = other[1..].parse().ok()?;
                    if !(1..=24).contains(&number) {
                        return None;
                    }
                    key = Some(KeyCode::Function(number));
                }
                other => {
                    let mut chars = other.chars();
                    let first = chars.next()?;
                    if chars.next().is_some() {
                        return None;
                    }
                    key = Some(KeyCode::Character(first.to_ascii_uppercase()));
                }
            }
        }
        combo.key = key?;
        Some(combo)
    }
}

#[cfg(test)]
mod key_combo_tests {
    use super::*;

    #[test]
    fn parses_configured_hotkeys() {
        assert_eq!(
            KeyCombo::parse("Ctrl+Shift+F3"),
            Some(KeyCombo {
                ctrl: true,
                alt: false,
                shift: true,
                meta: false,
                key: KeyCode::Function(3),
            })
        );
        assert_eq!(KeyCombo::parse("F1").unwrap().key, KeyCode::Function(1));
        assert!(KeyCombo::parse("Ctrl+").is_none());
    }
}

pub trait ScreenCapture: Send + Sync {
    /// 枚举显示器与虚拟桌面包围盒。**每次热键都重新调用**，不缓存（§3.1）。
    fn monitors(&self) -> Result<Vec<MonitorInfo>>;

    fn virtual_desktop_bounds(&self) -> Result<PhysicalRect>;

    /// 发起一次虚拟桌面抓取，结果经 `tx` 送回。
    fn request_virtual_desktop(&self, tx: CaptureSender) -> Result<()>;

    fn request_window(&self, id: WindowId, tx: CaptureSender) -> Result<()>;

    /// 长截图预研接口：按屏幕物理矩形抓取一帧（固定视口反复调用即可滚动采集）。
    ///
    /// 默认未实现，非 Windows 平台可以后续补；Windows 后端直接对目标矩形做 GDI
    /// 抓屏（不先抓全虚拟桌面再裁剪，也不走每帧 WGC 会话），避免全屏重读与采集边框闪烁。
    fn request_region(&self, region: PhysicalRect, tx: ImageSender) -> Result<()> {
        let _ = (region, tx);
        Err(PlatformError::NotImplemented("区域抓取"))
    }

    /// 长截图专用：抓取区域但**不把鼠标光标画进画面**。
    ///
    /// 自动滚动需要把光标放到目标窗口上；如果用户开启了「捕获鼠标光标」，
    /// 每一帧都会把同一个箭头拼进长图。默认实现退回普通区域抓取。
    fn request_region_no_cursor(&self, region: PhysicalRect, tx: ImageSender) -> Result<()> {
        self.request_region(region, tx)
    }
}

/// 滚轮方向（长截图的自动滚动）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollDirection {
    Vertical,
    Horizontal,
}

/// 输入注入能力（长截图自动滚动）。
///
/// 实现在平台 crate 内部（Windows 用 `SendInput`），上层只描述「在哪个屏幕坐标、
/// 向哪个方向滚几格」，不接触 `MOUSEINPUT` 之类的原生类型。
pub trait ScrollInput: Send + Sync {
    /// 向 `point` 下的目标窗口发送滚轮。`notches` 正数表示向下/向右滚动。
    ///
    /// 实现应尽量使用消息投递而不是真实鼠标输入：长截图不应移动用户光标，
    /// 也不应依赖目标窗口当前是否拥有焦点。
    fn scroll_at(
        &self,
        point: PhysicalPoint,
        notches: i32,
        direction: ScrollDirection,
    ) -> Result<()>;
}

/// 窗口级命中结果（CAP-05）。`rect` 是 DWM 扩展边框，不是 `GetWindowRect`。
#[derive(Debug, Clone, PartialEq)]
pub struct WindowHit {
    pub id: WindowId,
    pub rect: PhysicalRect,
    pub title: Option<String>,
}

pub trait Pointer: Send + Sync {
    /// 当前光标位置，`ScreenSpace` 物理像素。
    fn cursor_position(&self) -> Result<PhysicalPoint>;

    fn monitor_at(&self, p: PhysicalPoint) -> Result<Option<MonitorInfo>>;

    /// 窗口级选择的命中测试（CAP-05）；默认未实现，供非 Windows 平台降级。
    fn window_at(&self, p: PhysicalPoint) -> Result<Option<WindowHit>> {
        let _ = p;
        Ok(None)
    }
}

pub trait ClipboardImage: Send + Sync {
    fn read_image(&self) -> Result<Option<RawImage>>;

    /// 同步写 `CF_DIBV5`（「剪贴板可用」以它为准，§9.5），随后异步补写 `PNG`。
    fn write_image(&self, image: &RawImage) -> Result<()>;

    /// `C` 复制色值走这里；v1 只写 UTF-16 纯文本。
    fn write_text(&self, text: &str) -> Result<()> {
        let _ = text;
        Err(PlatformError::NotImplemented("写纯文本剪贴板"))
    }

    /// 剪贴板上是否已有 `PNG` 格式（§9.5 双格式，`--probe` 用它自检）。
    ///
    /// 给默认实现是为了不逼 macOS 实现照搬 Windows 的格式名。
    fn has_png(&self) -> bool {
        false
    }

    /// 等异步补写（PNG 等）落袋。CLI 在进程退出前必须调用，否则后台线程会被直接杀掉；
    /// GUI 常驻进程不需要。
    fn flush_async(&self) {}
}

pub trait HotkeyManager {
    fn register(&mut self, id: HotkeyId, combo: KeyCombo) -> Result<()>;
    fn unregister_all(&mut self);
    /// 注册失败时给出占用方提示（SYS-01）。拿不到进程名时也要返回一句人话。
    fn probe_conflict(&self, combo: KeyCombo) -> Result<Option<String>> {
        let _ = combo;
        Ok(None)
    }
}

pub trait Autostart {
    fn enable(&self) -> Result<()>;
    fn disable(&self) -> Result<()>;
    fn is_enabled(&self) -> Result<bool>;
}

/// 原生文件保存对话框的入参（§7.3 `FileDialog`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveOptions {
    pub default_name: String,
    pub extension: String,
    pub filter_name: String,
}

pub trait FileDialog: Send + Sync {
    fn save_file(&self, options: &SaveOptions) -> Result<Option<std::path::PathBuf>>;
}

/// 托盘菜单项。`id` 与 `TrayAction` 的序号一致，action 由 app 层解释。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    pub id: u32,
    pub label: String,
    pub enabled: bool,
}

pub trait Tray: Send + Sync {
    fn set_menu(&self, items: Vec<MenuItem>) -> Result<()>;
}

pub trait Notifier: Send + Sync {
    fn notify(&self, title: &str, body: &str) -> Result<()>;
}

pub trait SingleInstance: Send + Sync {
    /// true 表示本进程是首实例。
    fn acquire(&self) -> Result<bool>;
    /// 把命令行参数转发给已有实例（§9.7）。
    fn forward(&self, args: &[String]) -> Result<()>;
}

/// 窗口的平台特化行为（§7.3）。
///
/// 唯一合法的句柄通道是 `raw-window-handle`：UI 持有 winit 窗口，
/// app 把 `window_handle()` 交给平台 crate 转成原生句柄。
/// `jta-rust-ui` 因此不直接写任何 `WS_EX_*` 样式位。
pub trait WindowExt: Send + Sync {
    fn attach(handle: RawWindowHandle) -> Result<Self>
    where
        Self: Sized;

    fn set_click_through(&self, on: bool);
    fn set_always_on_top(&self, on: bool);
    fn set_skip_taskbar(&self, on: bool);
    /// 点击不抢焦点（PIN-03）：`WS_EX_NOACTIVATE`。
    fn set_no_activate(&self, on: bool);
    /// 提升到置顶层最上面，但不激活（PIN-11）。
    fn raise(&self);
    /// 单次 `SetWindowPos` 同时设置位置与尺寸（物理像素，无边框窗口外框即客户区）。
    ///
    /// 缩放/旋转贴图时若先 move 再 resize，Windows 会合成出「新位置旧尺寸」的
    /// 中间帧（旧图被拉伸/露透明）；DPI 切换后也需要它把窗口一次性拉回目标矩形。
    fn set_bounds(&self, x: i32, y: i32, width: u32, height: u32);
    /// 用户在托盘里隐藏/显示贴图（真的从屏幕消失）。
    fn set_cloaked(&self, on: bool);
    /// 只对抓屏隐藏：窗口仍显示在屏幕上，但不进 WGC/GDI 的冻结帧（§5.1）。
    fn set_capture_hidden(&self, on: bool);
    /// IME 候选框定位（R1 降级方案）：物理像素坐标。
    fn set_ime_position(&self, x: i32, y: i32);
    /// 当前窗口在 `ScreenSpace` 下的物理矩形。
    fn outer_rect(&self) -> Result<PhysicalRect>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_bounds_uses_physical_pixels() {
        let monitor = MonitorInfo {
            id: 1,
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            primary: false,
            name: None,
        };
        assert_eq!(monitor.bounds(), PhysicalRect::new(-1920, 0, 1920, 1080));
    }

    #[test]
    fn raw_image_rejects_wrong_length() {
        assert!(RawImage::from_rgba(2, 2, vec![0; 15]).is_none());
        assert!(RawImage::from_rgba(0, 2, Vec::new()).is_none());
        let image = RawImage::from_rgba(2, 2, vec![0; 16]).unwrap();
        assert_eq!(image.rgba.len(), 16);
    }

    #[test]
    fn captured_frame_checks_length() {
        let frame = CapturedFrame {
            width: 4,
            height: 2,
            origin_x: -4,
            origin_y: 0,
            rgba: Arc::from(vec![0u8; 32].into_boxed_slice()),
            monitors: Vec::new(),
            backend: CaptureBackend::Gdi,
            captured_at: Instant::now(),
        };
        assert!(frame.is_len_consistent());
        assert_eq!(frame.bounds(), PhysicalRect::new(-4, 0, 4, 2));
        assert_eq!(frame.backend.as_str(), "gdi");
        assert_eq!(frame.backend.to_string(), "gdi");
    }

    #[test]
    fn capture_preference_parses_config_values() {
        assert_eq!(CapturePreference::default(), CapturePreference::Auto);
        assert_eq!(
            CapturePreference::parse("WGC"),
            Some(CapturePreference::Wgc),
            "大小写不敏感，手写配置常见大写"
        );
        assert_eq!(
            CapturePreference::parse(" gdi "),
            Some(CapturePreference::Gdi)
        );
        assert_eq!(
            CapturePreference::parse("auto"),
            Some(CapturePreference::Auto)
        );
        assert_eq!(CapturePreference::parse("dxgi"), None);
        assert_eq!("wgc".parse::<CapturePreference>().unwrap().as_str(), "wgc");
        assert!("dxgi".parse::<CapturePreference>().is_err());
    }
}
