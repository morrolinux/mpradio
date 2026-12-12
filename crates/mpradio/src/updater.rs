//! Over-the-air updates of this program.
//!
//! The root filesystem is read-only, so updates live in `/data/mpradio/bin`:
//!
//! ```text
//! mpradio-2.2.0-1a2b3c4d     a binary
//! current -> mpradio-...     the update in use (none: the image's own binary)
//! new -> mpradio-...         installed, being tried
//! tries                      how many times `new` was started
//! failed                     name of the last update that was given up
//! ```
//!
//! `/usr/libexec/mpradio-supervise` picks what to run and says so in
//! `MPRADIO_SLOT`. An update is confirmed (`new` becomes `current`, one atomic
//! rename) after playing for a minute; after three starts without getting
//! there the supervisor goes back to the previous one.
//!
//! Updates come from the USB stick (a `.mpu` file in its root: installed by
//! itself, whoever holds the stick owns the radio), from the network (looked
//! up daily, installed only on request) or from the phone over Bluetooth (see
//! [`Upload`]). All must be signed, see
//! [`mpradio_update`].

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use mpradio_update::{Update, Version};

use crate::status;

const SLOT_ENV: &str = "MPRADIO_SLOT";
/// For tests; what is downloaded must be signed anyway.
const URL_ENV: &str = "MPRADIO_UPDATE_URL";
const URL: &str = "https://github.com/morrolinux/mpradio/releases/latest/download";
const FILE: &str = "mpradio-update.mpu";
const INFO: &str = "mpradio-update.json";
/// Written by the image build.
const IMAGE_VERSION: &str = "/etc/mpradio-image";

/// Audio an update must play without output errors to be confirmed.
const TRIAL_FRAMES: u64 = 60 * crate::audio::RATE as u64;
const FIRST_CHECK: Duration = Duration::from_secs(90);
const OFFLINE_RETRY: Duration = Duration::from_secs(60);
const FAILED_RETRY: Duration = Duration::from_secs(3600);
const CHECK_EVERY: Duration = Duration::from_secs(24 * 3600);

/// Frames written since the last output error, counted by the engine.
pub static HEALTHY_FRAMES: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, PartialEq)]
pub enum Job {
    /// A stick was mounted here.
    Stick(PathBuf),
    /// Look for a new release.
    Check,
    /// Download and install the latest release.
    Install,
    /// Install this update file, sent by the phone.
    File(Vec<u8>),
}

/// An update file being received from the phone, in pieces.
///
/// Every message starts with a little-endian u32. `u32::MAX` announces a file:
/// JSON `{"size":N,"id":"..."}` follows. Anything else is the offset of the
/// data that follows. Pieces are sent without waiting for an answer; the phone
/// reads [`Upload::reply`] now and then, and goes on from `have`. So a lost
/// piece, or one cut to the connection's MTU, only costs sending it again, and
/// announcing the same file (`id`) after a disconnection resumes it.
#[derive(Default)]
pub struct Upload {
    id: String,
    size: usize,
    data: Vec<u8>,
    /// Complete and handed over.
    done: bool,
    error: String,
}

#[derive(serde::Deserialize)]
struct Announce {
    size: usize,
    id: String,
}

impl Upload {
    /// Returns the file once it is complete.
    pub fn receive(&mut self, message: &[u8]) -> Option<Vec<u8>> {
        let (head, body) = message.split_first_chunk::<4>()?;
        let offset = u32::from_le_bytes(*head);
        if offset == u32::MAX {
            match serde_json::from_slice::<Announce>(body) {
                Ok(a) if a.size == 0 || a.size > mpradio_update::FILE_MAX => self.reject("bad file size"),
                Ok(a) if a.id == self.id && a.size == self.size && !self.done => {}
                Ok(a) => *self = Upload { id: a.id, size: a.size, ..Default::default() },
                Err(_) => self.reject("bad request"),
            }
            return None;
        }
        if self.done || offset as usize != self.data.len() || self.data.len() + body.len() > self.size {
            return None;
        }
        self.data.extend_from_slice(body);
        if self.size == 0 || self.data.len() < self.size {
            return None;
        }
        self.done = true;
        Some(std::mem::take(&mut self.data))
    }

