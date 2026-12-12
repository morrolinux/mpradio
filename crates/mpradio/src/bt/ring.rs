//! Jitter buffer between the Bluetooth receive thread and the engine.
//!
//! The phone's clock and the Pi's clock drift apart by some ppm. The buffer
//! steers the total latency (what it holds plus what is queued towards the
//! transmitter) to [`TARGET`] by playing imperceptibly faster or slower, so
//! it neither runs dry nor grows until something has to be cut.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::audio::{CHANNELS, RATE};

const fn frames(ms: usize) -> usize {
    RATE as usize * ms / 1000
}

/// Latency to hold, in frames, from the Bluetooth socket to the transmitter.
/// Longer gaps are covered by the transmitter's own buffer (see the engine).
pub const TARGET_MS: usize = 120;
const TARGET: usize = frames(TARGET_MS);
/// Beyond this the stream cannot be steered back in reasonable time: cut it.
const HIGH: usize = frames(700);
/// Latency errors smaller than this are left alone.
const DEAD_BAND: f32 = frames(5) as f32;
/// Excess above which silent passages are skipped.
const SKIP_SILENCE: usize = frames(20);
const SILENCE_PEAK: u16 = 32;
/// Smoothing of the measured latency, per block (~1 s with 23 ms blocks):
/// packets come in bursts, only the trend matters.
const SMOOTHING: f32 = 0.023;
/// Correct 1/512 of the error per block, at most 8 frames: 0.8% with blocks
/// of 1024 frames, and 0.1% (2 cents) when following the clock drift.
const CORRECTION: f32 = 1.0 / 512.0;
const MAX_CORRECTION: f32 = 8.0;
/// No packets for this long = the phone stopped streaming.
const ACTIVE_TIMEOUT: Duration = Duration::from_millis(1500);

/// What happened since the last report.
#[derive(Debug, Default)]
struct Stats {
    dropouts: u32,
    overflows: u32,
    lost_packets: u32,
    longest_gap: Duration,
}

#[derive(Debug, Default)]
struct Inner {
    buf: VecDeque<i16>,
    last_push: Option<Instant>,
    primed: bool,
    /// Ran dry: a drop-out if the stream goes on, else the phone just stopped.
    ran_dry: bool,
    /// Smoothed total latency, in frames.
    level: f32,
    /// The last frame played (the interpolator needs it).
    last: [i16; CHANNELS],
    stats: Stats,
}

impl Inner {
    fn take(&mut self, frames: usize) -> std::collections::vec_deque::Drain<'_, i16> {
        if let Some(i) = (frames * CHANNELS).checked_sub(CHANNELS) {
            self.last = [self.buf[i], self.buf[i + 1]];
        }
        self.buf.drain(..frames * CHANNELS)
    }

    /// Append `n` frames to `out`, made from the next `used` ones.
    fn stretch(&mut self, n: usize, used: usize, out: &mut Vec<i16>) {
        let last = self.last;
        let buf = &*self.buf.make_contiguous();
        for k in 0..n {
            // Both ends fall exactly on a frame: blocks join seamlessly.
            let (i, t) = (k * used / n, (k * used % n) as f32 / n as f32);
            for c in 0..CHANNELS {
                let at = |i: usize| buf[i * CHANNELS + c] as f32;
                let p0 = if i == 0 { last[c] as f32 } else { at(i - 1) };
                let (p1, p2, p3) = (at(i), at(i + 1), at(i + 2));
                let a = -0.5 * p0 + 1.5 * p1 - 1.5 * p2 + 0.5 * p3;
                let b = p0 - 2.5 * p1 + 2.0 * p2 - 0.5 * p3;
                let d = -0.5 * p0 + 0.5 * p2;
                out.push((((a * t + b) * t + d) * t + p1) as i16);
            }
        }
        self.take(used);
    }

    fn skip_silence(&mut self, n: usize, downstream: usize) {
        while self.buf.len() >= 2 * n * CHANNELS
            && self.buf.len() / CHANNELS + downstream > TARGET + SKIP_SILENCE + n
            && self.buf.iter().take(n * CHANNELS).all(|s| s.unsigned_abs() <= SILENCE_PEAK)
        {
            self.take(n);
            self.level -= n as f32;
        }
    }
}

#[derive(Debug, Default)]
pub struct BtRing {
    inner: Mutex<Inner>,
}

impl BtRing {
    pub fn push(&self, pcm: &[i16]) {
        let mut g = self.inner.lock().unwrap();
        g.buf.extend(pcm);
        if g.buf.len() > HIGH * CHANNELS {
            let excess = g.buf.len() / CHANNELS - TARGET;
            g.take(excess);
            g.level = TARGET as f32;
            g.stats.overflows += 1;
        }
        let now = Instant::now();
        if let Some(gap) = g.last_push.map(|t| now - t).filter(|&gap| gap < ACTIVE_TIMEOUT) {
            g.stats.longest_gap = g.stats.longest_gap.max(gap);
            g.stats.dropouts += g.ran_dry as u32;
        }
        g.ran_dry = false;
        g.last_push = Some(now);
    }

    /// The radio link lost `n` packets.
    pub fn lost(&self, n: u32) {
        self.inner.lock().unwrap().stats.lost_packets += n;
    }

    pub fn is_active(&self) -> bool {
        self.inner.lock().unwrap().last_push.is_some_and(|t| t.elapsed() < ACTIVE_TIMEOUT)
    }

    /// Playing, as opposed to filling up before starting.
    pub fn is_primed(&self) -> bool {
        self.inner.lock().unwrap().primed
    }

