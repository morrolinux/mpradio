//! Crash-safe persistence: every file is replaced atomically
//! (write temp + fsync + rename + fsync directory), so a power cut leaves
//! either the old or the new version, never a torn file.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};

use serde::de::DeserializeOwned;

pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let data = fs::read(path).ok()?;
    match serde_json::from_slice(&data) {
        Ok(v) => Some(v),
        Err(e) => {
            log::warn!("ignoring corrupt {}: {e}", path.display());
            None
        }
    }
}

/// Writes files on a background thread so the audio path never waits for the
/// SD card. Pending writes to the same path are coalesced.
#[derive(Debug, Clone)]
pub struct Persister {
    tx: Sender<(PathBuf, Vec<u8>)>,
}

impl Persister {
    pub fn spawn() -> Self {
        let (tx, rx) = channel();
        std::thread::Builder::new().name("persist".into()).spawn(move || Self::run(rx)).expect("spawn persister");
        Persister { tx }
    }

    fn run(rx: Receiver<(PathBuf, Vec<u8>)>) {
        while let Ok(first) = rx.recv() {
            let mut pending = HashMap::new();
            pending.insert(first.0, first.1);
            while let Ok((p, d)) = rx.try_recv() {
                pending.insert(p, d);
            }
            for (path, data) in pending {
                if let Err(e) = write_atomic(&path, &data) {
                    log::warn!("cannot save {}: {e}", path.display());
                }
            }
        }
    }

    pub fn save<T: serde::Serialize>(&self, path: &Path, value: &T) {
        match serde_json::to_vec(value) {
            Ok(data) => {
                let _ = self.tx.send((path.to_path_buf(), data));
            }
            Err(e) => log::warn!("serialize {}: {e}", path.display()),
        }
    }

    /// Write synchronously (shutdown path).
    pub fn save_now<T: serde::Serialize>(&self, path: &Path, value: &T) {
        if let Ok(data) = serde_json::to_vec(value)
            && let Err(e) = write_atomic(path, &data)
        {
            log::warn!("cannot save {}: {e}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_roundtrip() {
        let dir = std::env::temp_dir().join(format!("mpradio-state-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.json");
        write_atomic(&p, b"[1,2,3]").unwrap();
        write_atomic(&p, b"[4]").unwrap();
        assert_eq!(read_json::<Vec<u32>>(&p), Some(vec![4]));
        assert!(!p.with_extension("tmp").exists());
        fs::write(&p, b"{garbage").unwrap();
        assert_eq!(read_json::<Vec<u32>>(&p), None);
        fs::remove_dir_all(dir).unwrap();
    }
}
