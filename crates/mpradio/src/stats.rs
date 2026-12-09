//! Periodic load report, to diagnose audio drop-outs on slow boards:
//! whole-system CPU, mpradio, the transmitter process, and how much of the
//! time the engine spent blocked on the transmitter (≈ 0% means mpradio cannot
//! keep up; high means it is comfortably ahead).

use std::time::{Duration, Instant};

/// Linux USER_HZ: /proc times are in 1/100 s on every architecture we run on.
const HZ: f64 = 100.0;

fn system_ticks() -> Option<(u64, u64)> {
    let s = std::fs::read_to_string("/proc/stat").ok()?;
    let line = s.lines().next()?;
    let v: Vec<u64> = line.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
    let total: u64 = v.iter().sum();
    let idle = v.get(3).copied().unwrap_or(0) + v.get(4).copied().unwrap_or(0);
    Some((total, idle))
}

fn process_secs(pid: u32) -> Option<f64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the parenthesised command name; utime and stime are fields 14 and 15.
    let rest = &s[s.rfind(')')? + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    let ticks = f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?;
    Some(ticks as f64 / HZ)
}

fn self_secs() -> f64 {
    // SAFETY: getrusage fills the struct we pass.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

#[derive(Debug)]
pub struct LoadMonitor {
    every: Duration,
    at: Instant,
    sys: Option<(u64, u64)>,
    me: f64,
    child: Option<(u32, f64)>,
    blocked: Duration,
}

impl LoadMonitor {
    pub fn new(every: Duration) -> Self {
        LoadMonitor {
            every,
            at: Instant::now(),
            sys: system_ticks(),
            me: self_secs(),
            child: None,
            blocked: Duration::ZERO,
        }
    }

    /// Account time spent blocked writing to the output.
    pub fn add_blocked(&mut self, d: Duration) {
        self.blocked += d;
    }

    /// Returns a report line when the period has elapsed.
    pub fn tick(&mut self, child_pid: Option<u32>) -> Option<String> {
        let elapsed = self.at.elapsed();
        if elapsed < self.every {
            return None;
        }
        let wall = elapsed.as_secs_f64();
        let mut parts = Vec::new();
        let sys = system_ticks();
        if let (Some((t0, i0)), Some((t1, i1))) = (self.sys, sys) {
            let dt = (t1 - t0).max(1) as f64;
            parts.push(format!("system {:.0}% busy", 100.0 * (1.0 - (i1 - i0) as f64 / dt)));
        }
        let me = self_secs();
        parts.push(format!("mpradio {:.0}%", 100.0 * (me - self.me) / wall));
        let child_now = child_pid.and_then(|p| process_secs(p).map(|s| (p, s)));
        if let (Some((p0, s0)), Some((p1, s1))) = (self.child, child_now)
            && p0 == p1
        {
            parts.push(format!("pi_fm_adv {:.0}%", 100.0 * (s1 - s0) / wall));
        }
        parts.push(format!("waiting on transmitter {:.0}%", 100.0 * self.blocked.as_secs_f64() / wall));
        self.at = Instant::now();
        self.sys = sys;
        self.me = me;
        self.child = child_now;
        self.blocked = Duration::ZERO;
        Some(format!("load: {}", parts.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_own_process() {
        assert!(process_secs(std::process::id()).is_some());
        let mut m = LoadMonitor::new(Duration::ZERO);
        let line = m.tick(Some(std::process::id())).unwrap();
        assert!(line.starts_with("load: system"), "{line}");
    }
}
