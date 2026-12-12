//! What the radio is doing right now, published by the engine for remote
//! controls (the BLE server) to read without touching the audio thread.

use std::sync::{Arc, Mutex};

use crate::audio::TrackInfo;
use crate::config::Config;

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// The configuration in effect (including `ctl freq` changes).
    pub cfg: Config,
    /// "idle", "storage" or "bluetooth".
    pub source: &'static str,
    pub paused: bool,
    pub track: TrackInfo,
    /// Written by the updater, not by the engine.
    pub update: crate::updater::Status,
    /// Bumped on every change, so readers can tell when to notify.
    pub serial: u64,
}

pub type Handle = Arc<Mutex<Snapshot>>;

pub fn handle() -> Handle {
    Arc::new(Mutex::new(Snapshot { source: "idle", ..Default::default() }))
}

/// Replace the snapshot if anything changed.
pub fn publish(h: &Handle, cfg: &Config, source: &'static str, paused: bool, track: &TrackInfo) {
    let Ok(mut s) = h.lock() else { return };
    if s.source == source && s.paused == paused && s.track == *track && s.cfg == *cfg {
        return;
    }
    s.cfg = cfg.clone();
    s.source = source;
    s.paused = paused;
    s.track = track.clone();
    s.serial += 1;
}
