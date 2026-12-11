//! Broadcast-style loudness processing: a slow AGC followed by a look-ahead
//! peak limiter that knows about the transmitter's pre-emphasis.
//!
//! Why the pre-emphasis matters: PiFmAdv boosts the treble (50 µs) *after*
//! receiving our samples, and does not limit the result. A full-scale 1 kHz
//! tone only reaches ~40% of the deviation, while loud cymbals or sibilants
//! go far beyond 100%: receivers distort or briefly mute. So the limiter
//! looks at the signal as the transmitter will see it (pre-emphasised) and
//! keeps that under the deviation ceiling, while the plain samples are kept
//! within full scale.
//!
//! Everything runs on interleaved stereo f32 in [-1, 1], at a few multiply-adds
//! per sample: cheap enough for the Pi 1.

use crate::config::Config;

/// PiFmAdv's multiplex, in its own units: 10 is the full deviation (`--dev`).
/// The 19 kHz pilot has amplitude 1, RDS peaks at ~0.6; audio gets the rest.
const MPX_FULL: f32 = 10.0;
const MPX_PILOT: f32 = 1.0;
const MPX_RDS: f32 = 0.6;
/// Head-room for the transmitter's 15 kHz low-pass and resampler overshoot.
const SAFETY: f32 = 0.95;
/// Never let the samples themselves reach full scale (i16 clipping).
const SAMPLE_CEILING: f32 = 0.98;

/// Limiter look-ahead: ~1.5 ms. Long enough for a smooth gain attack on
/// treble transients, short enough not to be heard as latency.
const LOOKAHEAD: usize = 64;
/// Limiter release time constant.
const RELEASE_SECS: f32 = 0.08;

/// AGC works on blocks of this many frames (gain interpolated in between).
const AGC_BLOCK: usize = 64;
/// AGC level detector time constant.
const AGC_DETECT_SECS: f32 = 0.4;
/// AGC gain moves down this fast (dB per second) when the music gets louder...
const AGC_ATTACK_DB_S: f32 = 6.0;
/// ...and up this fast when it gets quieter: slow, so it doesn't pump.
const AGC_RELEASE_DB_S: f32 = 1.5;
/// Below this level (dBFS) the input is a pause or a fade: freeze the gain
/// instead of boosting the noise floor.
const AGC_GATE_DB: f32 = -45.0;
/// The AGC may also turn loud masters down, but only a little: the limiter
/// takes care of their peaks, and turning them down just makes them quieter.
const AGC_MAX_CUT_DB: f32 = 3.0;

/// What the processor needs to know about the transmitter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TxModel {
    /// PiFmAdv `--mpx` (default 20): audio is scaled by (mpx - 2) / 2.
    pub mpx: f32,
    /// Pre-emphasis corner in Hz (PiFmAdv `--preemph`, default 3185 = 50 µs).
    pub preemph_hz: f32,
}

impl Default for TxModel {
    fn default() -> Self {
        TxModel { mpx: 20.0, preemph_hz: 3185.0 }
    }
}

impl TxModel {
    /// Read `--mpx` / `-m` and `--preemph` / `-P` from the transmitter's extra arguments.
    pub fn from_args(args: &[String]) -> Self {
        let mut m = TxModel::default();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let (key, inline) = match a.split_once('=') {
                Some((k, v)) => (k, Some(v.to_string())),
                None => (a.as_str(), None),
            };
            let value = |it: &mut std::slice::Iter<String>| inline.clone().or_else(|| it.next().cloned());
            match key {
                "--mpx" | "-m" => {
                    if let Some(v) = value(&mut it).and_then(|v| v.parse::<f32>().ok())
                        && v > 2.0
                    {
                        m.mpx = v;
                    }
                }
                "--preemph" | "-P" => match value(&mut it).as_deref() {
                    Some("us") => m.preemph_hz = 2120.0,
                    Some("eu") => m.preemph_hz = 3185.0,
                    Some(v) => {
                        if let Ok(hz) = v.parse::<f32>()
                            && hz > 0.0
                        {
                            m.preemph_hz = hz;
                        }
                    }
                    None => {}
                },
                _ => {}
            }
        }
        m
    }

    /// PiFmAdv's first-order pre-emphasis `y = x - c * x[n-1]`, as it computes `c`.
    pub fn preemph_coefficient(&self, rate: u32) -> f32 {
        let p = (std::f64::consts::PI * self.preemph_hz as f64 / rate as f64).tan();
        ((1.0 + (1.0 - p) / (1.0 + p)) / 2.0) as f32
    }

    /// Highest pre-emphasised sample (per channel) that keeps the total
    /// deviation within `--dev`. In stereo the multiplex peaks at
    /// `(mpx-2)/2 * (|L+R| + |L-R|) = (mpx-2) * max(|L|, |R|)`.
    pub fn ceiling(&self) -> f32 {
        SAFETY * (MPX_FULL - MPX_PILOT - MPX_RDS) / (self.mpx - 2.0)
    }
}

