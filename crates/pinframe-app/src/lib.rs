//! 应用装配层：配置、日志、平台后端与 UI 的接线。

pub mod cli;
pub mod config;
pub mod logging;
pub mod paths;
pub mod save;

use anyhow::Result;
use pinframe_platform::ScreenCapture;
use tracing::{debug, info, warn};

pub fn run() -> Result<()> {
    let log_dir = paths::log_dir()?;
    let _log_guard = logging::init(&log_dir)?;

    info!(
        version = env!("CARGO_PKG_VERSION"),
        arch = std::env::consts::ARCH,
        "Pinframe 启动"
    );

    let config_path = paths::config_path()?;
    let config = config::Config::load_or_create(&config_path)?;
    info!(config_version = config.config_version, "配置已加载");
    // 路径含 Windows 用户名，只在 debug 级出现；默认 info 级不落盘（PRIVACY.md）。
    debug!(path = %config_path.display(), "配置文件位置");

    let backend = pinframe_win::WinBackend::with_options(pinframe_win::WinOptions {
        preference: config.capture.preference(),
        include_cursor: config.capture.include_cursor,
        wgc_slow_threshold: std::time::Duration::from_millis(
            config.capture.wgc_slow_threshold_ms.max(1),
        ),
    });
    info!(
        backend = backend.name(),
        preference = %backend.options().preference,
        "平台后端就绪"
    );
    // 把 WGC 的 150 ms 与 GPU 适配器的 270 ms 冷启动挪到后台，
    // 别让它们落在第一次热键上（§9.1 的预创建要求）。
    backend.prewarm_async();
    pinframe_ui::overlay::prewarm_gpu();

    match backend.monitors() {
        Ok(monitors) => {
            info!(count = monitors.len(), "枚举到显示器");
            for monitor in &monitors {
                debug!(
                    id = format_args!("0x{:08x}", monitor.id),
                    width = monitor.width,
                    height = monitor.height,
                    x = monitor.x,
                    y = monitor.y,
                    scale = monitor.scale,
                    primary = monitor.primary,
                    "显示器"
                );
            }
        }
        Err(err) => warn!(%err, "显示器信息暂不可用"),
    }

    let options = pinframe_ui::UiOptions::new("Pinframe").with_size(960, 640);
    pinframe_ui::run(options)?;

    info!("Pinframe 退出");
    Ok(())
}
