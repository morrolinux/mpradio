//! Configuration: INI files compatible with the old `pirateradio.config`.
//!
//! Files are merged in order (later wins): built-in defaults, the file on the
//! USB stick, then `/data/mpradio/mpradio.conf` (written by remote control).
//! Unknown keys are ignored so old files keep working.

use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Carrier frequency in MHz.
    pub frequency: f32,
    pub bt_gain: f32,
    pub storage_gain: f32,
    /// High-shelf gain in dB (sox-like `treble`), 0 = off.
    pub treble_db: f32,
    pub persistent_playlist: bool,
    pub resume_playback: bool,
    pub shuffle: bool,
    /// Lower-case file extensions to play; empty = every supported format.
    pub file_formats: Vec<String>,
    /// Seconds between RDS text updates.
    pub rds_update_interval: u32,
    /// Characters the scrolling text advances per update.
    pub rds_chars_jump: usize,
    pub station_name: String,
    pub rds_pattern: String,
    /// Scroll the track title in the 8-character PS too (most car radios only show PS).
    pub rds_scroll_ps: bool,
    pub pty: u8,
    /// RDS PI code, 4 hex digits.
    pub pi: String,
    /// Extra command-line arguments for the FM transmitter.
    pub fm_extra_args: Vec<String>,
    /// Look-ahead limiter that keeps the transmitter within its deviation.
    pub limiter: bool,
    /// Slow automatic gain control towards `agc_target_db`.
    pub agc: bool,
    /// AGC target level, dBFS RMS.
    pub agc_target_db: f32,
    /// Most the AGC may boost quiet tracks, dB.
    pub agc_max_boost_db: f32,
    pub bt_name: String,
    pub bt_enabled: bool,
    /// BCM number of the push button (to ground); negative = no button.
    pub button_gpio: i32,
    pub button_chip: String,
    /// Look for new versions when the network is connected.
    pub update_check: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            frequency: 107.0,
            bt_gain: 1.0,
            storage_gain: 1.0,
            treble_db: 0.0,
            persistent_playlist: true,
            resume_playback: true,
            shuffle: true,
            file_formats: Vec::new(),
            rds_update_interval: 3,
            rds_chars_jump: 6,
            station_name: "MPRadio".into(),
            rds_pattern: "$ARTIST_NAME - $SONG_NAME".into(),
            rds_scroll_ps: true,
            pty: 10,
            pi: "1234".into(),
            fm_extra_args: Vec::new(),
            limiter: true,
            agc: false,
            agc_target_db: -14.0,
            agc_max_boost_db: 12.0,
            bt_name: "MPRadio".into(),
            bt_enabled: true,
            button_gpio: 3,
            button_chip: "/dev/gpiochip0".into(),
            update_check: true,
        }
    }
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

impl Config {
    /// Merge one INI document into this configuration.
    pub fn merge_ini(&mut self, text: &str) -> Vec<String> {
        let mut warnings = Vec::new();
        let mut section = String::new();
        for (lineno, raw) in text.lines().enumerate() {
            // Comments: whole-line '#' or ';', and inline ';' (as in the old config files).
            let line = raw.split(';').next().unwrap_or("").trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(s) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                section = s.trim().to_ascii_uppercase();
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                warnings.push(format!("line {}: expected key=value", lineno + 1));
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim().trim_matches('"');
            if let Err(e) = self.set(&section, &key, value) {
                warnings.push(format!("line {}: {key}: {e}", lineno + 1));
            }
        }
        warnings
    }

