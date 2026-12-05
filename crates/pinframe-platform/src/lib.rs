//! 平台能力边界。
//!
//! 这里的类型刻意不暴露任何平台句柄（`HWND`、`ID3D11Texture2D`、`NSView`），
//! 上层只看到像素与坐标。v2 增加 macOS 时新增一个实现 crate，本文件不改。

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

/// 显示器描述。坐标与尺寸均为物理像素。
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

/// 一帧屏幕像素。`origin` 是虚拟桌面左上角，可为负。
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    /// RGBA8，长度必须等于 `width * height * 4`。
    pub rgba: Vec<u8>,
    pub monitors: Vec<MonitorInfo>,
}

/// 裸图像，用于剪贴板读写。
#[derive(Debug, Clone)]
pub struct RawImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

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
    fn monitors(&self) -> Result<Vec<MonitorInfo>>;
    fn capture_virtual_desktop(&self) -> Result<CapturedFrame>;
    fn capture_window(&self, id: WindowId) -> Result<CapturedFrame>;
}

pub trait ClipboardImage: Send + Sync {
    fn read_image(&self) -> Result<Option<RawImage>>;
    fn write_image(&self, image: &RawImage) -> Result<()>;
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
