//! 应用装配层：配置、日志、平台后端与 UI 的接线。

pub mod cli;
pub mod config;
pub mod gui;
pub mod logging;
pub mod paths;
pub mod save;
pub mod state;

use anyhow::Result;

/// 与应用入口等价的 GUI 启动（保留给内部调用与未来的单实例转发）。
pub fn run() -> Result<()> {
    gui::run()
}
