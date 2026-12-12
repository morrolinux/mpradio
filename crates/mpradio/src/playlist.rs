//! Music library on the USB stick and the persistent play queue.
//!
//! "Persistent playlist": every track is played once before any repeats,
//! across reboots. New files are merged in, missing files dropped.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::config::Config;

/// List playable files under `root`, as sorted paths relative to it.
pub fn scan(root: &Path, cfg: &Config) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, cfg: &Config, out: &mut Vec<String>, depth: usize) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || name == "System Volume Information" || name == "$RECYCLE.BIN" {
                continue;
            }
            let path = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if depth < 16 {
                    walk(&path, root, cfg, out, depth + 1);
                }
            } else if ft.is_file()
                && path.extension().and_then(|x| x.to_str()).is_some_and(|x| cfg.accepts_extension(x))
                && let Ok(rel) = path.strip_prefix(root)
            {
                out.push(rel.to_string_lossy().into_owned());
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, cfg, &mut out, 0);
    out.sort();
    out
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlaylistState {
    /// Tracks still to play, in order.
    pub queue: Vec<String>,
    /// How many tracks at the head of `queue` the user put there. The rest is
    /// the library, filled in automatically: added tracks go before it.
    #[serde(default)]
    pub pinned: usize,
    /// Tracks already played (most recent last), for "previous".
    pub history: Vec<String>,
    /// Tracks the user removed from the queue: not played (nor merged back in
    /// as new files) until the library starts over.
    #[serde(default)]
    pub skipped: Vec<String>,
    pub current: Option<String>,
}

/// Where we were in the current track (saved every few seconds).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Position {
    pub path: String,
    pub secs: f64,
}

/// A change to the queue asked by a remote control. Tracks are library paths;
/// the ones no longer there are ignored.
#[derive(Debug, Clone, PartialEq)]
pub enum QueueOp {
    /// Play this track now; the queue goes on after it.
    Play(String),
    /// Drop what the user had queued and play these.
    PlayAll(Vec<String>),
    /// Right after the current track.
    Next(String),
    /// After the tracks already queued by the user, before the rest of the library.
    Add(Vec<String>),
    Remove(String),
    /// Move a queued track after another one (`None`: to the front).
    MoveAfter(String, Option<String>),
    Shuffle,
    /// Forget what the user queued, back to the library.
    Clear,
}

const HISTORY_MAX: usize = 1000;

/// Small xorshift PRNG: shuffling needs no cryptographic quality.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn seeded() -> Self {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        Rng((t.as_nanos() as u64) ^ ((std::process::id() as u64) << 32) | 1)
    }
    pub fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
    pub fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            v.swap(i, self.below(i + 1));
        }
    }
}

/// `Vec::retain` on the queue, keeping `pinned` right.
fn retain_queue(state: &mut PlaylistState, mut keep: impl FnMut(&str) -> bool) {
    let (mut i, mut pinned) = (0, 0);
    let limit = state.pinned;
    state.queue.retain(|f| {
        let k = keep(f);
        if k && i < limit {
            pinned += 1;
        }
        i += 1;
        k
    });
    state.pinned = pinned;
}

#[derive(Debug)]
pub struct Playlist {
    /// The library, sorted.
    files: Arc<Vec<String>>,
    /// `queue` never holds the same track twice.
    state: PlaylistState,
    /// Bumped whenever the queue changes.
    changes: u64,
    shuffle: bool,
    rng: Rng,
}

