//! Streaming WAV writer (also the format PiFmAdv reads on stdin).

use std::fs::File;
use std::io::{self, BufWriter, Write};

use crate::audio::{CHANNELS, RATE};

/// 44-byte RIFF/WAVE header for an endless s16 stream. Sizes are set to the
/// maximum, which libsndfile and ffmpeg accept on pipes ("length unknown").
pub fn stream_header(rate: u32, channels: u16) -> [u8; 44] {
    let mut h = [0u8; 44];
    let block_align = channels * 2;
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&channels.to_le_bytes());
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&(rate * block_align as u32).to_le_bytes());
    h[32..34].copy_from_slice(&block_align.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&(0xFFFF_FFFFu32 - 36).to_le_bytes());
    h
}

/// Append s16 samples as little-endian bytes.
pub fn pcm_bytes(pcm: &[i16], buf: &mut Vec<u8>) {
    buf.clear();
    buf.reserve(pcm.len() * 2);
    for s in pcm {
        buf.extend_from_slice(&s.to_le_bytes());
    }
}

pub struct WavOutput {
    out: Box<dyn Write + Send>,
    bytes: Vec<u8>,
}

impl WavOutput {
    pub fn open(path: &str) -> io::Result<Self> {
        let mut out: Box<dyn Write + Send> =
            if path == "-" { Box::new(io::stdout()) } else { Box::new(BufWriter::new(File::create(path)?)) };
        out.write_all(&stream_header(RATE, CHANNELS as u16))?;
        Ok(WavOutput { out, bytes: Vec::new() })
    }
}

impl super::Output for WavOutput {
    fn write(&mut self, pcm: &[i16]) -> io::Result<()> {
        pcm_bytes(pcm, &mut self.bytes);
        self.out.write_all(&self.bytes)
    }
    fn set_ps(&mut self, ps: &str) {
        log::info!("RDS PS: {ps:?}");
    }
    fn set_rt(&mut self, rt: &str) {
        log::info!("RDS RT: {rt:?}");
    }
}

impl Drop for WavOutput {
    fn drop(&mut self) {
        let _ = self.out.flush();
    }
}
