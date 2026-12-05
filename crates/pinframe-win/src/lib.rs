//! Windows 平台实现。
//!
//! M0 只落地骨架：捕获、剪贴板、热键、自启均返回 `NotImplemented`。
//! M1 起在这里引入 `windows` crate，并保证 `pinframe-*` 的上层 crate 不受影响。

use pinframe_platform::{
    Autostart, CapturedFrame, ClipboardImage, HotkeyId, HotkeyManager, KeyCombo, MonitorInfo,
    PlatformError, RawImage, Result, ScreenCapture, WindowId,
};

#[derive(Debug, Default)]
pub struct WinBackend;

impl WinBackend {
    pub fn new() -> Self {
        Self
    }

    pub fn name(&self) -> &'static str {
        "windows"
    }
}

impl ScreenCapture for WinBackend {
    fn monitors(&self) -> Result<Vec<MonitorInfo>> {
        Err(PlatformError::NotImplemented("显示器枚举"))
    }

    fn capture_virtual_desktop(&self) -> Result<CapturedFrame> {
        Err(PlatformError::NotImplemented("虚拟桌面捕获"))
    }

    fn capture_window(&self, _id: WindowId) -> Result<CapturedFrame> {
        Err(PlatformError::NotImplemented("窗口捕获"))
    }
}

impl ClipboardImage for WinBackend {
    fn read_image(&self) -> Result<Option<RawImage>> {
        Err(PlatformError::NotImplemented("剪贴板读取"))
    }

    fn write_image(&self, _image: &RawImage) -> Result<()> {
        Err(PlatformError::NotImplemented("剪贴板写入"))
    }
}

impl HotkeyManager for WinBackend {
    fn register(&mut self, _id: HotkeyId, _combo: KeyCombo) -> Result<()> {
        Err(PlatformError::NotImplemented("全局热键"))
    }

    fn unregister_all(&mut self) {}
}

impl Autostart for WinBackend {
    fn enable(&self) -> Result<()> {
        Err(PlatformError::NotImplemented("开机自启"))
    }

    fn disable(&self) -> Result<()> {
        Err(PlatformError::NotImplemented("开机自启"))
    }

    fn is_enabled(&self) -> Result<bool> {
        Ok(false)
    }
}
