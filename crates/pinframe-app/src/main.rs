// GUI 用 windows 子系统，避免双击时弹控制台。
// 注意：release 版的 `--probe` / `--capture-full` 因此看不到控制台输出（功能本身照常执行，
// 摘要也写进日志）。控制台接管（AttachConsole）随 M5 的 SYS-08 一起补。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;

fn main() -> ExitCode {
    match pinframe_app::cli::run() {
        Ok(code) => ExitCode::from(code as u8),
        Err(err) => {
            eprintln!("Pinframe 失败：{err:#}");
            ExitCode::FAILURE
        }
    }
}
