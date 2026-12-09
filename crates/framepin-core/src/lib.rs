//! 纯逻辑层：几何、图元、撤销栈、导出。
//!
//! 约束（见规格书 §15）：本 crate 不得依赖任何平台 crate，
//! 不得出现 `windows::` / `HWND` / `VK_*` / `objc2`。

pub mod annotation;
pub mod export;
pub mod geom;
pub mod i18n;
pub mod long_capture;

pub use geom::{
    FramePoint, PhysicalPoint, PhysicalRect, PhysicalSize, ScreenPoint, frame_rect_to_screen,
    screen_rect_to_frame,
};
