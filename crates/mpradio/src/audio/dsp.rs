//! Gain, treble shelf, loudness processing and conversion to 16-bit PCM.

use super::processor::{Processor, Settings};

/// RBJ "audio EQ cookbook" biquad, transposed direct form II, per channel.
#[derive(Debug, Clone)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z: [[f32; 2]; 2],
}

impl Biquad {
    /// High shelf at `freq` Hz with `gain_db`, shelf slope 0.5 (like sox `treble`).
    fn high_shelf(rate: f32, freq: f32, gain_db: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let w0 = 2.0 * std::f32::consts::PI * freq / rate;
        let (sin, cos) = w0.sin_cos();
        let slope = 0.5;
        let alpha = sin / 2.0 * ((a + 1.0 / a) * (1.0 / slope - 1.0) + 2.0).sqrt();
        let sq = 2.0 * a.sqrt() * alpha;
        let b0 = a * ((a + 1.0) + (a - 1.0) * cos + sq);
        let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos);
        let b2 = a * ((a + 1.0) + (a - 1.0) * cos - sq);
        let a0 = (a + 1.0) - (a - 1.0) * cos + sq;
        let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos);
        let a2 = (a + 1.0) - (a - 1.0) * cos - sq;
        Biquad { b0: b0 / a0, b1: b1 / a0, b2: b2 / a0, a1: a1 / a0, a2: a2 / a0, z: [[0.0; 2]; 2] }
    }

    #[inline]
    fn run(&mut self, c: usize, x: f32) -> f32 {
        let z = &mut self.z[c];
        let y = self.b0 * x + z[0];
        z[0] = self.b1 * x - self.a1 * y + z[1];
        z[1] = self.b2 * x - self.a2 * y;
        y
    }
}

// Float to i16 with `as` saturates (and maps NaN to 0): no explicit clamp,
// which on the Pi 1 would cost two slow VFP compares per sample.

/// Per-source processing: gain, optional treble shelf, optional loudness
/// processing (AGC + limiter), output clipped to i16.
#[derive(Debug, Clone)]
pub struct Dsp {
    gain: f32,
    shelf: Option<Biquad>,
    processor: Option<Processor>,
    scratch: Vec<f32>,
}

impl Dsp {
    pub fn new(rate: u32, gain: f32, treble_db: f32, processing: &Settings) -> Self {
        let shelf = (treble_db.abs() > 0.01).then(|| Biquad::high_shelf(rate as f32, 3000.0, treble_db));
        Dsp { gain, shelf, processor: Processor::new(rate, processing), scratch: Vec::new() }
    }

    /// Plain gain and treble, without loudness processing.
    #[cfg(test)]
    pub fn simple(rate: u32, gain: f32, treble_db: f32) -> Self {
        let off = Settings { limiter: false, agc: false, ..Settings::from_config(&Default::default()) };
        Dsp::new(rate, gain, treble_db, &off)
    }

    /// Gain and shelf on interleaved stereo in [-1, 1], in place.
    fn pre(&mut self, buf: &mut [f32]) {
        let g = self.gain;
        match &mut self.shelf {
            None => buf.iter_mut().for_each(|x| *x *= g),
            Some(bq) => {
                for frame in buf.as_chunks_mut::<2>().0 {
                    for (c, x) in frame.iter_mut().enumerate() {
                        *x = bq.run(c, *x) * g;
                    }
                }
            }
        }
    }

    /// Process interleaved stereo f32 in [-1, 1] into `out` (appended).
    pub fn process(&mut self, input: &[f32], out: &mut Vec<i16>) {
        out.reserve(input.len());
        if self.processor.is_some() {
            let mut buf = std::mem::take(&mut self.scratch);
            buf.clear();
            buf.extend_from_slice(input);
            self.pre(&mut buf);
            if let Some(p) = &mut self.processor {
                p.process(&mut buf);
            }
            out.extend(buf.iter().map(|&x| (x * 32767.0) as i16));
            self.scratch = buf;
            return;
        }
        let g = self.gain * 32767.0;
        match &mut self.shelf {
            None => out.extend(input.iter().map(|&x| (x * g) as i16)),
            Some(bq) => {
                for frame in input.as_chunks::<2>().0 {
                    for (c, &x) in frame.iter().enumerate() {
                        out.push((bq.run(c, x) * g) as i16);
                    }
                }
            }
        }
    }

    /// Process already-16-bit samples (Bluetooth), in place.
    pub fn process_i16(&mut self, buf: &mut [i16]) {
        if self.processor.is_some() {
            let mut f = std::mem::take(&mut self.scratch);
            f.clear();
            f.extend(buf.iter().map(|&s| s as f32 / 32768.0));
            self.pre(&mut f);
            if let Some(p) = &mut self.processor {
                p.process(&mut f);
            }
            for (s, &x) in buf.iter_mut().zip(&f) {
                *s = (x * 32767.0) as i16;
            }
            self.scratch = f;
            return;
        }
        if self.gain == 1.0 && self.shelf.is_none() {
            return;
        }
        let g = self.gain;
        for frame in buf.as_chunks_mut::<2>().0 {
            for (c, s) in frame.iter_mut().enumerate() {
                let mut x = *s as f32;
                if let Some(bq) = &mut self.shelf {
                    x = bq.run(c, x);
                }
                *s = (x * g) as i16;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone_gain(freq: f32, treble: f32) -> f32 {
        let mut d = Dsp::simple(44100, 0.5, treble);
        let input: Vec<f32> = (0..44100)
            .flat_map(|i| {
                let v = (2.0 * std::f32::consts::PI * freq * i as f32 / 44100.0).sin();
                [v, v]
            })
            .collect();
        let mut out = Vec::new();
        d.process(&input, &mut out);
        let peak = out[20000..].iter().map(|s| s.unsigned_abs()).max().unwrap();
        peak as f32 / (0.5 * 32767.0)
    }

    #[test]
    fn gain_and_shelf() {
        assert!((tone_gain(1000.0, 0.0) - 1.0).abs() < 0.01);
        // -6 dB treble: highs at about half amplitude, bass untouched.
        assert!((tone_gain(100.0, -6.0) - 1.0).abs() < 0.03);
        let hi = tone_gain(12000.0, -6.0);
        assert!((hi - 0.5).abs() < 0.05, "{hi}");
    }

    #[test]
    fn clips_instead_of_wrapping() {
        let mut d = Dsp::simple(44100, 4.0, 0.0);
        let mut out = Vec::new();
        d.process(&[0.9, -0.9], &mut out);
        assert_eq!(out, vec![32767, -32768]);
    }
}
