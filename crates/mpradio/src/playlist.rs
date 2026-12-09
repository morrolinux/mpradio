//! Music library on the USB stick and the persistent play queue.
//!
//! "Persistent playlist": every track is played once before any repeats,
//! across reboots. New files are merged in, missing files dropped.

use std::collections::HashSet;
use std::path::Path;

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
    /// Tracks already played (most recent last), for "previous".
    pub history: Vec<String>,
    pub current: Option<String>,
}

/// Where we were in the current track (saved every few seconds).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Position {
    pub path: String,
    pub secs: f64,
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

#[derive(Debug)]
pub struct Playlist {
    files: Vec<String>,
    state: PlaylistState,
    shuffle: bool,
    rng: Rng,
}

impl Playlist {
    /// Build the queue from the library, continuing `saved` when given.
    pub fn new(files: Vec<String>, saved: Option<PlaylistState>, shuffle: bool, mut rng: Rng) -> Self {
        let present: HashSet<&str> = files.iter().map(String::as_str).collect();
        let mut state = saved.unwrap_or_default();
        state.queue.retain(|f| present.contains(f.as_str()));
        state.history.retain(|f| present.contains(f.as_str()));
        if state.current.as_ref().is_some_and(|c| !present.contains(c.as_str())) {
            state.current = None;
        }
        let known: HashSet<&str> =
            state.queue.iter().chain(&state.history).chain(&state.current).map(String::as_str).collect();
        let new: Vec<String> = files.iter().filter(|f| !known.contains(f.as_str())).cloned().collect();
        if !new.is_empty() {
            log::info!("playlist: {} new track(s)", new.len());
        }
        for f in new {
            let at = if shuffle { rng.below(state.queue.len() + 1) } else { state.queue.len() };
            state.queue.insert(at, f);
        }
        if !shuffle {
            // Keep library order in non-shuffle mode, even across merges.
            let order: std::collections::HashMap<&str, usize> =
                files.iter().enumerate().map(|(i, f)| (f.as_str(), i)).collect();
            state.queue.sort_by_key(|f| order.get(f.as_str()).copied().unwrap_or(usize::MAX));
        }
        Playlist { files, state, shuffle, rng }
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
        let last = self.state.current.take();
        if let Some(c) = &last {
            self.state.history.push(c.clone());
            if self.state.history.len() > HISTORY_MAX {
                self.state.history.drain(..self.state.history.len() - HISTORY_MAX);
            }
        }
        if self.state.queue.is_empty() {
            let mut all = self.files.clone();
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
        self.current()
    }

    /// Go back to the previously played track, if any.
    pub fn back(&mut self) -> Option<&str> {
        let prev = self.state.history.pop()?;
        if let Some(c) = self.state.current.take() {
            self.state.queue.insert(0, c);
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

    #[test]
    fn empty_library() {
        let mut p = Playlist::new(Vec::new(), None, true, Rng(3));
        assert!(p.is_empty());
        assert_eq!(p.advance(), None);
    }
}