    /// Append exactly `n` stereo frames to `out`, or nothing and return false
    /// if they are not there yet. `downstream` is how many frames are queued
    /// between this buffer and the transmitter.
    pub fn pull(&self, n: usize, downstream: usize, out: &mut Vec<i16>) -> bool {
        let mut g = self.inner.lock().unwrap();
        let total = (g.buf.len() / CHANNELS + downstream) as f32;
        if !g.primed {
            if total < TARGET as f32 {
                return false;
            }
            g.primed = true;
            g.level = total;
        }
        if g.buf.len() < n * CHANNELS {
            return false;
        }
        g.level += (total - g.level) * SMOOTHING;
        g.skip_silence(n, downstream);
        let error = g.level - TARGET as f32;
        let fix = if error.abs() < DEAD_BAND {
            0.0
        } else {
            (error * CORRECTION).abs().clamp(1.0, MAX_CORRECTION).copysign(error).trunc()
        };
        let have = g.buf.len() / CHANNELS;
        let used = n.saturating_add_signed(fix as isize);
        if fix != 0.0 && have >= used + 2 {
            g.stretch(n, used, out);
            g.level -= fix;
            return true;
        }
        out.extend(g.take(n));
        true
    }

    /// Give up waiting: append what is left, then silence up to `n` frames,
    /// and fill up again before playing.
    pub fn flush(&self, n: usize, out: &mut Vec<i16>) {
        let mut g = self.inner.lock().unwrap();
        let end = out.len() + n * CHANNELS;
        if g.primed {
            let left = n.min(g.buf.len() / CHANNELS);
            out.extend(g.take(left));
            g.primed = false;
            g.ran_dry = true;
        }
        out.resize(end, 0);
    }

    /// One line on how the stream went since the last call.
    pub fn report(&self) -> String {
        let mut g = self.inner.lock().unwrap();
        let s = std::mem::take(&mut g.stats);
        format!(
            "bluetooth: buffered {:.0} ms, {} drop-out(s), {} overflow(s), {} packet(s) lost, longest gap {} ms",
            g.level * 1000.0 / RATE as f32,
            s.dropouts,
            s.overflows,
            s.lost_packets,
            s.longest_gap.as_millis()
        )
    }

    pub fn clear(&self) {
        *self.inner.lock().unwrap() = Inner::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const N: usize = 1024;

    fn ring_len(r: &BtRing) -> usize {
        r.inner.lock().unwrap().buf.len() / CHANNELS
    }

    #[test]
    fn buffers_then_plays_then_rebuffers() {
        let r = BtRing::default();
        let mut out = Vec::new();
        r.push(&vec![100; TARGET]);
        assert!(!r.pull(10, 0, &mut out) && out.is_empty(), "half full: not yet");
        assert!(r.pull(10, TARGET / 2, &mut out), "what is queued downstream counts");
        assert_eq!(out, vec![100; 20]);
        out.clear();
        assert!(!r.pull(TARGET, 0, &mut out) && r.is_primed(), "late: the caller may wait");
        r.flush(TARGET, &mut out);
        assert_eq!((out.len(), out[0], *out.last().unwrap()), (TARGET * CHANNELS, 100, 0));
        assert!(!r.is_primed() && r.is_active());
        assert_eq!(r.inner.lock().unwrap().stats.dropouts, 0, "the phone may have just stopped");
        r.push(&[5, 5]);
        assert_eq!(r.inner.lock().unwrap().stats.dropouts, 1);
        out.clear();
        assert!(!r.pull(1, 0, &mut out), "re-buffering");
    }

    #[test]
    fn cuts_on_overflow() {
        let r = BtRing::default();
        r.push(&vec![100; (HIGH + 100) * CHANNELS]);
        assert_eq!(ring_len(&r), TARGET);
    }

    #[test]
    fn skips_silence_when_late() {
        let r = BtRing::default();
        r.push(&vec![0; frames(400) * CHANNELS]);
        let mut out = Vec::new();
        assert!(r.pull(N, 0, &mut out));
        assert!(ring_len(&r) <= TARGET + SKIP_SILENCE + N);
    }

    /// Ten minutes from a phone whose clock is `ppm` off, in uneven bursts:
    /// no drop-out, no cut, steady latency and an undistorted tone.
    fn drift(ppm: f64) {
        let r = BtRing::default();
        let rate = 1.0 + ppm / 1e6;
        let (mut sent, mut out, mut prev) = (0usize, Vec::new(), None);
        let tone = |i: usize| ((i as f64 * 0.1).sin() * 20000.0) as i16;
        let mut started = false;
        for block in 0..(600 * RATE as usize / N) {
            // Every third block the packets are held back, then come at once.
            let due = if block % 3 == 2 { sent } else { ((block + 1) as f64 * N as f64 * rate) as usize };
            let pcm: Vec<i16> = (sent..due).flat_map(|i| [tone(i), -tone(i)]).collect();
            sent = due;
            r.push(&pcm);
            out.clear();
            if !r.pull(N, 2048, &mut out) {
                assert!(!started, "drop-out at block {block}");
                continue;
            }
            started = true;
            assert_eq!(out.len(), N * CHANNELS);
            for f in out.as_chunks::<2>().0 {
                assert!((f[0] + f[1]).abs() <= 1);
                // The steepest slope of this tone is 2000 per frame.
                assert!(prev.is_none_or(|p: i16| (f[0] as i32 - p as i32).abs() < 2030), "click at block {block}");
                prev = Some(f[0]);
            }
            if block > 2000 {
                let total = ring_len(&r) + N + 2048;
                assert!(total.abs_diff(TARGET) < frames(40), "block {block}: {total}");
            }
        }
        assert_eq!(r.inner.lock().unwrap().stats.overflows, 0);
    }

    #[test]
    fn follows_the_phones_clock() {
        drift(0.0);
        drift(300.0);
        drift(-300.0);
    }
}