impl Playlist {
    /// Build the queue from the library, continuing `saved` when given.
    pub fn new(files: Vec<String>, saved: Option<PlaylistState>, shuffle: bool, mut rng: Rng) -> Self {
        let present: HashSet<&str> = files.iter().map(String::as_str).collect();
        let mut state = saved.unwrap_or_default();
        let mut seen = HashSet::new();
        retain_queue(&mut state, |f| present.contains(f) && seen.insert(f.to_string()));
        state.skipped.retain(|f| present.contains(f.as_str()));
        state.history.retain(|f| present.contains(f.as_str()));
        if state.current.as_ref().is_some_and(|c| !present.contains(c.as_str())) {
            state.current = None;
        }
        let known: HashSet<&str> = (state.queue.iter().chain(&state.history).chain(&state.skipped))
            .chain(&state.current)
            .map(String::as_str)
            .collect();
        let new: Vec<String> = files.iter().filter(|f| !known.contains(f.as_str())).cloned().collect();
        if !new.is_empty() {
            log::info!("playlist: {} new track(s)", new.len());
        }
        for f in new {
            let at = if shuffle {
                state.pinned + rng.below(state.queue.len() - state.pinned + 1)
            } else {
                state.queue.len()
            };
            state.queue.insert(at, f);
        }
        if !shuffle {
            // Keep library order in non-shuffle mode, even across merges.
            state.queue[state.pinned..].sort();
        }
        Playlist { files: Arc::new(files), state, changes: 0, shuffle, rng }
    }

    pub fn files(&self) -> &Arc<Vec<String>> {
        &self.files
    }

    pub fn changes(&self) -> u64 {
        self.changes
    }

    /// Apply a user's change. Returns true if the current track changed.
    pub fn apply(&mut self, op: QueueOp) -> bool {
        self.changes += 1;
        match op {
            QueueOp::Play(t) => {
                if self.insert(0, vec![t]) == 0 {
                    return false;
                }
                return self.advance().is_some();
            }
            QueueOp::PlayAll(tracks) => {
                if !tracks.iter().any(|t| self.in_library(t)) {
                    return false;
                }
                self.clear_pinned();
                self.insert(0, tracks);
                return self.advance().is_some();
            }
            QueueOp::Next(t) => {
                self.insert(0, vec![t]);
            }
            QueueOp::Add(tracks) => {
                self.insert(usize::MAX, tracks);
            }
            QueueOp::Remove(t) => {
                if self.take(&t) {
                    self.state.skipped.push(t);
                }
            }
            QueueOp::MoveAfter(t, after) => {
                // Already played meanwhile, or dropped where it was: nothing to move.
                if after.as_ref() != Some(&t) && self.take(&t) {
                    let at = after.and_then(|a| self.state.queue.iter().position(|f| *f == a)).map_or(0, |i| i + 1);
                    self.state.queue.insert(at, t);
                    // Everything up to there is now in an order the user chose.
                    self.state.pinned = self.state.pinned.max(at) + 1;
                }
            }
            QueueOp::Shuffle => {
                let (mine, rest) = self.state.queue.split_at_mut(self.state.pinned);
                self.rng.shuffle(mine);
                self.rng.shuffle(rest);
            }
            QueueOp::Clear => self.clear_pinned(),
        }
        false
    }

    fn in_library(&self, track: &str) -> bool {
        self.files.binary_search_by(|f| f.as_str().cmp(track)).is_ok()
    }

    /// Remove a track from the queue; false if it is not there.
    fn take(&mut self, track: &str) -> bool {
        let Some(i) = self.state.queue.iter().position(|f| f == track) else { return false };
        self.state.queue.remove(i);
        if i < self.state.pinned {
            self.state.pinned -= 1;
        }
        true
    }

    /// Put tracks among the user's ones, at `at` or at their end, moving them
    /// if already queued. Returns how many.
    fn insert(&mut self, at: usize, mut tracks: Vec<String>) -> usize {
        let mut moved = HashSet::new();
        tracks.retain(|t| self.in_library(t) && moved.insert(t.clone()));
        retain_queue(&mut self.state, |f| !moved.contains(f));
        let at = at.min(self.state.pinned);
        let n = tracks.len();
        self.state.queue.splice(at..at, tracks);
        self.state.pinned += n;
        n
    }