/// Settings, from the `[PROCESSING]` section.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    pub limiter: bool,
    pub agc: bool,
    /// AGC target, dBFS RMS.
    pub agc_target_db: f32,
    pub agc_max_boost_db: f32,
    pub tx: TxModel,
}

impl Settings {
    pub fn from_config(cfg: &Config) -> Self {
        Settings {
            limiter: cfg.limiter,
            agc: cfg.agc,
            agc_target_db: cfg.agc_target_db,
            agc_max_boost_db: cfg.agc_max_boost_db.max(0.0),
            tx: TxModel::from_args(&cfg.fm_extra_args),
        }
    }

    pub fn enabled(&self) -> bool {
        self.limiter || self.agc
    }
}

/// Slow automatic gain control towards a target RMS level.
#[derive(Debug, Clone)]
struct Agc {
    target_db: f32,
    max_boost_db: f32,
    /// Smoothed mean square.
    power: f32,
    power_coef: f32,
    gain_db: f32,
    attack_db: f32,
    release_db: f32,
    /// Linear gain at the end of the last block, and the one being ramped to.
    gain: f32,
    /// Frames of the current block seen so far, and their summed power.
    n: usize,
    acc: f32,
    step: f32,
}

impl Agc {
    fn new(rate: u32, target_db: f32, max_boost_db: f32) -> Self {
        let block_secs = AGC_BLOCK as f32 / rate as f32;
        Agc {
            target_db,
            max_boost_db,
            power: 0.0,
            power_coef: 1.0 - (-block_secs / AGC_DETECT_SECS).exp(),
            gain_db: 0.0,
            attack_db: AGC_ATTACK_DB_S * block_secs,
            release_db: AGC_RELEASE_DB_S * block_secs,
            gain: 1.0,
            n: 0,
            acc: 0.0,
            step: 0.0,
        }
    }

    /// Apply the gain to one frame and update the detector.
    #[inline]
    fn run(&mut self, l: f32, r: f32) -> (f32, f32) {
        self.acc += 0.5 * (l * l + r * r);
        self.n += 1;
        let g = self.gain;
        self.gain += self.step;
        if self.n == AGC_BLOCK {
            self.block_end();
        }
        (l * g, r * g)
    }

    fn block_end(&mut self) {
        let ms = self.acc / AGC_BLOCK as f32;
        self.acc = 0.0;
        self.n = 0;
        self.power += (ms - self.power) * self.power_coef;
        let level_db = 10.0 * self.power.max(1e-12).log10();
        if level_db > AGC_GATE_DB {
            let want = (self.target_db - level_db).clamp(-AGC_MAX_CUT_DB, self.max_boost_db);
            let d = want - self.gain_db;
            self.gain_db += d.clamp(-self.attack_db, self.release_db);
        }
        let next = 10f32.powf(self.gain_db / 20.0);
        // Ramp linearly over the next block: no zipper noise.
        self.step = (next - self.gain) / AGC_BLOCK as f32;
    }
}

