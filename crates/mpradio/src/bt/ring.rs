//! Jitter buffer between the Bluetooth receive thread and the engine.
//!
//! The phone's clock and the Pi's clock drift apart by a few ppm: the buffer
//! absorbs it, trimming when it grows too long and re-buffering on underrun.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::audio::{CHANNELS, RATE};

const fn samples(ms: usize) -> usize {
    RATE as usize * CHANNELS * ms / 1000
}

/// Latency we aim for, and the limit after which we drop back to it.
const TARGET: usize = samples(200);
const HIGH: usize = samples(500);
/// No packets for this long = the phone stopped streaming.
const ACTIVE_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Debug, Default)]
struct Inner {
    buf: VecDeque<i16>,
    last_push: Option<Instant>,
    primed: bool,
}

#[derive(Debug, Default)]
pub struct BtRing {
    inner: Mutex<Inner>,
}

impl BtRing {
    pub fn push(&self, pcm: &[i16]) {
        let mut g = self.inner.lock().unwrap();
        g.buf.extend(pcm);
        if g.buf.len() > HIGH {
            let excess = g.buf.len() - TARGET;
            g.buf.drain(..excess - excess % CHANNELS);
            log::debug!("bt: buffer overflow, dropped {} frames", excess / CHANNELS);
        }
        g.last_push = Some(Instant::now());
    }

    pub fn is_active(&self) -> bool {
        self.inner.lock().unwrap().last_push.is_some_and(|t| t.elapsed() < ACTIVE_TIMEOUT)
    }

    /// Append exactly `frames` stereo frames to `out`, padding with silence.
    pub fn pull(&self, frames: usize, out: &mut Vec<i16>) {
        let want = frames * CHANNELS;
        let mut g = self.inner.lock().unwrap();
        if !g.primed && g.buf.len() >= TARGET {
            g.primed = true;
        }
        let n = if g.primed { want.min(g.buf.len()) } else { 0 };
        out.extend(g.buf.drain(..n));
        if n < want {
            if g.primed {
                log::debug!("bt: underrun, re-buffering");
            }
            g.primed = false;
            out.resize(out.len() + want - n, 0);
        }
    }

    pub fn clear(&self) {
        let mut g = self.inner.lock().unwrap();
        g.buf.clear();
        g.primed = false;
        g.last_push = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_then_plays_then_rebuffers() {
        let r = BtRing::default();
        let mut out = Vec::new();
        r.push(&vec![1; TARGET / 2]);
        r.pull(10, &mut out);
        assert_eq!(out, vec![0; 20], "not primed yet: silence");
        r.push(&vec![1; TARGET / 2]);
        out.clear();
        r.pull(10, &mut out);
        assert_eq!(out, vec![1; 20]);
        assert!(r.is_active());
        out.clear();
        r.pull(TARGET, &mut out); // drains everything and underruns
        assert_eq!(*out.last().unwrap(), 0);
        out.clear();
        r.push(&[5, 5]);
        r.pull(1, &mut out);
        assert_eq!(out, vec![0, 0], "re-buffering after underrun");
    }

    #[test]
    fn trims_on_overflow() {
        let r = BtRing::default();
        r.push(&vec![1; HIGH + 100]);
        assert_eq!(r.inner.lock().unwrap().buf.len(), TARGET);
    }
}