    /// Give the user's tracks back to the automatic part of the queue, except
    /// those that were played already.
    fn clear_pinned(&mut self) {
        let mine: Vec<String> = self.state.queue.drain(..self.state.pinned).collect();
        self.state.pinned = 0;
        let played: HashSet<&String> = self.state.history.iter().chain(&self.state.current).collect();
        let back: Vec<String> = mine.into_iter().filter(|t| !played.contains(t)).collect();
        for t in back {
            let at = if self.shuffle {
                self.rng.below(self.state.queue.len() + 1)
            } else {
                self.state.queue.partition_point(|f| *f < t)
            };
            self.state.queue.insert(at, t);
        }
    }

    pub fn state(&self) -> &PlaylistState {
        &self.state
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Number of tracks in the library.
    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn current(&self) -> Option<&str> {
        self.state.current.as_deref()
    }

    /// Move to the next track (refilling the queue when it runs out).
    pub fn advance(&mut self) -> Option<&str> {
        if self.files.is_empty() {
            return None;
        }
        self.changes += 1;
        let last = self.state.current.take();
        if let Some(c) = &last {
            self.state.history.push(c.clone());
            if self.state.history.len() > HISTORY_MAX {
                self.state.history.drain(..self.state.history.len() - HISTORY_MAX);
            }
        }
        if self.state.queue.is_empty() {
            let mut all = self.files.to_vec();
            self.state.skipped.clear();
            if self.shuffle {
                self.rng.shuffle(&mut all);
                // Avoid playing the same track twice in a row across the wrap.
                if all.len() > 1 && all.first() == last.as_ref() {
                    let n = all.len();
                    all.swap(0, n - 1);
                }
            }
            self.state.queue = all;
        }
        self.state.current = Some(self.state.queue.remove(0));
        self.state.pinned = self.state.pinned.saturating_sub(1);
        self.current()
    }

    /// Go back to the previously played track, if any.
    pub fn back(&mut self) -> Option<&str> {
        let prev = self.state.history.pop()?;
        self.changes += 1;
        // The history may hold a track the user queued again: play it only now.
        self.take(&prev);
        if let Some(c) = self.state.current.take() {
            self.take(&c);
            self.state.queue.insert(0, c);
            self.state.pinned += 1;
        }
        self.state.current = Some(prev);
        self.current()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("{i:02}.mp3")).collect()
    }

    #[test]
    fn plays_everything_once_before_repeating() {
        let mut p = Playlist::new(files(10), None, true, Rng(42));
        let mut seen = HashSet::new();
        for _ in 0..10 {
            assert!(seen.insert(p.advance().unwrap().to_string()));
        }
        assert_eq!(seen.len(), 10);
        let before_wrap = p.current().unwrap().to_string();
        assert_ne!(p.advance().unwrap(), before_wrap);
    }

    #[test]
    fn ordered_when_not_shuffled_and_back_works() {
        let mut p = Playlist::new(files(3), None, false, Rng(1));
        assert_eq!(p.advance(), Some("00.mp3"));
        assert_eq!(p.advance(), Some("01.mp3"));
        assert_eq!(p.back(), Some("00.mp3"));
        assert_eq!(p.advance(), Some("01.mp3"));
        assert_eq!(p.advance(), Some("02.mp3"));
        assert_eq!(p.advance(), Some("00.mp3"));
    }

    #[test]
    fn resumes_and_merges_library_changes() {
        let mut p = Playlist::new(files(4), None, false, Rng(1));
        p.advance();
        p.advance(); // current 01, history [00], queue [02, 03]
        let saved = p.state().clone();
        // 02 deleted, 04 added.
        let lib = vec!["00.mp3".into(), "01.mp3".into(), "03.mp3".into(), "04.mp3".into()];
        let p2 = Playlist::new(lib, Some(saved), false, Rng(1));
        assert_eq!(p2.current(), Some("01.mp3"));
        assert_eq!(p2.state().queue, vec!["03.mp3", "04.mp3"]);
        assert_eq!(p2.state().history, vec!["00.mp3"]);
    }

    fn ordered(n: usize) -> Playlist {
        let mut p = Playlist::new(files(n), None, false, Rng(1));
        p.advance(); // current 00
        p
    }