/// Look-ahead limiter on the pre-emphasised signal, stereo-linked.
///
/// For each input frame `r` is the gain it needs. The applied gain is the
/// average over `LOOKAHEAD` frames of a sliding minimum over `LOOKAHEAD`
/// frames of `r`: every value averaged is ≤ the `r` of the frame being output,
/// so the gain is already down when a peak leaves the delay line, and it moves
/// smoothly (a linear ramp, no clicks). It then rises again with `RELEASE_SECS`.
///
/// Fixed-size rings and no division in the common case: this runs 44100 times
/// a second on a 700 MHz ARM11.
#[derive(Debug, Clone)]
struct Limiter {
    /// 1 / ceiling of the pre-emphasised signal, 1 / ceiling of the samples.
    inv_ceiling: f32,
    inv_sample_ceiling: f32,
    ceiling: f32,
    pe: f32,
    /// Previous input frame (for the pre-emphasis estimate).
    prev: (f32, f32),
    /// Delay line of input frames; also indexes the other rings.
    delay: [(f32, f32); LOOKAHEAD],
    pos: usize,
    /// Sliding minimum as a monotonic queue: frame index and needed gain,
    /// gains increasing from `head` to `tail` (exclusive), indices mod LOOKAHEAD.
    min_t: [u32; LOOKAHEAD],
    min_g: [f32; LOOKAHEAD],
    head: usize,
    len: usize,
    t: u32,
    /// Window of sliding minima for the moving average, and their sum.
    avg_win: [f32; LOOKAHEAD],
    avg_sum: f32,
    gain: f32,
    release: f32,
    /// Output pre-emphasis state, for the final safety clamp.
    out_prev: (f32, f32),
    /// Frames in a row that needed no gain reduction.
    quiet: u32,
}

const _: () = assert!(LOOKAHEAD.is_power_of_two());
const MASK: usize = LOOKAHEAD - 1;

impl Limiter {
    fn new(rate: u32, tx: TxModel) -> Self {
        let ceiling = tx.ceiling();
        Limiter {
            inv_ceiling: 1.0 / ceiling,
            inv_sample_ceiling: 1.0 / SAMPLE_CEILING,
            ceiling,
            pe: tx.preemph_coefficient(rate),
            prev: (0.0, 0.0),
            delay: [(0.0, 0.0); LOOKAHEAD],
            pos: 0,
            min_t: [0; LOOKAHEAD],
            min_g: [1.0; LOOKAHEAD],
            head: 0,
            len: 0,
            t: 0,
            avg_win: [1.0; LOOKAHEAD],
            avg_sum: LOOKAHEAD as f32,
            gain: 1.0,
            release: 1.0 - (-1.0 / (RELEASE_SECS * rate as f32)).exp(),
            out_prev: (0.0, 0.0),
            quiet: 0,
        }
    }

    #[inline]
    fn run(&mut self, l: f32, r: f32) -> (f32, f32) {
        let pl = l - self.pe * self.prev.0;
        let pr = r - self.pe * self.prev.1;
        self.prev = (l, r);

        // Fast path, most of the time: the limiter is at rest (gain 1, nothing
        // over the ceiling in the whole window) and this frame is fine too.
        // Floating-point compares are slow on the ARM11 (each one stalls on
        // moving the flags out of the VFP): do only these four.
        if self.quiet >= 2 * LOOKAHEAD as u32
            && pl.abs() <= self.ceiling
            && pr.abs() <= self.ceiling
            && l.abs() <= SAMPLE_CEILING
            && r.abs() <= SAMPLE_CEILING
        {
            let i = self.pos;
            let out = self.delay[(i + 1) & MASK];
            self.delay[i] = (l, r);
            self.pos = (i + 1) & MASK;
            self.out_prev = out;
            return out;
        }
        self.slow(l, r, pl, pr)
    }

