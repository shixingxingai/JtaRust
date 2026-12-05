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

use pinframe_core::geom::{PhysicalPoint, PhysicalRect};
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

pub trait ScreenCapture: Send + Sync {
    /// 枚举显示器与虚拟桌面包围盒。**每次热键都重新调用**，不缓存（§3.1）。
    fn monitors(&self) -> Result<Vec<MonitorInfo>>;

    fn virtual_desktop_bounds(&self) -> Result<PhysicalRect>;

    /// 发起一次虚拟桌面抓取，结果经 `tx` 送回。
    fn request_virtual_desktop(&self, tx: CaptureSender) -> Result<()>;

    fn request_window(&self, id: WindowId, tx: CaptureSender) -> Result<()>;
}

pub trait Pointer: Send + Sync {
    /// 当前光标位置，`ScreenSpace` 物理像素。
    fn cursor_position(&self) -> Result<PhysicalPoint>;

    fn monitor_at(&self, p: PhysicalPoint) -> Result<Option<MonitorInfo>>;
}

pub trait ClipboardImage: Send + Sync {
    fn read_image(&self) -> Result<Option<RawImage>>;

    /// 同步写 `CF_DIBV5`（「剪贴板可用」以它为准，§9.5），随后异步补写 `PNG`。
    fn write_image(&self, image: &RawImage) -> Result<()>;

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
}

pub trait Autostart {
    fn enable(&self) -> Result<()>;
    fn disable(&self) -> Result<()>;
    fn is_enabled(&self) -> Result<bool>;
}

/// 窗口的平台特化行为。
///
/// M4 落地：届时由平台 crate 针对原生窗口句柄实现，
/// `pinframe-ui` 不直接写 `WS_EX_*` 样式位。
pub trait WindowExt {
    fn set_click_through(&self, on: bool);
    fn set_always_on_top(&self, on: bool);
    fn set_skip_taskbar(&self, on: bool);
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
