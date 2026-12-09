//! 窗口与渲染层。
//!
//! 约束：本 crate 只依赖 winit / wgpu / egui，不出现 `windows::` / `HWND` / `VK_*`；
//! 平台特化行为走 trait（`PinWindowHost` / `OverlayWindowHost`）。
//!
//! GUI 常驻进程只有一个 `EventLoop`，由 [`hub`] 统一创建窗口并按 `WindowId` 分发事件。
//! `overlay` / `pin` / `settings` 自带的 `run()` 只给 CLI 一次性进程用。

pub mod hub;
pub mod long_capture;
pub mod overlay;
pub mod pin;
pub mod settings;

pub use hub::request_quit;
