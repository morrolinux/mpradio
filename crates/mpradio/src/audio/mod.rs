//! Audio pipeline pieces. Internally everything is interleaved stereo at [`RATE`].

pub mod decode;
pub mod dsp;
pub mod processor;
pub mod resample;

/// Sample rate of the stream sent to the transmitter.
pub const RATE: u32 = 44100;
pub const CHANNELS: usize = 2;

/// File extensions the decoder handles.
pub const SUPPORTED_EXTENSIONS: &[&str] = &["mp3", "m4a", "mp4", "aac", "flac", "ogg", "oga", "wav", "alac"];

/// Metadata of the track being played, used for RDS.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrackInfo {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub year: Option<String>,
    pub genre: Option<String>,
    pub duration_secs: Option<f64>,
}