    pub fn reject(&mut self, error: &str) {
        *self = Upload { error: error.into(), ..Default::default() };
    }

    pub fn reply(&self) -> Vec<u8> {
        let have = if self.done { self.size } else { self.data.len() };
        serde_json::json!({"id": self.id, "size": self.size, "have": have, "error": self.error})
            .to_string()
            .into_bytes()
    }
}

/// Shown by the remote.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    /// "" (nothing to say), "latest" (up to date), "available", "downloading", "installing",
    /// "restarting", "trial" (new version, not confirmed yet), "updated"
    /// (confirmed), "failed" (rolled back) or "error".
    pub state: &'static str,
    /// The version `state` is about.
    pub version: String,
    pub error: String,
}

pub fn running() -> Version {
    env!("CARGO_PKG_VERSION").parse().expect("package version")
}

/// The slots on disk.
#[derive(Debug, Clone)]
struct Slots {
    dir: PathBuf,
}

/// Version in a file name like `mpradio-2.2.0-1a2b3c4d`.
fn version_of(name: &str) -> Option<Version> {
    name.trim().strip_prefix("mpradio-")?.split('-').next()?.parse().ok()
}

impl Slots {
    fn new(data_dir: &Path) -> Self {
        Slots { dir: data_dir.join("bin") }
    }

    fn target(&self, slot: &str) -> Option<String> {
        Some(std::fs::read_link(self.dir.join(slot)).ok()?.to_string_lossy().into_owned())
    }

    fn failed(&self) -> Option<Version> {
        version_of(&std::fs::read_to_string(self.dir.join("failed")).ok()?)
    }

    fn sync(&self) -> std::io::Result<()> {
        std::fs::File::open(&self.dir)?.sync_all()
    }

