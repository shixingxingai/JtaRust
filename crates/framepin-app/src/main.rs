// GUI 用 windows 子系统，避免双击时弹控制台。
// CLI 模式在 M5 用 AttachConsole 挂到父进程控制台后输出（SYS-08）。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;

fn main() -> ExitCode {
    // release 下没有控制台时挂接父进程；GUI 或已有控制台时是空操作。
    framepin_win::attach_console();
    match framepin_app::cli::run() {
        Ok(code) => ExitCode::from(code as u8),
        Err(err) => {
            eprintln!("FramePin 失败：{err:#}");
            ExitCode::FAILURE
        }
    }
}
