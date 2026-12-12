//! Where the PCM stream goes: the FM transmitter, or a WAV stream for testing.

pub mod pifmadv;
pub mod wav;

use std::io;

/// Sink of interleaved stereo s16 at 44.1 kHz. `write` blocks at real-time
/// pace when the sink is a transmitter: that back-pressure paces the engine.
pub trait Output: Send {
    fn write(&mut self, pcm: &[i16]) -> io::Result<()>;
    /// RDS Programme Service name (8 characters).
    fn set_ps(&mut self, ps: &str);
    /// RDS RadioText (64 characters).
    fn set_rt(&mut self, rt: &str);
    /// Retune; may restart the transmitter.
    fn set_frequency(&mut self, _mhz: f32) -> io::Result<()> {
        Ok(())
    }
    /// Apply new transmitter settings (frequency, PI, PTY, ...); may restart it.
    fn reconfigure(&mut self, cfg: &crate::config::Config) -> io::Result<()> {
        self.set_frequency(cfg.frequency)
    }
    /// Frames written and not yet read by the transmitter, if it can be known.
    fn queued(&self) -> Option<usize> {
        None
    }
    /// PID of the transmitter process, if any (load statistics).
    fn child_pid(&self) -> Option<u32> {
        None
    }
    /// Called after `write` failed: try to bring the sink back.
    fn recover(&mut self) -> io::Result<()> {
        Err(io::Error::other("output cannot recover"))
    }
}

/// Parse an `--output` specification: `pifmadv`, `wav:-` (stdout) or `wav:PATH`.
pub fn open(spec: &str, cfg: &crate::config::Config, run_dir: &std::path::Path) -> anyhow::Result<Box<dyn Output>> {
    if spec == "pifmadv" {
        return Ok(Box::new(pifmadv::PiFmAdv::start(cfg, run_dir)?));
    }
    if let Some(path) = spec.strip_prefix("wav:") {
        return Ok(Box::new(wav::WavOutput::open(path)?));
    }
    anyhow::bail!("unknown output '{spec}' (use pifmadv, wav:- or wav:FILE)")
}
