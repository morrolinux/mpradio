//! Minimal stderr logger. Level from `MPRADIO_LOG` (error|warn|info|debug|trace).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

/// The log file is rotated to `<name>.1` past this size (it lives in RAM).
const MAX_FILE: u64 = 512 * 1024;

struct Logger {
    start: std::time::Instant,
    file: Mutex<Option<(PathBuf, File)>>,
}

impl Logger {
    fn write_file(&self, line: &str) {
        let mut g = self.file.lock().unwrap();
        let Some((path, f)) = g.as_mut() else { return };
        if f.metadata().map(|m| m.len() > MAX_FILE).unwrap_or(false) {
            let _ = std::fs::rename(&*path, path.with_extension("log.1"));
            if let Ok(nf) = OpenOptions::new().create(true).append(true).open(&*path) {
                *f = nf;
            }
        }
        let _ = f.write_all(line.as_bytes());
    }
}

/// Also append log lines to `path` (in addition to stderr).
pub fn log_to_file(path: PathBuf) {
    if let Some(l) = LOGGER.get()
        && let Ok(f) = OpenOptions::new().create(true).append(true).open(&path)
    {
        *l.file.lock().unwrap() = Some((path, f));
    }
}

static LOGGER: std::sync::OnceLock<Logger> = std::sync::OnceLock::new();

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        // Libraries (symphonia, zbus) only get to report problems.
        let limit = if m.target().starts_with("mpradio") { log::max_level() } else { log::LevelFilter::Warn };
        m.level() <= limit.min(log::max_level())
    }
    fn log(&self, r: &log::Record<'_>) {
        if self.enabled(r.metadata()) {
            let t = self.start.elapsed();
            let line = format!(
                "[{:>5}.{:03} {:<5} {}] {}\n",
                t.as_secs(),
                t.subsec_millis(),
                r.level(),
                r.target().trim_start_matches("mpradio::"),
                r.args()
            );
            let _ = std::io::stderr().lock().write_all(line.as_bytes());
            self.write_file(&line);
        }
    }
    fn flush(&self) {}
}

pub fn init() {
    let level = std::env::var("MPRADIO_LOG").ok().and_then(|l| l.parse().ok()).unwrap_or(log::LevelFilter::Info);
    let logger = LOGGER.get_or_init(|| Logger { start: std::time::Instant::now(), file: Mutex::new(None) });
    let _ = log::set_logger(logger);
    log::set_max_level(level);
}
