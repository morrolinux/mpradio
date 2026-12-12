//! The engine: picks the source (Bluetooth > USB > silence), runs it through
//! the DSP and writes it to the output. Single thread; the blocking write to
//! the transmitter paces everything.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use crate::audio::decode::FileDecoder;
use crate::audio::dsp::Dsp;
use crate::audio::processor::Settings;
use crate::audio::{CHANNELS, RATE, TrackInfo};
use crate::bt::ring::BtRing;
use crate::config::Config;
use crate::output::Output;
use crate::playlist::{self, Playlist, PlaylistState, Position, QueueOp, Rng};
use crate::rds::{self, Scroller};
use crate::state::{self, Persister};
use crate::storage::{self, Storage};
use crate::updater;

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Next,
    Previous,
    Pause,
    Resume,
    TogglePause,
    Rescan,
    SetFrequency(f32),
    Queue(QueueOp),
    /// Re-read the configuration files and apply what changed.
    Reload,
    /// Look for a new release.
    CheckUpdate,
    /// Download and install the latest release.
    InstallUpdate,
    /// Exit: the supervisor starts the radio again.
    Restart,
    Poweroff,
    Reboot,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Command(Command),
    /// Track metadata from the phone (AVRCP).
    BtTrack(TrackInfo),
}

/// Requests the engine sends to the Bluetooth side.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BtControl {
    Next,
    Previous,
    Play,
    Pause,
}

pub struct BtLink {
    pub ring: Arc<BtRing>,
    pub control: Sender<BtControl>,
}

/// Set by SIGTERM/SIGINT.
pub static STOP: AtomicBool = AtomicBool::new(false);

/// Frames per block when not decoding (silence / Bluetooth): ~23 ms.
const BLOCK_FRAMES: usize = 1024;
/// With Bluetooth (and silence) the pipe to the transmitter is topped up below
/// this many frames, ~60 ms, instead of kept full (~370 ms): all it holds is
/// latency. PiFmAdv itself is 281 ms ahead.
const PIPE_LOW: usize = 2646;
/// How much of the 281 ms PiFmAdv is ahead may go by waiting for late packets.
const MAX_SLACK: Duration = Duration::from_millis(150);
const SAVE_EVERY: Duration = Duration::from_secs(5);
const POLL_EVERY: Duration = Duration::from_secs(1);
/// "Previous" within this many seconds of a track start goes to the previous
/// track, later it restarts the current one (like a CD player).
const RESTART_THRESHOLD: f64 = 5.0;

struct Track {
    path: String,
    decoder: FileDecoder,
    start_secs: f64,
    frames: u64,
}

