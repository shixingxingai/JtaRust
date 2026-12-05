//! 日志：按天轮转到 `%LOCALAPPDATA%\Pinframe\logs`，保留 7 天，同时输出到控制台。
//!
//! 隐私约束（`PRIVACY.md` / 规格书 §6.4）：
//! - 默认 `info` 级，**不记图像内容、窗口标题、按键、剪贴板文本**；
//! - 文件路径只在 `debug` 级出现（含用户名），排障时才用 `RUST_LOG` 打开；
//! - 超过 [`KEEP_DAYS`] 天的日志在启动时删除，避免无限增长。

use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// 日志保留天数。`PRIVACY.md` 对外承诺的也是这个数字，改这里必须同步改文档。
pub const KEEP_DAYS: u64 = 7;

/// 必须活到进程结束，否则后台写线程会被提前关闭。
pub struct LogGuard(#[allow(dead_code)] WorkerGuard);

pub fn init(log_dir: &Path) -> Result<LogGuard> {
    std::fs::create_dir_all(log_dir)
        .with_context(|| format!("创建日志目录失败：{}", log_dir.display()))?;

    let file_appender = tracing_appender::rolling::daily(log_dir, "pinframe.log");
    let (file_writer, guard) = tracing_appender::non_blocking(file_appender);

    // 默认 info（规格书 §6.3）。不要在这里默认开 debug —— debug 会带上文件路径。
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(file_writer))
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .init();

    // 订阅器就绪后再清理，失败才能被看到。
    prune_old_logs(log_dir, KEEP_DAYS);

    Ok(LogGuard(guard))
}

/// 删除 mtime 早于 `keep_days` 天的 `pinframe.log*` 文件。
///
/// 故意只动本程序的日志文件：目录里若混进别的文件（用户误放、卸载残留）不碰。
/// 失败只记 warn，不影响启动。
fn prune_old_logs(log_dir: &Path, keep_days: u64) {
    let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_secs(keep_days * 86_400))
    else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(log_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_our_log = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("pinframe.log"));
        if !is_our_log {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if modified < cutoff {
            match std::fs::remove_file(&path) {
                Ok(()) => tracing::debug!(path = %path.display(), "已清理过期日志"),
                Err(err) => tracing::warn!(path = %path.display(), %err, "清理过期日志失败"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU32, Ordering};
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "pinframe-log-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn touch(path: &Path, age: Duration) {
        fs::write(path, b"x").unwrap();
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    #[test]
    fn removes_only_old_own_logs() {
        let dir = TempDir::new();
        let old = dir.path().join("pinframe.log.2020-01-01");
        let fresh = dir.path().join("pinframe.log.2026-12-05");
        let foreign = dir.path().join("notes.txt");

        touch(&old, Duration::from_secs((KEEP_DAYS + 1) * 86_400));
        touch(&fresh, Duration::from_secs(0));
        touch(&foreign, Duration::from_secs((KEEP_DAYS + 1) * 86_400));

        prune_old_logs(dir.path(), KEEP_DAYS);

        assert!(!old.exists(), "过期日志应被删除");
        assert!(fresh.exists(), "当天日志必须保留");
        assert!(foreign.exists(), "不属于本程序的日志不能动");
    }

    #[test]
    fn keeps_log_just_within_retention() {
        let dir = TempDir::new();
        let recent = dir.path().join("pinframe.log.2026-12-04");

        touch(&recent, Duration::from_secs((KEEP_DAYS - 1) * 86_400));

        prune_old_logs(dir.path(), KEEP_DAYS);

        assert!(recent.exists(), "6 天前的日志仍在保留期内");
    }
}
