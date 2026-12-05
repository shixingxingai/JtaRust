#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if let Err(err) = pinframe_app::run() {
        eprintln!("Pinframe 启动失败：{err:#}");
        std::process::exit(1);
    }
}
