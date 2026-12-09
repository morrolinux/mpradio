//! Minimal stderr logger. Level from `MPRADIO_LOG` (error|warn|info|debug|trace).

use std::io::Write;

struct Logger {
    start: std::time::Instant,
}

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        // Libraries (symphonia, zbus) only get to report problems.
        let limit = if m.target().starts_with("mpradio") { log::max_level() } else { log::LevelFilter::Warn };
        m.level() <= limit.min(log::max_level())
    }
    fn log(&self, r: &log::Record<'_>) {
        if self.enabled(r.metadata()) {
            let t = self.start.elapsed();
            let _ = writeln!(
                std::io::stderr().lock(),
                "[{:>5}.{:03} {:<5} {}] {}",
                t.as_secs(),
                t.subsec_millis(),
                r.level(),
                r.target().trim_start_matches("mpradio::"),
                r.args()
            );
        }
    }
    fn flush(&self) {}
}

pub fn init() {
    let level = std::env::var("MPRADIO_LOG").ok().and_then(|l| l.parse().ok()).unwrap_or(log::LevelFilter::Info);
    let logger = Box::leak(Box::new(Logger { start: std::time::Instant::now() }));
    let _ = log::set_logger(logger);
    log::set_max_level(level);
}