    /// Set one key. `section` is upper case, `key` lower case.
    pub fn set(&mut self, section: &str, key: &str, value: &str) -> Result<(), String> {
        let num = |v: &str| v.parse::<f32>().map_err(|_| format!("not a number: {v}"));
        let boolean = |v: &str| parse_bool(v).ok_or_else(|| format!("not a boolean: {v}"));
        match (section, key) {
            ("PIRATERADIO", "frequency") => {
                let f = num(value)?;
                if !(64.0..=108.0).contains(&f) {
                    return Err(format!("{f} MHz outside the FM band"));
                }
                self.frequency = f;
            }
            ("PIRATERADIO", "btgain") => self.bt_gain = num(value)?,
            ("PIRATERADIO", "storagegain") => self.storage_gain = num(value)?,
            ("PIRATERADIO", "treble") => self.treble_db = num(value)?,
            ("PIRATERADIO", "fmextraargs") => self.fm_extra_args = value.split_whitespace().map(String::from).collect(),
            ("PIRATERADIO", "output" | "implementation" | "btboost") => {} // legacy, ignored
            ("PROCESSING", "limiter") => self.limiter = boolean(value)?,
            ("PROCESSING", "agc") => self.agc = boolean(value)?,
            ("PROCESSING", "agctarget") => self.agc_target_db = num(value)?,
            ("PROCESSING", "agcmaxboost") => self.agc_max_boost_db = num(value)?,
            ("REMOTE", "buttongpio") => {
                self.button_gpio = value.parse().map_err(|_| format!("bad GPIO number {value}"))?
            }
            ("REMOTE", "buttonchip") => self.button_chip = value.to_string(),
            ("UPDATE", "checkupdates") => self.update_check = boolean(value)?,
            ("BLUETOOTH", "name") => self.bt_name = value.to_string(),
            ("BLUETOOTH", "enabled") => self.bt_enabled = boolean(value)?,
            ("PLAYLIST", "persistentplaylist") => self.persistent_playlist = boolean(value)?,
            ("PLAYLIST", "resumeplayback") => self.resume_playback = boolean(value)?,
            ("PLAYLIST", "shuffle") => self.shuffle = boolean(value)?,
            ("PLAYLIST", "fileformat") => {
                self.file_formats = value
                    .split([',', '/', ' '])
                    .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                    .filter(|s| !s.is_empty() && s != "all")
                    .collect();
            }
            ("RDS", "updateinterval") => {
                self.rds_update_interval = value.parse().map_err(|_| format!("bad interval {value}"))?
            }
            ("RDS", "charsjump") => {
                self.rds_chars_jump = value.parse::<usize>().map_err(|_| format!("bad number {value}"))?.max(1)
            }
            ("RDS", "stationname") => self.station_name = value.to_string(),
            ("RDS", "rdspattern") => self.rds_pattern = value.to_string(),
            ("RDS", "scrollps") => self.rds_scroll_ps = boolean(value)?,
            ("RDS", "pty") => {
                let p: u8 = value.parse().map_err(|_| format!("bad PTY {value}"))?;
                if p > 31 {
                    return Err(format!("PTY {p} > 31"));
                }
                self.pty = p;
            }
            ("RDS", "pi") => {
                if value.len() != 4 || !value.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err(format!("PI must be 4 hex digits, got {value}"));
                }
                self.pi = value.to_ascii_uppercase();
            }
            _ => {}
        }
        Ok(())
    }

    /// Defaults merged with every existing file in `paths`, in order.
    pub fn load(paths: &[&Path]) -> Config {
        let mut cfg = Config::default();
        for p in paths {
            if let Ok(text) = std::fs::read_to_string(p) {
                log::info!("config: loading {}", p.display());
                for w in cfg.merge_ini(&text) {
                    log::warn!("config {}: {w}", p.display());
                }
            }
        }
        cfg
    }

    pub fn accepts_extension(&self, ext: &str) -> bool {
        let ext = ext.to_ascii_lowercase();
        crate::audio::SUPPORTED_EXTENSIONS.contains(&ext.as_str())
            && (self.file_formats.is_empty() || self.file_formats.contains(&ext))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "[PIRATERADIO]
frequency=88.0
btGain=1.7            		;gain setting for bluetooth streaming
storageGain=1
treble=-6
output=fm
implementation=pi_fm_adv

[PLAYLIST]
persistentPlaylist=true
resumePlayback=true
shuffle=true
fileFormat=mp3/flac

[RDS]
updateInterval=3
charsJump=6
stationName=MPRadio
pty=15
pi=1234
rdsPattern=$ARTIST_NAME - $SONG_NAME
";

    #[test]
    fn reads_legacy_file() {
        let mut c = Config::default();
        let w = c.merge_ini(OLD);
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(c.frequency, 88.0);
        assert_eq!(c.bt_gain, 1.7);
        assert_eq!(c.treble_db, -6.0);
        assert_eq!(c.pty, 15);
        assert_eq!(c.file_formats, vec!["mp3", "flac"]);
        assert!(c.accepts_extension("MP3"));
        assert!(!c.accepts_extension("ogg"));
    }

    #[test]
    fn button_pin_is_configurable() {
        let mut c = Config::default();
        assert_eq!(c.button_gpio, 3);
        assert!(c.merge_ini("[REMOTE]\nbuttonGpio=18 ; old wiring\n").is_empty());
        assert_eq!(c.button_gpio, 18);
        assert!(c.merge_ini("[REMOTE]\nbuttonGpio=-1\n").is_empty());
        assert_eq!(c.button_gpio, -1);
        assert_eq!(c.merge_ini("[REMOTE]\nbuttonGpio=abc\n").len(), 1);
    }

    #[test]
    fn rejects_bad_values_but_keeps_going() {
        let mut c = Config::default();
        let w = c.merge_ini("[PIRATERADIO]\nfrequency=200\nstorageGain=2\n[RDS]\npi=XYZ\n");
        assert_eq!(w.len(), 2);
        assert_eq!(c.frequency, 107.0);
        assert_eq!(c.storage_gain, 2.0);
    }
}
