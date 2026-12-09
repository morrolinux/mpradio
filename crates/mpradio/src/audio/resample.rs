//! Streaming cubic (Catmull-Rom) resampler for interleaved stereo.
//!
//! Used only when a source is not already at 44.1 kHz (48 kHz files or
//! Bluetooth streams). Cheap enough for the Pi 1; the transmitter low-passes
//! the audio at 15 kHz, so the mild aliasing of cubic interpolation is filtered.

#[derive(Debug, Clone)]
pub struct Resampler {
    /// Input frames advanced per output frame.
    step: f64,
    /// Position of the next output frame, relative to `hist[1]`.
    frac: f64,
    /// The last 4 input frames: hist[0] is the oldest.
    hist: [[f32; 2]; 4],
    /// Input frames to consume before producing output (pipeline fill).
    fill: usize,
}

impl Resampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        Resampler { step: in_rate as f64 / out_rate as f64, frac: 0.0, hist: [[0.0; 2]; 4], fill: 2 }
    }

    pub fn is_identity(&self) -> bool {
        self.step == 1.0
    }

    /// Resample interleaved stereo `input`, appending to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.is_identity() {
            out.extend_from_slice(input);
            return;
        }
        for frame in input.as_chunks::<2>().0 {
            self.hist.rotate_left(1);
            self.hist[3] = [frame[0], frame[1]];
            if self.fill > 0 {
                self.fill -= 1;
                continue;
            }
            // Produce every output frame that falls between hist[1] and hist[2].
            while self.frac < 1.0 {
                let t = self.frac as f32;
                for c in 0..2 {
                    let (p0, p1, p2, p3) = (self.hist[0][c], self.hist[1][c], self.hist[2][c], self.hist[3][c]);
                    let a = -0.5 * p0 + 1.5 * p1 - 1.5 * p2 + 0.5 * p3;
                    let b = p0 - 2.5 * p1 + 2.0 * p2 - 0.5 * p3;
                    let cc = -0.5 * p0 + 0.5 * p2;
                    out.push(((a * t + b) * t + cc) * t + p1);
                }
                self.frac += self.step;
            }
            self.frac -= 1.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_passes_through() {
        let mut r = Resampler::new(44100, 44100);
        let mut out = Vec::new();
        r.process(&[0.1, 0.2, 0.3, 0.4], &mut out);
        assert_eq!(out, vec![0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn ratio_and_sine_accuracy() {
        let mut r = Resampler::new(48000, 44100);
        let n = 48000;
        let input: Vec<f32> = (0..n)
            .flat_map(|i| {
                let v = (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 48000.0).sin() as f32;
                [v, -v]
            })
            .collect();
        let mut out = Vec::new();
        // Feed in odd-sized chunks to exercise the streaming state.
        for chunk in input.chunks(2 * 333) {
            r.process(chunk, &mut out);
        }
        let frames = out.len() / 2;
        assert!((frames as i64 - 44100).abs() <= 3, "{frames}");
        // Output frame k corresponds to input frame k*step (no added delay).
        let mut max_err = 0f64;
        for k in 100..frames - 100 {
            let t_in = k as f64 * 48000.0 / 44100.0;
            let expect = (2.0 * std::f64::consts::PI * 1000.0 * t_in / 48000.0).sin();
            max_err = max_err.max((out[2 * k] as f64 - expect).abs());
            assert_eq!(out[2 * k], -out[2 * k + 1]);
        }
        assert!(max_err < 2e-3, "max error {max_err}");
    }
}