    /// Store an update and make it the one to try at the next start.
    fn install(&self, u: &Update) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        // Whatever was waiting to be tried is superseded.
        self.remove("new")?;
        self.remove("tries")?;
        self.remove("failed")?;
        self.clean();
        let name = format!("mpradio-{}-{}", u.manifest.version, u.id);
        // An identical one may be running: its file is already what we want.
        if self.target("current").as_deref() != Some(&*name) {
            let path = self.dir.join(&name);
            crate::state::write_atomic(&path, &u.binary).context("write")?;
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
            std::fs::File::open(&path)?.sync_all()?;
        }
        let tmp = self.dir.join("new.tmp");
        self.remove("new.tmp")?;
        std::os::unix::fs::symlink(&name, &tmp)?;
        std::fs::rename(&tmp, self.dir.join("new"))?;
        self.sync()?;
        Ok(())
    }

    /// The update being tried works: keep it.
    fn confirm(&self) -> Result<()> {
        std::fs::rename(self.dir.join("new"), self.dir.join("current"))?;
        self.remove("tries")?;
        self.sync()?;
        self.clean();
        Ok(())
    }

    fn remove(&self, name: &str) -> std::io::Result<()> {
        match std::fs::remove_file(self.dir.join(name)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Delete the binaries no slot points to.
    fn clean(&self) {
        let used = [self.target("current"), self.target("new")];
        for e in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("mpradio-") && !used.iter().flatten().any(|u| *u == name) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// What this radio accepts.
struct Rules {
    key: mpradio_update::VerifyingKey,
    /// Only newer versions than this, if given.
    newer_than: Option<Version>,
    image: Version,
}

impl Rules {
    fn new(newer_than: Option<Version>) -> Self {
        let image = std::fs::read_to_string(IMAGE_VERSION).ok().and_then(|s| s.parse().ok());
        Rules { key: mpradio_update::release_key(), newer_than, image: image.unwrap_or(Version(0, 0, 0)) }
    }

    fn check(&self, data: &[u8]) -> Result<Update> {
        let u = mpradio_update::open(data, &self.key)?;
        let m = &u.manifest;
        ensure!(m.arch == std::env::consts::ARCH, "made for {}", m.arch);
        if let Some(v) = self.newer_than {
            ensure!(m.version > v, "{} is not newer than {v}", m.version);
        }
        ensure!(m.min_image <= self.image, "{} needs the SD card image {} or later", m.version, m.min_image);
        Ok(u)
    }
}

/// `mpradio update FILE`: install by hand (over ssh). `force` allows any version.
pub fn install_file(data_dir: &Path, file: &Path, force: bool) -> Result<Version> {
    let slots = Slots::new(data_dir);
    // This may be the image's binary while an update is in use.
    let installed = slots.target("current").and_then(|n| version_of(&n)).map_or(running(), |v| v.max(running()));
    let data = mpradio_update::read(std::fs::File::open(file).with_context(|| file.display().to_string())?)?;
    let u = Rules::new((!force).then_some(installed)).check(&data)?;
    slots.install(&u)?;
    Ok(u.manifest.version)
}

/// Start the update thread. None when not run by the supervisor: there would
/// be nobody to start the new version.
pub fn start(data_dir: &Path, status: status::Handle) -> Option<Sender<Job>> {
    let slot = std::env::var(SLOT_ENV).ok()?;
    log::info!("updates: running {} from slot {slot:?}", running());
    let (tx, rx) = channel();
    let slots = Slots::new(data_dir);
    let spawned = std::thread::Builder::new().name("updater".into()).spawn(move || {
        // Unpacking and verifying must not disturb the audio. On Linux this is
        // the calling thread only; wget inherits it.
        // SAFETY: plain syscall.
        unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };
        Updater { slots, status }.run(&slot, &rx);
    });
    if let Err(e) = spawned {
        log::error!("updates: cannot start thread: {e}");
        return None;
    }
    Some(tx)
}

struct Updater {
    slots: Slots,
    status: status::Handle,
}

impl Updater {
    fn show(&self, state: &'static str, version: impl ToString, error: &str) {
        let new = Status { state, version: version.to_string(), error: error.into() };
        if let Ok(mut s) = self.status.lock()
            && s.update != new
        {
            s.update = new;
            s.serial += 1;
        }
    }

    fn run(&self, slot: &str, rx: &Receiver<Job>) {
        if slot == "new" {
            self.show("trial", running(), "");
            // Jobs wait too: installing now would discard an unproven version's tries.
            while HEALTHY_FRAMES.load(Ordering::Relaxed) < TRIAL_FRAMES {
                std::thread::sleep(Duration::from_secs(1));
            }
            match self.slots.confirm() {
                Ok(()) => {
                    log::info!("updates: {} works, confirmed", running());
                    self.show("updated", running(), "");
                }
                Err(e) => log::error!("updates: cannot confirm {}: {e:#}", running()),
            }
        }
        if let Some(v) = self.slots.failed() {
            log::warn!("updates: {v} did not work, went back to {}", running());
            self.show("failed", v, "");
        }
        let mut next_check = Instant::now() + FIRST_CHECK;
        loop {
            let job = match rx.recv_timeout(next_check.saturating_duration_since(Instant::now())) {
                Ok(job) => job,
                Err(RecvTimeoutError::Timeout) => {
                    let enabled = self.status.lock().is_ok_and(|s| s.cfg.update_check);
                    next_check = Instant::now()
                        + if !enabled || !online() {
                            OFFLINE_RETRY
                        } else if let Err(e) = self.check() {
                            log::info!("updates: check: {e:#}");
                            FAILED_RETRY
                        } else {
                            CHECK_EVERY
                        };
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            };
            let done = match &job {
                Job::Stick(root) => self.install_from_stick(root),
                Job::Check => self.check(),
                Job::Install => self.install_latest(),
                Job::File(data) => self.install_received(data),
            };
            if let Err(e) = done {
                log::error!("updates: {e:#}");
                self.show("error", "", &format!("{e:#}"));
            }
        }
    }

    /// Install the newest update in the root of the stick, if worth it.
    fn install_from_stick(&self, root: &Path) -> Result<()> {
        let failed = self.slots.failed();
        let newest = std::fs::read_dir(root)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("mpu")))
            .filter(|p| !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')))
            .filter_map(|p| Some((mpradio_update::peek(std::fs::File::open(&p).ok()?).ok()?.version, p)))
            // Not one that was rolled back: it would go on forever.
            .filter(|(v, _)| *v > running() && Some(*v) != failed)
            .max();
        let Some((version, path)) = newest else { return Ok(()) };
        log::info!("updates: found {}", path.display());
        self.show("installing", version, "");
        let data = mpradio_update::read(std::fs::File::open(&path)?)?;
        self.install(&data)
    }

    fn check(&self) -> Result<()> {
        let info: serde_json::Value = serde_json::from_slice(&download(INFO)?).context("release information")?;
        let latest: Version = info["version"].as_str().unwrap_or_default().parse()?;
        if latest > running() {
            log::info!("updates: {latest} is available");
            self.show("available", latest, "");
        } else {
            self.show("latest", running(), "");
        }
        Ok(())
    }

    fn install_latest(&self) -> Result<()> {
        self.show("downloading", "", "");
        let data = download(FILE)?;
        self.show("installing", "", "");
        self.install(&data)
    }

    fn install_received(&self, data: &[u8]) -> Result<()> {
        log::info!("updates: received {} bytes over Bluetooth", data.len());
        self.show("installing", "", "");
        self.install(data)
    }

    fn install(&self, data: &[u8]) -> Result<()> {
        let u = Rules::new(Some(running())).check(data)?;
        self.slots.install(&u).context("cannot store the update")?;
        log::info!("updates: {} installed, restarting", u.manifest.version);
        self.show("restarting", u.manifest.version, "");
        // Let the remote see it before the Bluetooth service goes away.
        std::thread::sleep(Duration::from_secs(2));
        crate::engine::STOP.store(true, Ordering::Relaxed);
        Ok(())
    }
}

/// Is there a default route?
fn online() -> bool {
    let routes = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    routes.lines().skip(1).any(|l| l.split_whitespace().nth(1) == Some("00000000"))
}

/// BusyBox wget does HTTPS but does not check certificates (the Pi has no
/// clock to check them with, either): nothing here is trusted before its
/// signature is verified.
fn download(name: &str) -> Result<Vec<u8>> {
    let url = format!("{}/{name}", std::env::var(URL_ENV).as_deref().unwrap_or(URL));
    if !online() && !url.contains("//127.0.0.1") {
        bail!("no network");
    }
    let mut child = Command::new("wget")
        .args(["-q", "-T", "30", "-O", "-", &url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("wget")?;
    let data = mpradio_update::read(child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?);
    if data.is_err() {
        let _ = child.kill();
    }
    let mut error = String::new();
    if let Some(stderr) = child.stderr.take() {
        let _ = stderr.take(4096).read_to_string(&mut error);
    }
    let status = child.wait()?;
    let data = data?;
    ensure!(status.success(), "download failed: {}", error.trim().lines().last().unwrap_or("unknown error"));
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mpradio_update::Manifest;

    fn slots(name: &str) -> Slots {
        let dir = std::env::temp_dir().join(format!("mpradio-upd-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Slots::new(&dir)
    }

    fn update(v: &str, id: &str) -> Update {
        let manifest = Manifest {
            version: v.parse().unwrap(),
            arch: std::env::consts::ARCH.into(),
            min_image: "0.0.0".parse().unwrap(),
        };
        Update { manifest, binary: format!("{v}{id}").into_bytes(), id: id.into() }
    }

    fn files(s: &Slots) -> Vec<String> {
        let mut v: Vec<String> =
            std::fs::read_dir(&s.dir).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
        v.sort();
        v
    }

    #[test]
    fn installs_confirms_and_cleans_up() {
        let s = slots("install");
        s.install(&update("2.2.0", "aa")).unwrap();
        assert_eq!(files(&s), ["mpradio-2.2.0-aa", "new"]);
        s.confirm().unwrap();
        assert_eq!(files(&s), ["current", "mpradio-2.2.0-aa"]);
        // The one in use stays until the next is confirmed.
        s.install(&update("2.3.0", "bb")).unwrap();
        s.install(&update("2.4.0", "cc")).unwrap();
        assert_eq!(files(&s), ["current", "mpradio-2.2.0-aa", "mpradio-2.4.0-cc", "new"]);
        s.confirm().unwrap();
        assert_eq!(files(&s), ["current", "mpradio-2.4.0-cc"]);
        assert_eq!(std::fs::read(s.dir.join("current")).unwrap(), b"2.4.0cc");
        std::fs::remove_dir_all(s.dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn receives_files_in_pieces() {
        let piece = |at: u32, data: &[u8]| [&at.to_le_bytes()[..], data].concat();
        let announce = |size: usize, id: &str| piece(u32::MAX, format!(r#"{{"size":{size},"id":"{id}"}}"#).as_bytes());
        let have = |u: &Upload| serde_json::from_slice::<serde_json::Value>(&u.reply()).unwrap()["have"].as_u64();
        let mut u = Upload::default();
        assert!(u.receive(&piece(0, b"x")).is_none(), "not announced");
        assert!(u.receive(b"").is_none());
        u.receive(&announce(6, "a"));
        assert!(u.receive(&piece(0, b"ab")).is_none());
        u.receive(&piece(4, b"ef")); // 2..4 was lost
        u.receive(&piece(0, b"ab")); // repeated
        assert_eq!(have(&u), Some(2));
        u.receive(&announce(6, "a")); // reconnected
        assert_eq!(have(&u), Some(2));
        u.receive(&piece(2, b"cdefg")); // longer than announced
        assert_eq!(have(&u), Some(2));
        assert_eq!(u.receive(&piece(2, b"cdef")).as_deref(), Some(&b"abcdef"[..]));
        assert_eq!(have(&u), Some(6));
        assert!(u.receive(&piece(6, b"")).is_none(), "handed over once");
        u.receive(&announce(6, "a")); // again: it was refused, say
        assert_eq!(have(&u), Some(0));
        u.receive(&announce(6, "b"));
        u.receive(&announce(mpradio_update::FILE_MAX + 1, "c"));
        assert!(String::from_utf8(u.reply()).unwrap().contains("bad file size"));
        assert!(u.receive(&piece(0, b"x")).is_none());
    }

    #[test]
    fn rules() {
        let key = mpradio_update::parse_secret(&"07".repeat(32)).unwrap();
        let mut m = update("2.2.0", "").manifest;
        m.min_image = Version(2, 1, 0);
        let pack = |m: &Manifest| mpradio_update::pack(m, b"x", &key).unwrap();
        let rules = |newer, image| Rules { key: key.verifying_key(), newer_than: newer, image };
        let (v21, v22) = (Version(2, 1, 0), Version(2, 2, 0));
        assert!(rules(Some(v21), v21).check(&pack(&m)).is_ok());
        assert!(rules(Some(v22), v21).check(&pack(&m)).is_err(), "same version");
        assert!(rules(None, v21).check(&pack(&m)).is_ok(), "forced");
        assert!(rules(Some(v21), Version(2, 0, 0)).check(&pack(&m)).is_err(), "image too old");
        assert!(Rules::new(None).check(&pack(&m)).is_err(), "not the release key");
        m.arch = "z80".into();
        assert!(rules(None, v21).check(&pack(&m)).is_err());
    }

    #[test]
    fn reads_versions_from_names() {
        assert_eq!(version_of("mpradio-2.2.0-1a2b\n"), Some(Version(2, 2, 0)));
        assert_eq!(version_of("mpradio-x"), None);
    }
}