    fn slow(&mut self, l: f32, r: f32, pl: f32, pr: f32) -> (f32, f32) {
        // Gain this frame needs: pre-emphasised peak under the deviation
        // ceiling, plain samples under full scale.
        let over = (pl.abs().max(pr.abs()) * self.inv_ceiling).max(l.abs().max(r.abs()) * self.inv_sample_ceiling);
        let need = if over > 1.0 { 1.0 / over } else { 1.0 };

        // Sliding minimum over the last LOOKAHEAD frames.
        let t = self.t;
        self.t = self.t.wrapping_add(1);
        while self.len > 0 && self.min_g[(self.head + self.len - 1) & MASK] >= need {
            self.len -= 1;
        }
        let tail = (self.head + self.len) & MASK;
        self.min_t[tail] = t;
        self.min_g[tail] = need;
        self.len += 1;
        if t.wrapping_sub(self.min_t[self.head]) >= LOOKAHEAD as u32 {
            self.head = (self.head + 1) & MASK;
            self.len -= 1;
        }
        let m = self.min_g[self.head];

        // Moving average of the minima. Gains only change during limiting,
        // so the running sum is recomputed then, keeping f32 drift away.
        let i = self.pos;
        let old = self.avg_win[i];
        self.avg_win[i] = m;
        if old == m {
            // Nothing changed (the usual case: 1.0 in, 1.0 out).
        } else if m == 1.0 && self.avg_sum + 1.0 - old >= LOOKAHEAD as f32 - 1e-3 {
            self.avg_sum = LOOKAHEAD as f32;
        } else {
            self.avg_sum += m - old;
        }
        let avg = self.avg_sum * (1.0 / LOOKAHEAD as f32);

        // Down at once, back up slowly (still never above `avg`).
        self.gain = if avg < self.gain { avg } else { self.gain + (avg - self.gain) * self.release };
        if need == 1.0 && self.gain > 0.9999 && avg == 1.0 {
            // Released (-0.001 dB): count towards the fast path. Once there,
            // every value in the window is 1: make the state exact.
            self.gain = 1.0;
            self.quiet += 1;
            if self.quiet >= 2 * LOOKAHEAD as u32 {
                self.avg_sum = LOOKAHEAD as f32;
                self.len = 0;
            }
        } else {
            self.quiet = 0;
        }

        // Delay line: LOOKAHEAD - 1 frames.
        let (dl, dr) = self.delay[(i + 1) & MASK];
        self.delay[i] = (l, r);
        self.pos = (i + 1) & MASK;
        let (yl, yr) = (dl * self.gain, dr * self.gain);
        (self.safety(yl, 0), self.safety(yr, 1))
    }

    /// The gain changes from sample to sample, so the pre-emphasis of the
    /// output is not exactly `gain * pre-emphasis of the input`: clamp the
    /// rare leftover in the pre-emphasised domain, then go back.
    #[inline]
    fn safety(&mut self, y: f32, c: usize) -> f32 {
        let prev = if c == 0 { &mut self.out_prev.0 } else { &mut self.out_prev.1 };
        let p = y - self.pe * *prev;
        let y = if p.abs() > self.ceiling { p.clamp(-self.ceiling, self.ceiling) + self.pe * *prev } else { y };
        let y = y.clamp(-SAMPLE_CEILING, SAMPLE_CEILING);
        *prev = y;
        y
    }
}

/// AGC then limiter, on interleaved stereo.
#[derive(Debug, Clone)]
pub struct Processor {
    agc: Option<Agc>,
    limiter: Option<Limiter>,
}

impl Processor {
    pub fn new(rate: u32, s: &Settings) -> Option<Self> {
        s.enabled().then(|| Processor {
            agc: s.agc.then(|| Agc::new(rate, s.agc_target_db, s.agc_max_boost_db)),
            limiter: s.limiter.then(|| Limiter::new(rate, s.tx)),
        })
    }

