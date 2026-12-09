//! Push button on a GPIO (to ground, internal pull-up), as in mpradio-py:
//! click = next, double click = pause/resume, hold 1 s = power off.
//!
//! The default is BCM 3 (header pin 5): shorting it to ground also wakes a
//! halted Pi, so the same button powers the radio back on.

use std::sync::mpsc::Sender;
use std::time::Duration;

use gpiocdev::line::{Bias, Value};

use crate::engine::{Command, Event};

const TICK: Duration = Duration::from_millis(50);
/// Held this many ticks = long press (1 s).
const LONG_TICKS: u32 = 20;
/// Released this many ticks after the last click = gesture complete (400 ms).
const GAP_TICKS: u32 = 8;
/// The button must be seen released this long before it is trusted (1 s):
/// a wrong pin that reads "pressed" must never power the radio off at boot.
const ARM_TICKS: u32 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gesture {
    Click,
    DoubleClick,
    LongPress,
}

/// Turns 50 ms samples of the button state into gestures.
#[derive(Debug, Default)]
pub struct Detector {
    armed: bool,
    down: u32,
    up: u32,
    clicks: u32,
    long_fired: bool,
}

impl Detector {
    pub fn sample(&mut self, pressed: bool) -> Option<Gesture> {
        if !self.armed {
            self.up = if pressed { 0 } else { self.up + 1 };
            if self.up >= ARM_TICKS {
                self.armed = true;
                self.up = 0;
                log::debug!("button armed");
            }
            return None;
        }
        if pressed {
            self.down += 1;
            self.up = 0;
            if self.down == LONG_TICKS && !self.long_fired {
                self.long_fired = true;
                self.clicks = 0;
                return Some(Gesture::LongPress);
            }
            return None;
        }
        if self.down > 0 {
            if !self.long_fired {
                self.clicks += 1;
            }
            self.down = 0;
            self.long_fired = false;
        }
        self.up = self.up.saturating_add(1);
        if self.clicks > 0 && self.up >= GAP_TICKS {
            let g = if self.clicks >= 2 { Gesture::DoubleClick } else { Gesture::Click };
            self.clicks = 0;
            return Some(g);
        }
        None
    }
}

/// Start polling the button. `gpio < 0` disables it.
pub fn spawn(chip: &str, gpio: i32, tx: Sender<Event>) {
    if gpio < 0 {
        return;
    }
    let req = gpiocdev::Request::builder()
        .on_chip(chip)
        .with_consumer("mpradio-button")
        .with_line(gpio as u32)
        .as_input()
        .as_active_low()
        .with_bias(Bias::PullUp)
        .request();
    let req = match req {
        Ok(r) => r,
        Err(e) => {
            log::warn!("button on GPIO {gpio} ({chip}) unavailable: {e}");
            return;
        }
    };
    log::info!("button on GPIO {gpio}: click = next, double click = pause/resume, hold 1 s = power off");
    let line = gpio as u32;
    let spawned = std::thread::Builder::new().name("button".into()).spawn(move || {
        let mut det = Detector::default();
        loop {
            std::thread::sleep(TICK);
            let pressed = match req.value(line) {
                Ok(v) => v == Value::Active,
                Err(e) => {
                    log::warn!("button: {e}");
                    return;
                }
            };
            let cmd = match det.sample(pressed) {
                Some(Gesture::Click) => Command::Next,
                Some(Gesture::DoubleClick) => Command::TogglePause,
                Some(Gesture::LongPress) => Command::Poweroff,
                None => continue,
            };
            log::info!("button: {cmd:?}");
            if tx.send(Event::Command(cmd)).is_err() {
                return;
            }
        }
    });
    if let Err(e) = spawned {
        log::warn!("button thread: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed `(pressed, ticks)` runs, collect gestures.
    fn run(seq: &[(bool, u32)]) -> Vec<Gesture> {
        let mut d = Detector::default();
        for _ in 0..ARM_TICKS {
            assert_eq!(d.sample(false), None);
        }
        let mut out = Vec::new();
        for &(p, n) in seq {
            for _ in 0..n {
                out.extend(d.sample(p));
            }
        }
        out
    }

    #[test]
    fn single_click() {
        assert_eq!(run(&[(false, 5), (true, 2), (false, 20)]), vec![Gesture::Click]);
    }

    #[test]
    fn double_click() {
        assert_eq!(run(&[(true, 2), (false, 3), (true, 2), (false, 20)]), vec![Gesture::DoubleClick]);
    }

    #[test]
    fn two_separate_clicks() {
        assert_eq!(run(&[(true, 2), (false, 10), (true, 2), (false, 10)]), vec![Gesture::Click, Gesture::Click]);
    }

    #[test]
    fn long_press_fires_once_and_no_click_on_release() {
        assert_eq!(run(&[(true, 60), (false, 20)]), vec![Gesture::LongPress]);
    }

    #[test]
    fn stuck_pressed_line_never_fires() {
        let mut d = Detector::default();
        for _ in 0..10_000 {
            assert_eq!(d.sample(true), None);
        }
        // Once released for a second it starts working.
        for _ in 0..ARM_TICKS {
            assert_eq!(d.sample(false), None);
        }
        let mut got = Vec::new();
        for p in [true, true, false, false, false, false, false, false, false, false] {
            got.extend(d.sample(p));
        }
        assert_eq!(got, vec![Gesture::Click]);
    }

    #[test]
    fn idle_does_nothing() {
        assert_eq!(run(&[(false, 1000)]), vec![]);
    }
}
