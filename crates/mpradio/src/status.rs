//! What the radio is doing right now, published by the engine for remote
//! controls (the BLE server) to read without touching the audio thread.

use std::sync::{Arc, Mutex};

use crate::audio::TrackInfo;
use crate::config::Config;

/// The library and the queue, as the remote sees them.
#[derive(Debug, Default)]
pub struct Queue {
    /// Every track, sorted; a track's id is its index here.
    pub files: Arc<Vec<String>>,
    /// Changes when `files` (hence the ids) does.
    pub library: u32,
    /// Tracks to play, as ids; the first `pinned` were queued by the user.
    pub queue: Vec<u32>,
    pub pinned: usize,
    /// Changes whenever anything here does.
    pub rev: u32,
}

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
    pub queue: Arc<Queue>,
    /// Bumped on every change, so readers can tell when to notify.
    pub serial: u64,
}

pub type Handle = Arc<Mutex<Snapshot>>;

pub fn handle() -> Handle {
    Arc::new(Mutex::new(Snapshot { source: "idle", ..Default::default() }))
}

/// Replace the snapshot if anything changed.
pub fn publish(h: &Handle, cfg: &Config, source: &'static str, paused: bool, track: &TrackInfo, queue: &Arc<Queue>) {
    let Ok(mut s) = h.lock() else { return };
    let same_queue = s.queue.rev == queue.rev;
    if s.source == source && s.paused == paused && s.track == *track && s.cfg == *cfg && same_queue {
        return;
    }
    s.cfg = cfg.clone();
    s.source = source;
    s.paused = paused;
    s.track = track.clone();
    s.queue = queue.clone();
    s.serial += 1;
}