    fn t(i: usize) -> String {
        format!("{i:02}.mp3")
    }

    fn queue(p: &Playlist) -> Vec<usize> {
        p.state().queue.iter().map(|f| f[..2].parse().unwrap()).collect()
    }

    #[test]
    fn user_tracks_go_before_the_library() {
        let mut p = ordered(6);
        p.apply(QueueOp::Add(vec![t(4)]));
        p.apply(QueueOp::Add(vec![t(3), "gone.mp3".into(), t(3)]));
        assert_eq!(queue(&p), [4, 3, 1, 2, 5]);
        p.apply(QueueOp::Next(t(5)));
        assert_eq!((queue(&p), p.state().pinned), (vec![5, 4, 3, 1, 2], 3));
        assert!(p.apply(QueueOp::Play(t(2))));
        assert_eq!(p.current(), Some("02.mp3"));
        assert_eq!((queue(&p), p.state().pinned), (vec![5, 4, 3, 1], 3));
        // The user's order survives a reboot in non-shuffle mode, the rest stays sorted.
        let p = Playlist::new(files(7), Some(p.state().clone()), false, Rng(1));
        assert_eq!(queue(&p), [5, 4, 3, 1, 6]);
    }

    #[test]
    fn moves_and_removes() {
        let mut p = ordered(6);
        p.apply(QueueOp::MoveAfter(t(5), Some(t(1))));
        assert_eq!((queue(&p), p.state().pinned), (vec![1, 5, 2, 3, 4], 2));
        p.apply(QueueOp::MoveAfter(t(1), Some(t(3))));
        assert_eq!((queue(&p), p.state().pinned), (vec![5, 2, 3, 1, 4], 4));
        p.apply(QueueOp::MoveAfter(t(4), None));
        assert_eq!((queue(&p), p.state().pinned), (vec![4, 5, 2, 3, 1], 5));
        p.apply(QueueOp::MoveAfter(t(0), None)); // playing, not queued
        p.apply(QueueOp::Remove(t(5)));
        assert_eq!((queue(&p), p.state().pinned), (vec![4, 2, 3, 1], 4));
        // Removed tracks do not come back as new files at the next boot...
        let mut p = Playlist::new(files(6), Some(p.state().clone()), false, Rng(1));
        assert_eq!(queue(&p), [4, 2, 3, 1]);
        // ...but do when the library starts over.
        for _ in 0..5 {
            p.advance();
        }
        assert_eq!((p.current(), queue(&p)), (Some("00.mp3"), vec![1, 2, 3, 4, 5]));
    }

    #[test]
    fn plays_a_list_then_the_library() {
        let mut p = ordered(6);
        p.apply(QueueOp::Add(vec![t(3)]));
        assert!(!p.apply(QueueOp::PlayAll(vec!["gone.mp3".into()])));
        assert!(p.apply(QueueOp::PlayAll(vec![t(5), t(0), t(2)])));
        assert_eq!((p.current(), queue(&p)), (Some("05.mp3"), vec![0, 2, 1, 3, 4]));
        p.apply(QueueOp::Clear); // 00 was played already
        assert_eq!((queue(&p), p.state().pinned), (vec![1, 2, 3, 4], 0));
    }

    #[test]
    fn back_never_duplicates() {
        let mut p = ordered(4);
        p.advance(); // history [00], current 01
        p.apply(QueueOp::Add(vec![t(1), t(0)]));
        assert_eq!(p.back(), Some("00.mp3"));
        assert_eq!(queue(&p), [1, 2, 3]);
    }

    #[test]
    fn reads_the_state_of_older_versions() {
        let s: PlaylistState = serde_json::from_str(r#"{"queue":["a"],"history":[],"current":null}"#).unwrap();
        assert_eq!((s.pinned, s.skipped.len()), (0, 0));
    }

    #[test]
    fn empty_library() {
        let mut p = Playlist::new(Vec::new(), None, true, Rng(3));
        assert!(p.is_empty());
        assert_eq!(p.advance(), None);
    }
}
