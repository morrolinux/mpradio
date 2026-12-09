//! File decoding with symphonia: any supported container/codec to interleaved
//! stereo f32 at [`RATE`](super::RATE).

use std::fs::File;
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::{MetadataOptions, StandardTag, Tag};
use symphonia::core::units::Time;

use super::resample::Resampler;
use super::{RATE, TrackInfo};

pub struct FileDecoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    channels: usize,
    resampler: Resampler,
    info: TrackInfo,
    scratch: Vec<f32>,
    stereo: Vec<f32>,
}

impl std::fmt::Debug for FileDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileDecoder").field("info", &self.info).finish_non_exhaustive()
    }
}

fn apply_tags(info: &mut TrackInfo, tags: &[Tag]) {
    for tag in tags {
        let Some(std) = &tag.std else { continue };
        match std {
            StandardTag::TrackTitle(s) => info.title = Some(s.trim().to_string()),
            StandardTag::Artist(s) => info.artist = Some(s.trim().to_string()),
            StandardTag::AlbumArtist(s) if info.artist.is_none() => info.artist = Some(s.trim().to_string()),
            StandardTag::Album(s) => info.album = Some(s.trim().to_string()),
            StandardTag::Genre(s) => info.genre = Some(s.trim().to_string()),
            StandardTag::RecordingYear(y) | StandardTag::ReleaseYear(y) => info.year = Some(y.to_string()),
            StandardTag::RecordingDate(s) | StandardTag::ReleaseDate(s) if info.year.is_none() => {
                info.year = Some(s.chars().take(4).collect())
            }
            _ => {}
        }
    }
}

impl FileDecoder {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let mss = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let mut format = symphonia::default::get_probe()
            .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
            .with_context(|| format!("unrecognised format: {}", path.display()))?;

        let track =
            format.default_track(TrackType::Audio).ok_or_else(|| anyhow!("no audio track in {}", path.display()))?;
        let track_id = track.id;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or_else(|| anyhow!("no audio codec parameters"))?
            .clone();
        let duration_secs = match (track.time_base, track.duration) {
            (Some(tb), Some(d)) => tb.calc_duration(d).map(|t| t.as_secs_f64()),
            _ => None,
        };
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .context("unsupported codec")?;
        let rate = params.sample_rate.unwrap_or(RATE);
        let channels = params.channels.as_ref().map(|c| c.count()).unwrap_or(2).max(1);

        let mut info = TrackInfo { duration_secs, ..Default::default() };
        let mut meta = format.metadata();
        if let Some(rev) = meta.skip_to_latest() {
            apply_tags(&mut info, &rev.media.tags);
            for t in &rev.per_track {
                apply_tags(&mut info, &t.metadata.tags);
            }
        }
        if info.title.is_none() {
            info.title = path.file_stem().map(|s| s.to_string_lossy().into_owned());
        }

        Ok(FileDecoder {
            format,
            decoder,
            track_id,
            channels,
            resampler: Resampler::new(rate, RATE),
            info,
            scratch: Vec::new(),
            stereo: Vec::new(),
        })
    }

    pub fn info(&self) -> &TrackInfo {
        &self.info
    }

    /// Seek to `secs` from the start. Returns the position actually reached.
    pub fn seek(&mut self, secs: f64) -> Result<f64> {
        let time = Time::try_from_secs_f64(secs).ok_or_else(|| anyhow!("bad seek time {secs}"))?;
        let seeked =
            self.format.seek(SeekMode::Coarse, SeekTo::Time { time, track_id: Some(self.track_id) }).context("seek")?;
        self.decoder.reset();
        let tb = self.format.tracks().iter().find(|t| t.id == self.track_id).and_then(|t| t.time_base);
        Ok(tb.and_then(|tb| tb.calc_time(seeked.actual_ts)).map(|t| t.as_secs_f64()).unwrap_or(secs))
    }

    /// Decode the next packet, appending interleaved stereo f32 at 44.1 kHz to `out`.
    /// Returns `false` at the end of the track.
    pub fn next_block(&mut self, out: &mut Vec<f32>) -> Result<bool> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => return Ok(false),
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
                Err(e) => return Err(e.into()),
            };
            if packet.track_id != self.track_id {
                continue;
            }
            let buf = match self.decoder.decode(&packet) {
                Ok(b) => b,
                // A corrupt packet is skipped, like every player does.
                Err(SymError::DecodeError(e)) => {
                    log::debug!("decode error (skipped): {e}");
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            if buf.frames() == 0 {
                continue;
            }
            buf.copy_to_vec_interleaved(&mut self.scratch);
            self.stereo.clear();
            match self.channels {
                1 => self.stereo.extend(self.scratch.iter().flat_map(|&s| [s, s])),
                2 => self.stereo.extend_from_slice(&self.scratch),
                n => {
                    // Down-mix: keep front left/right.
                    for f in self.scratch.chunks_exact(n) {
                        self.stereo.extend_from_slice(&[f[0], f[1]]);
                    }
                }
            }
            self.resampler.process(&self.stereo, out);
            return Ok(true);
        }
    }
}