impl Track {
    fn position(&self) -> f64 {
        self.start_secs + self.frames as f64 / RATE as f64
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Source {
    Idle,
    Storage,
    Bluetooth,
}

/// Reads the configuration for the given USB stick root (or the cached copy).
pub type ConfigReload = Box<dyn Fn(Option<&Path>) -> Config + Send>;

pub struct Options {
    pub data_dir: PathBuf,
    /// Stop when the playlist has been played once (the `play` subcommand).
    pub play_once: bool,
    /// A storage event already consumed by the caller (stick found at startup).
    pub initial_event: Option<storage::Event>,
    /// Re-read the configuration for a newly mounted stick.
    pub reload: ConfigReload,
    /// Where to publish what is playing, for remote controls.
    pub status: Option<crate::status::Handle>,
    pub updater: Option<Sender<updater::Job>>,
}

/// How long the transmitter can still be left without data: it eats into its
/// own buffer while the pipe is empty, and slowly refills it afterwards.
struct Slack {
    left: Duration,
    at: Instant,
}

impl Slack {
    fn update(&mut self, starving: bool, now: Instant) {
        let dt = now - self.at;
        self.at = now;
        self.left = if starving { self.left.saturating_sub(dt) } else { (self.left + dt / 4).min(MAX_SLACK) };
    }
}

pub struct Engine {
    cfg: Config,
    out: Box<dyn Output>,
    rx: Receiver<Event>,
    storage: Storage,
    root: Option<PathBuf>,
    playlist: Option<Playlist>,
    track: Option<Track>,
    resume: Option<Position>,
    paused: bool,
    persister: Persister,
    playlist_file: PathBuf,
    position_file: PathBuf,
    storage_dsp: Dsp,
    bt_dsp: Dsp,
    bt: Option<BtLink>,
    bt_info: TrackInfo,
    source: Source,
    ps: Scroller,
    rt: Scroller,
    play_once: bool,
    pending_storage: Option<storage::Event>,
    reload: ConfigReload,
    status: Option<crate::status::Handle>,
    updater: Option<Sender<updater::Job>>,
    /// The queue as last published, and the state it was made from:
    /// (library generation, playlist changes).
    queue: Arc<crate::status::Queue>,
    queue_key: (u32, u64),
    library: u32,
    played: usize,
    failures: usize,
    retry_at: Instant,
    load: crate::stats::LoadMonitor,
    slack: Slack,
    f32buf: Vec<f32>,
    pcm: Vec<i16>,
}

fn silence(pcm: &mut Vec<i16>, frames: usize) {
    pcm.resize(pcm.len() + frames * CHANNELS, 0);
}

impl Engine {
    pub fn new(
        cfg: Config,
        out: Box<dyn Output>,
        rx: Receiver<Event>,
        storage: Storage,
        bt: Option<BtLink>,
        opts: Options,
    ) -> Self {
        let _ = std::fs::create_dir_all(&opts.data_dir);
        let playlist_file = opts.data_dir.join("playlist.json");
        let position_file = opts.data_dir.join("position.json");
        let resume = if cfg.resume_playback && !opts.play_once { state::read_json(&position_file) } else { None };
        let interval = Duration::from_secs(cfg.rds_update_interval.max(1) as u64);
        let station = cfg.station_name.clone();
        Engine {
            storage_dsp: Dsp::new(RATE, cfg.storage_gain, cfg.treble_db, &Settings::from_config(&cfg)),
            bt_dsp: Dsp::new(RATE, cfg.bt_gain, cfg.treble_db, &Settings::from_config(&cfg)),
            ps: Scroller::new(&station, 8, cfg.rds_chars_jump, interval),
            rt: Scroller::new(&station, 64, cfg.rds_chars_jump, interval),
            cfg,
            out,
            rx,
            storage,
            root: None,
            playlist: None,
            track: None,
            resume,
            paused: false,
            persister: Persister::spawn(),
            playlist_file,
            position_file,
            bt,
            bt_info: TrackInfo::default(),
            source: Source::Idle,
            play_once: opts.play_once,
            pending_storage: opts.initial_event,
            reload: opts.reload,
            status: opts.status,
            updater: opts.updater,
            queue: Arc::default(),
            queue_key: (0, 0),
            library: 0,
            played: 0,
            failures: 0,
            retry_at: Instant::now(),
            load: crate::stats::LoadMonitor::new(Duration::from_secs(30)),
            slack: Slack { left: MAX_SLACK, at: Instant::now() },
            f32buf: Vec::new(),
            pcm: Vec::new(),
        }
    }

    fn set_rds(&mut self, info: Option<&TrackInfo>) {
        let interval = Duration::from_secs(self.cfg.rds_update_interval.max(1) as u64);
        // Sanitize before cutting windows, so dropped characters don't make them short.
        let station = rds::sanitize(&self.cfg.station_name, usize::MAX);
        let text = match info {
            Some(i) => rds::sanitize(&rds::format(&self.cfg.rds_pattern, i), usize::MAX),
            None => station.clone(),
        };
        let ps_text = if self.cfg.rds_scroll_ps && info.is_some() && !text.is_empty() { &text } else { &station };
        self.ps = Scroller::new(ps_text, 8, self.cfg.rds_chars_jump, interval.max(rds::PS_MIN_INTERVAL));
        self.rt = Scroller::new(&text, 64, self.cfg.rds_chars_jump, interval);
        self.publish();
    }

    fn control_phone(&self, control: BtControl) {
        if let Some(bt) = &self.bt {
            let _ = bt.control.send(control);
        }
    }

    /// The phone's track, or the station name until it tells.
    fn set_bt_rds(&mut self) {
        let info = self.bt_info.clone();
        self.set_rds((info != TrackInfo::default()).then_some(&info));
    }

    /// Metadata of what the current source is playing.
    fn current_info(&self) -> Option<TrackInfo> {
        match self.source {
            Source::Bluetooth => Some(self.bt_info.clone()),
            Source::Storage => self.track.as_ref().map(|t| t.decoder.info().clone()),
            Source::Idle => None,
        }
    }

    fn publish(&mut self) {
        let Some(h) = self.status.clone() else { return };
        self.refresh_queue();
        let source = match self.source {
            Source::Idle => "idle",
            Source::Storage => "storage",
            Source::Bluetooth => "bluetooth",
        };
        let info = self.current_info().unwrap_or_default();
        // `paused` is about the stick: the phone, if it is the source, is playing.
        let paused = self.paused && self.source != Source::Bluetooth;
        crate::status::publish(&h, &self.cfg, source, paused, &info, &self.queue);
    }

    /// Rebuild the published queue if the playlist changed.
    fn refresh_queue(&mut self) {
        let key = (self.library, self.playlist.as_ref().map_or(0, |p| p.changes()));
        if key == self.queue_key {
            return;
        }
        self.queue_key = key;
        let mut q = crate::status::Queue { library: self.library, rev: self.queue.rev + 1, ..Default::default() };
        if let Some(p) = &self.playlist {
            q.files = p.files().clone();
            q.queue =
                (p.state().queue.iter()).filter_map(|f| q.files.binary_search(f).ok()).map(|i| i as u32).collect();
            q.pinned = p.state().pinned;
        }
        self.queue = Arc::new(q);
    }

    fn change_queue(&mut self, op: QueueOp) {
        let Some(pl) = &mut self.playlist else { return };
        if pl.apply(op) {
            self.paused = false;
            self.resume = None;
            self.open_current();
        }
        self.save_playlist();
    }

    fn load_library(&mut self, root: &Path, saved: Option<PlaylistState>) {
        let t = Instant::now();
        let files = playlist::scan(root, &self.cfg);
        log::info!("library: {} track(s) in {} ({:.1}s)", files.len(), root.display(), t.elapsed().as_secs_f32());
        let saved = saved.filter(|_| self.cfg.persistent_playlist && !self.play_once);
        self.library += 1;
        self.playlist = Some(Playlist::new(files, saved, self.cfg.shuffle, Rng::seeded()));
        self.root = Some(root.to_path_buf());
    }

    fn save_playlist(&self) {
        if let Some(p) = &self.playlist
            && !self.play_once
        {
            self.persister.save(&self.playlist_file, p.state());
        }
    }

    fn save_position(&self, sync: bool) {
        if self.play_once {
            return;
        }
        if let Some(t) = &self.track {
            let pos = Position { path: t.path.clone(), secs: t.position() };
            if sync {
                self.persister.save_now(&self.position_file, &pos);
            } else {
                self.persister.save(&self.position_file, &pos);
            }
        }
    }

    /// Open the playlist's current track, seeking to the saved position if it matches.
    fn open_current(&mut self) {
        self.track = None;
        let (Some(root), Some(pl)) = (&self.root, &self.playlist) else { return };
        let Some(rel) = pl.current().map(String::from) else { return };
        let path = root.join(&rel);
        match FileDecoder::open(&path) {
            Ok(mut decoder) => {
                let mut start_secs = 0.0;
                if let Some(pos) = self.resume.take()
                    && pos.path == rel
                    && pos.secs > 1.0
                {
                    match decoder.seek(pos.secs) {
                        Ok(at) => {
                            log::info!("resuming at {:.0}s", at);
                            start_secs = at;
                        }
                        Err(e) => log::warn!("cannot resume position: {e}"),
                    }
                }
                log::info!("playing {rel}");
                let info = decoder.info().clone();
                self.track = Some(Track { path: rel, decoder, start_secs, frames: 0 });
                self.failures = 0;
                if self.source == Source::Storage {
                    self.set_rds(Some(&info));
                }
                self.save_playlist();
                self.save_position(false);
            }
            Err(e) => {
                log::warn!("skipping {rel}: {e:#}");
                self.failures += 1;
            }
        }
    }

    fn next_track(&mut self) {
        self.track = None;
        let Some(pl) = &mut self.playlist else { return };
        if pl.advance().is_none() {
            return;
        }
        self.played += 1;
        self.open_current();
        self.publish();
    }

    fn previous_track(&mut self) {
        if let Some(t) = &mut self.track
            && t.position() > RESTART_THRESHOLD
        {
            match t.decoder.seek(0.0) {
                Ok(_) => {
                    t.start_secs = 0.0;
                    t.frames = 0;
                    return;
                }
                Err(e) => log::warn!("restart track: {e}"),
            }
        }
        if let Some(pl) = &mut self.playlist
            && pl.back().is_some()
        {
            self.open_current();
        }
    }

    fn handle(&mut self, ev: Event) {
        self.handle_event(ev);
        self.publish();
    }

    fn handle_event(&mut self, ev: Event) {
        match ev {
            Event::BtTrack(info) => {
                // Phones repeat unchanged metadata: restarting the scroll on
                // each update would keep the PS stuck on its first window.
                if info == self.bt_info {
                    return;
                }
                self.bt_info = info;
                if self.source == Source::Bluetooth {
                    self.set_bt_rds();
                }
            }
            Event::Command(cmd) => match cmd {
                // While the phone plays, the commands are for it. Once it is
                // paused the stick goes on, and they are for the stick.
                Command::Next if self.source == Source::Bluetooth => self.control_phone(BtControl::Next),
                Command::Previous if self.source == Source::Bluetooth => self.control_phone(BtControl::Previous),
                Command::Resume if self.source == Source::Bluetooth => self.control_phone(BtControl::Play),
                Command::Pause | Command::TogglePause if self.source == Source::Bluetooth => {
                    self.control_phone(BtControl::Pause)
                }
                Command::Next => self.next_track(),
                Command::Previous => self.previous_track(),
                Command::Queue(op) => self.change_queue(op),
                Command::Pause => self.paused = true,
                Command::Resume => self.paused = false,
                Command::TogglePause => self.paused = !self.paused,
                Command::Rescan => {
                    if let Some(root) = self.root.clone() {
                        self.save_position(true);
                        self.resume =
                            self.track.as_ref().map(|t| Position { path: t.path.clone(), secs: t.position() });
                        self.save_playlist();
                        // Not from the file: it is still being written.
                        let saved = self.playlist.as_ref().map(|p| p.state().clone());
                        self.load_library(&root, saved);
                        self.open_current();
                    }
                }
                Command::SetFrequency(f) => {
                    if let Err(e) = self.out.set_frequency(f) {
                        log::error!("set frequency {f}: {e}");
                    } else {
                        self.cfg.frequency = f;
                    }
                }
                Command::Reload => {
                    let new = (self.reload)(self.root.as_deref());
                    if new != self.cfg {
                        let rescan = new.shuffle != self.cfg.shuffle
                            || new.persistent_playlist != self.cfg.persistent_playlist
                            || new.file_formats != self.cfg.file_formats;
                        self.apply_config(new);
                        if rescan {
                            self.handle_event(Event::Command(Command::Rescan));
                        }
                    }
                }
                Command::CheckUpdate => self.update(updater::Job::Check),
                Command::InstallUpdate => self.update(updater::Job::Install),
                Command::Restart => STOP.store(true, Ordering::Relaxed),
                Command::Poweroff | Command::Reboot => {
                    self.shutdown();
                    let bin = if cmd == Command::Poweroff { "poweroff" } else { "reboot" };
                    if let Err(e) = std::process::Command::new(bin).status() {
                        log::error!("{bin}: {e}");
                    }
                }
            },
        }
    }

    fn update(&self, job: updater::Job) {
        match &self.updater {
            Some(tx) => {
                let _ = tx.send(job);
            }
            None => log::warn!("updates are not available: not started by mpradio-supervise"),
        }
    }

    fn poll_storage(&mut self) {
        let ev = self.pending_storage.take().or_else(|| self.storage.poll());
        match ev {
            Some(storage::Event::Mounted(root)) => {
                let cfg = (self.reload)(Some(&root));
                if cfg != self.cfg {
                    self.apply_config(cfg);
                }
                let saved = state::read_json(&self.playlist_file);
                self.load_library(&root, saved);
                if let Some(tx) = &self.updater {
                    let _ = tx.send(updater::Job::Stick(root));
                }
                if self.playlist.as_ref().is_some_and(|p| p.current().is_some()) {
                    self.open_current();
                } else {
                    self.next_track();
                }
                self.publish();
            }
            Some(storage::Event::Removed) => {
                self.save_position(true);
                self.track = None;
                self.playlist = None;
                self.library += 1;
                self.root = None;
                self.set_rds(None);
            }
            None => {}
        }
    }

    /// Apply a configuration read after start-up (the stick's file differs
    /// from the cached copy the radio started with).
    fn apply_config(&mut self, new: Config) {
        log::info!("configuration changed, applying");
        if new.button_gpio != self.cfg.button_gpio
            || new.bt_name != self.cfg.bt_name
            || new.bt_enabled != self.cfg.bt_enabled
        {
            log::warn!("button and Bluetooth settings take effect at the next restart");
        }
        let restart_tx = new.frequency != self.cfg.frequency
            || new.pi != self.cfg.pi
            || new.pty != self.cfg.pty
            || new.fm_extra_args != self.cfg.fm_extra_args;
        let processing = Settings::from_config(&new);
        self.storage_dsp = Dsp::new(RATE, new.storage_gain, new.treble_db, &processing);
        self.bt_dsp = Dsp::new(RATE, new.bt_gain, new.treble_db, &processing);
        self.cfg = new;
        if restart_tx && let Err(e) = self.out.reconfigure(&self.cfg) {
            log::error!("transmitter reconfiguration: {e}");
        }
        let info = self.current_info().filter(|i| *i != TrackInfo::default());
        self.set_rds(info.as_ref());
    }

    fn switch_source(&mut self, src: Source) {
        if src == self.source {
            return;
        }
        log::info!("source: {:?} -> {:?}", self.source, src);
        self.source = src;
        match src {
            Source::Bluetooth => self.set_bt_rds(),
            Source::Storage => {
                let info = self.track.as_ref().map(|t| t.decoder.info().clone());
                self.set_rds(info.as_ref());
            }
            Source::Idle => self.set_rds(None),
        }
    }

    /// Let the pipe to the transmitter drain to [`PIPE_LOW`].
    fn wait_for_room(&mut self) {
        let start = Instant::now();
        let mut deadline = None;
        while let Some(excess) = self.out.queued().and_then(|q| q.checked_sub(PIPE_LOW)).filter(|&e| e > 0) {
            let dt = Duration::from_secs_f64(excess as f64 / RATE as f64);
            // A dead transmitter never drains it: go on, and find out by writing.
            if Instant::now() >= *deadline.get_or_insert(start + dt + Duration::from_millis(100)) {
                break;
            }
            std::thread::sleep(dt.max(Duration::from_millis(2)));
        }
        self.load.add_blocked(start.elapsed());
    }

    /// Fill `self.pcm` with the next block from the phone. If it is late, wait
    /// as long as the transmitter can do without; only then play silence.
    fn bluetooth_block(&mut self) {
        self.wait_for_room();
        let Some(ring) = self.bt.as_ref().map(|b| b.ring.clone()) else { return };
        let start = Instant::now();
        loop {
            let queued = self.out.queued();
            self.slack.update(queued.is_some_and(|q| q < 64), Instant::now());
            if ring.pull(BLOCK_FRAMES, queued.unwrap_or(0), &mut self.pcm) {
                break;
            }
            if queued.is_none() || !ring.is_primed() || self.slack.left.is_zero() || STOP.load(Ordering::Relaxed) {
                ring.flush(BLOCK_FRAMES, &mut self.pcm);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.load.add_blocked(start.elapsed());
        self.bt_dsp.process_i16(&mut self.pcm);
    }

    /// Fill `self.pcm` with the next block from the storage source.
    fn storage_block(&mut self) {
        let Some(t) = &mut self.track else { return };
        self.f32buf.clear();
        match t.decoder.next_block(&mut self.f32buf) {
            Ok(true) => {
                t.frames += (self.f32buf.len() / CHANNELS) as u64;
                self.storage_dsp.process(&self.f32buf, &mut self.pcm);
            }
            Ok(false) => self.next_track(),
            Err(e) => {
                log::warn!("decode {}: {e:#}", t.path);
                self.next_track();
            }
        }
    }

    pub fn shutdown(&mut self) {
        self.save_position(true);
        if let Some(p) = &self.playlist
            && !self.play_once
        {
            self.persister.save_now(&self.playlist_file, p.state());
        }
    }

    pub fn run(&mut self) {
        let mut last_poll = Instant::now() - POLL_EVERY;
        let mut last_save = Instant::now();
        loop {
            if STOP.load(Ordering::Relaxed) {
                log::info!("stopping");
                self.shutdown();
                return;
            }
            while let Ok(ev) = self.rx.try_recv() {
                self.handle(ev);
            }
            let now = Instant::now();
            if now - last_poll >= POLL_EVERY {
                last_poll = now;
                self.poll_storage();
            }

            // A track failed to open (or the library just appeared): try the next one,
            // backing off once every file in the library has failed in a row.
            if self.track.is_none()
                && !self.paused
                && now >= self.retry_at
                && let Some(n) = self.playlist.as_ref().map(|p| p.len()).filter(|&n| n > 0)
            {
                self.next_track();
                if self.track.is_none() && self.failures >= n {
                    log::warn!("no playable track in the library, retrying in 10 s");
                    self.failures = 0;
                    self.retry_at = now + Duration::from_secs(10);
                }
            }

            let bt_active = self.bt.as_ref().is_some_and(|b| b.ring.is_active());
            let src = if bt_active {
                Source::Bluetooth
            } else if self.track.is_some() && !self.paused {
                Source::Storage
            } else {
                Source::Idle
            };
            self.switch_source(src);

            self.pcm.clear();
            match self.source {
                Source::Bluetooth => self.bluetooth_block(),
                Source::Storage => self.storage_block(),
                Source::Idle => self.wait_for_room(),
            }
            if self.play_once && self.playlist.as_ref().is_some_and(|p| p.is_empty() || self.played > p.len()) {
                // `--once`: every track has been played.
                self.shutdown();
                return;
            }
            if self.pcm.is_empty() {
                // Nothing decoded this round (track change, failure, idle).
                silence(&mut self.pcm, BLOCK_FRAMES);
            }

            let now = Instant::now();
            if let Some(ps) = self.ps.tick(now) {
                let ps = ps.to_string();
                self.out.set_ps(&ps);
            }
            if let Some(rt) = self.rt.tick(now) {
                let rt = rt.to_string();
                self.out.set_rt(&rt);
            }

            let t_write = Instant::now();
            let written = self.out.write(&self.pcm);
            self.load.add_blocked(t_write.elapsed());
            if let Some(report) = self.load.tick(self.out.child_pid()) {
                log::info!("{report}");
                if let Some(bt) = self.bt.as_ref().filter(|_| self.source == Source::Bluetooth) {
                    log::info!("{}", bt.ring.report());
                }
            }
            updater::HEALTHY_FRAMES.fetch_add((self.pcm.len() / CHANNELS) as u64, Ordering::Relaxed);
            if let Err(e) = written {
                updater::HEALTHY_FRAMES.store(0, Ordering::Relaxed);
                log::error!("output: {e}");
                if let Err(e) = self.out.recover() {
                    log::error!("output recovery failed: {e}");
                    std::thread::sleep(Duration::from_secs(1));
                }
            }

            if now - last_save >= SAVE_EVERY {
                last_save = now;
                if self.source == Source::Storage {
                    self.save_position(false);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    struct NoOutput;

    impl Output for NoOutput {
        fn write(&mut self, _: &[i16]) -> std::io::Result<()> {
            Ok(())
        }
        fn set_ps(&mut self, _: &str) {}
        fn set_rt(&mut self, _: &str) {}
    }

    fn engine() -> (Engine, Receiver<BtControl>) {
        let (control, sent) = channel();
        let opts = Options {
            data_dir: std::env::temp_dir().join(format!("mpradio-engine-{}", std::process::id())),
            play_once: true,
            initial_event: None,
            reload: Box::new(|_| Config::default()),
            status: None,
            updater: None,
        };
        let bt = BtLink { ring: Arc::new(BtRing::default()), control };
        let storage = Storage::fixed(std::env::temp_dir());
        (Engine::new(Config::default(), Box::new(NoOutput), channel().1, storage, Some(bt), opts), sent)
    }

    #[test]
    fn pause_goes_to_the_phone_while_it_plays() {
        let (mut e, sent) = engine();
        let toggle = || Event::Command(Command::TogglePause);
        e.switch_source(Source::Bluetooth);
        e.handle(toggle());
        assert_eq!(sent.try_recv(), Ok(BtControl::Pause));
        assert!(!e.paused, "the stick goes on when the phone stops");
        e.switch_source(Source::Storage);
        e.handle(toggle());
        assert!(e.paused && sent.try_recv().is_err());
    }

    #[test]
    fn pause_without_a_phone_is_the_sticks() {
        let (mut e, sent) = engine();
        e.switch_source(Source::Storage);
        e.handle(Event::Command(Command::TogglePause));
        assert!(e.paused);
        assert!(sent.try_recv().is_err());
        // A phone that comes and goes (say, a navigation prompt) does not undo it.
        e.switch_source(Source::Bluetooth);
        e.switch_source(Source::Idle);
        assert!(e.paused);
    }
}