    /// Process interleaved stereo in place. The limiter delays the audio by
    /// `LOOKAHEAD - 1` frames.
    pub fn process(&mut self, buf: &mut [f32]) {
        for frame in buf.as_chunks_mut::<2>().0 {
            let (mut l, mut r) = (frame[0], frame[1]);
            if let Some(a) = &mut self.agc {
                (l, r) = a.run(l, r);
            }
            if let Some(lim) = &mut self.limiter {
                (l, r) = lim.run(l, r);
            }
            frame[0] = l;
            frame[1] = r;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 44100;

    fn tone(freq: f32, amp: f32, secs: f32) -> Vec<f32> {
        let n = (RATE as f32 * secs) as usize;
        (0..n)
            .flat_map(|i| {
                let v = amp * (2.0 * std::f32::consts::PI * freq * i as f32 / RATE as f32).sin();
                [v, v]
            })
            .collect()
    }

    fn settings(limiter: bool, agc: bool) -> Settings {
        Settings { limiter, agc, agc_target_db: -16.0, agc_max_boost_db: 12.0, tx: TxModel::default() }
    }

    /// Largest pre-emphasised sample, as PiFmAdv computes it.
    fn pe_peak(buf: &[f32], tx: TxModel) -> f32 {
        let c = tx.preemph_coefficient(RATE);
        let mut prev = [0.0f32; 2];
        let mut peak = 0.0f32;
        for f in buf.as_chunks::<2>().0 {
            for ch in 0..2 {
                peak = peak.max((f[ch] - c * prev[ch]).abs());
                prev[ch] = f[ch];
            }
        }
        peak
    }

    #[test]
    fn tx_model_matches_pifmadv() {
        let tx = TxModel::default();
        assert!((tx.preemph_coefficient(RATE) - 0.8124).abs() < 1e-3);
        assert!((tx.ceiling() - 0.443).abs() < 1e-3);
        let args: Vec<String> = "--dev 75000 --mpx 40 -P us".split(' ').map(String::from).collect();
        assert_eq!(TxModel::from_args(&args), TxModel { mpx: 40.0, preemph_hz: 2120.0 });
        assert_eq!(TxModel::from_args(&["--mpx=30".into()]).mpx, 30.0);
    }

    #[test]
    fn limiter_keeps_treble_under_the_deviation_ceiling() {
        let s = settings(true, false);
        let mut p = Processor::new(RATE, &s).unwrap();
        // Full-scale 10 kHz: pre-emphasised it would be ~4x over the ceiling.
        let mut buf = tone(10000.0, 0.95, 1.0);
        assert!(pe_peak(&buf, s.tx) > 2.0 * s.tx.ceiling());
        p.process(&mut buf);
        let peak = pe_peak(&buf, s.tx);
        assert!(peak <= s.tx.ceiling() * 1.001, "{peak}");
        assert!(buf.iter().all(|x| x.abs() <= SAMPLE_CEILING));
    }

    #[test]
    fn limiter_leaves_quiet_audio_alone() {
        let s = settings(true, false);
        let mut p = Processor::new(RATE, &s).unwrap();
        let input = tone(1000.0, 0.3, 0.5);
        let mut buf = input.clone();
        p.process(&mut buf);
        // Same signal, delayed by the look-ahead.
        let d = (LOOKAHEAD - 1) * 2;
        for (a, b) in input.iter().zip(&buf[d..]) {
            assert!((a - b).abs() < 1e-6);
        }
    }

    #[test]
    fn limiter_handles_a_sudden_transient() {
        let s = settings(true, false);
        let mut p = Processor::new(RATE, &s).unwrap();
        let mut buf = tone(1000.0, 0.1, 0.2);
        buf.extend(tone(8000.0, 0.98, 0.2));
        buf.extend(tone(1000.0, 0.1, 0.5));
        p.process(&mut buf);
        assert!(pe_peak(&buf, s.tx) <= s.tx.ceiling() * 1.001);
        // Released again by the end.
        let tail = &buf[buf.len() - 2000..];
        let peak = tail.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        assert!((peak - 0.1).abs() < 0.005, "{peak}");
    }

    #[test]
    fn agc_brings_quiet_music_up_and_ignores_silence() {
        let s = settings(false, true);
        let mut p = Processor::new(RATE, &s).unwrap();
        // -30 dBFS RMS tone: wants +14 dB, capped at +12.
        let amp = 10f32.powf(-30.0 / 20.0) * std::f32::consts::SQRT_2;
        let mut buf = tone(1000.0, amp, 15.0);
        p.process(&mut buf);
        let tail = &buf[buf.len() - 4410..];
        let peak = tail.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        let gain_db = 20.0 * (peak / amp).log10();
        assert!((gain_db - 12.0).abs() < 0.3, "{gain_db}");

        // Silence afterwards: the gain stays where it was, no runaway.
        let mut silence = vec![0.0f32; 44100 * 2];
        p.process(&mut silence);
        assert!(silence.iter().all(|&x| x == 0.0));
    }
}
