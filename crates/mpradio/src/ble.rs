//! Remote control over Bluetooth Low Energy: a GATT server registered with
//! BlueZ (`GattManager1`) plus an LE advertisement, so a phone can change
//! settings and control playback without pairing or installing anything
//! (a Web Bluetooth page is enough).
//!
//! Service `5e6d7000-0b5e-4c2a-9d1f-6d7072616469`:
//!
//! | char   | uuid      | access       | payload                                             |
//! |--------|-----------|--------------|-----------------------------------------------------|
//! | config | `...7001` | read, write  | read: JSON of the editable settings; write: `key=value` lines |
//! | ctl    | `...7002` | write        | a control command (`next`, `toggle`, ...) or `reset` |
//! | status | `...7003` | read, notify | JSON: source, paused, title, artist, frequency, queue revision, result, version, update |
//! | tracks | `...7004` | read, write  | queue, search and playlists: see [`crate::library`]         |
//! | update | `...7005` | read, write  | receives an update file, see [`Upload`]              |
//!
//! Settings written here go to `/data/mpradio/mpradio.conf`, which overrides
//! the file on the USB stick, and are applied at once (`Command::Reload`).
//! `reset` deletes that file. Only the keys in [`SETTINGS`] are accepted.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use zbus::blocking::Connection;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::{fdo, interface};

use crate::config::Config;
use crate::engine::{Command, Event};
use crate::library::Remote;
use crate::status::{Handle, Snapshot};
use crate::updater::{Job, Upload};

pub const SERVICE_UUID: &str = "5e6d7000-0b5e-4c2a-9d1f-6d7072616469";
const CONFIG_UUID: &str = "5e6d7001-0b5e-4c2a-9d1f-6d7072616469";
const CTL_UUID: &str = "5e6d7002-0b5e-4c2a-9d1f-6d7072616469";
const STATUS_UUID: &str = "5e6d7003-0b5e-4c2a-9d1f-6d7072616469";
const UPDATE_UUID: &str = "5e6d7005-0b5e-4c2a-9d1f-6d7072616469";
const TRACKS_UUID: &str = "5e6d7004-0b5e-4c2a-9d1f-6d7072616469";

const APP_PATH: &str = "/org/mpradio/ble";
const SERVICE_PATH: &str = "/org/mpradio/ble/service0";
const CONFIG_PATH: &str = "/org/mpradio/ble/service0/config";
const CTL_PATH: &str = "/org/mpradio/ble/service0/ctl";
const STATUS_PATH: &str = "/org/mpradio/ble/service0/status";
// Sorts after the others, which keep the handles they had before it existed.
const UPDATE_PATH: &str = "/org/mpradio/ble/service0/update";
// "x_": it came after `update`, so it must sort after it.
const TRACKS_PATH: &str = "/org/mpradio/ble/service0/x_tracks";
const ADV_PATH: &str = "/org/mpradio/ble_adv";

const BLUEZ: &str = "org.bluez";

// Fixed ATT handles. Without them BlueZ numbers the characteristics in the
// order D-Bus lists them, which changes at every start: a bonded phone keeps
// the old table in its GATT cache and reads the wrong attribute.
// Layout: service, then declaration + value per characteristic (+ CCC for status).
const SERVICE_HANDLE: u16 = 0x0080;
const CONFIG_HANDLE: u16 = 0x0082;
const CTL_HANDLE: u16 = 0x0084;
const STATUS_HANDLE: u16 = 0x0086;
// 0x0087 is the status CCC, 0x0088 this one's declaration.
const UPDATE_HANDLE: u16 = 0x0089;
const TRACKS_HANDLE: u16 = 0x008b;

#[derive(Debug, Clone, Copy)]
enum Kind {
    Num(f32, f32),
    Int(u32, u32),
    Bool,
    Text(usize),
}

/// What the remote may change: (section, key as written in the file, kind).
/// Deliberately not `fmExtraArgs` (raw transmitter arguments) nor the
/// Bluetooth and button settings.
const SETTINGS: &[(&str, &str, Kind)] = &[
    ("PIRATERADIO", "frequency", Kind::Num(76.0, 108.0)),
    ("PIRATERADIO", "btGain", Kind::Num(0.0, 4.0)),
    ("PIRATERADIO", "storageGain", Kind::Num(0.0, 4.0)),
    ("PIRATERADIO", "treble", Kind::Num(-20.0, 20.0)),
    ("PROCESSING", "limiter", Kind::Bool),
    ("PROCESSING", "agc", Kind::Bool),
    ("PLAYLIST", "shuffle", Kind::Bool),
    ("PLAYLIST", "persistentPlaylist", Kind::Bool),
    ("PLAYLIST", "resumePlayback", Kind::Bool),
    ("PLAYLIST", "fileFormat", Kind::Text(32)),
    ("RDS", "stationName", Kind::Text(8)),
    ("RDS", "rdsPattern", Kind::Text(64)),
    ("RDS", "updateInterval", Kind::Int(1, 60)),
    ("RDS", "charsJump", Kind::Int(1, 8)),
    ("RDS", "scrollPs", Kind::Bool),
    ("RDS", "pty", Kind::Int(0, 31)),
    ("UPDATE", "checkUpdates", Kind::Bool),
];

/// Validate one `key=value` line: returns (section, canonical key, value).
fn validate(line: &str) -> Result<(&'static str, &'static str, String), String> {
    let (key, value) = line.split_once('=').ok_or_else(|| format!("expected key=value, got {line:?}"))?;
    let (key, value) = (key.trim(), value.trim());
    let &(section, canonical, kind) = SETTINGS
        .iter()
        .find(|(_, k, _)| k.eq_ignore_ascii_case(key))
        .ok_or_else(|| format!("{key}: not a remote setting"))?;
    // Characters that would change the meaning of the INI file.
    if value.chars().any(|c| c.is_control() || matches!(c, ';' | '#' | '[' | ']' | '"')) {
        return Err(format!("{canonical}: invalid characters"));
    }
    let value = match kind {
        Kind::Num(lo, hi) => {
            let v: f32 = value.parse().map_err(|_| format!("{canonical}: not a number"))?;
            if !(lo..=hi).contains(&v) {
                return Err(format!("{canonical}: {v} outside {lo}..{hi}"));
            }
            value.to_string()
        }
        Kind::Int(lo, hi) => {
            let v: u32 = value.parse().map_err(|_| format!("{canonical}: not a whole number"))?;
            if !(lo..=hi).contains(&v) {
                return Err(format!("{canonical}: {v} outside {lo}..{hi}"));
            }
            v.to_string()
        }
        Kind::Bool => match value.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => "true".into(),
            "0" | "false" | "no" | "off" => "false".into(),
            _ => return Err(format!("{canonical}: not true/false")),
        },
        Kind::Text(max) => {
            if value.chars().count() > max {
                return Err(format!("{canonical}: longer than {max} characters"));
            }
            value.to_string()
        }
    };
    // Last word to the real parser, so the radio accepts what we store.
    Config::default().set(section, &canonical.to_ascii_lowercase(), &value).map_err(|e| format!("{canonical}: {e}"))?;
    Ok((section, canonical, value))
}

/// Merge `changes` into an INI document, keeping every other line's meaning.
fn merge_overrides(text: &str, changes: &[(&str, &str, String)]) -> String {
    let mut entries: Vec<(String, String, String)> = Vec::new();
    let mut section = String::new();
    for raw in text.lines() {
        let line = raw.split(';').next().unwrap_or("").trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(s) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = s.trim().to_ascii_uppercase();
        } else if let Some((k, v)) = line.split_once('=') {
            entries.push((section.clone(), k.trim().to_string(), v.trim().to_string()));
        }
    }
    for (sec, key, value) in changes {
        match entries.iter_mut().find(|(s, k, _)| s == sec && k.eq_ignore_ascii_case(key)) {
            Some(e) => e.2 = value.clone(),
            None => entries.push((sec.to_string(), key.to_string(), value.clone())),
        }
    }
    let mut sections: Vec<&str> = Vec::new();
    for (s, _, _) in &entries {
        if !sections.contains(&s.as_str()) {
            sections.push(s);
        }
    }
    let mut out = String::from("# Written by the mpradio BLE remote; overrides the USB stick.\n");
    for s in sections {
        out.push_str(&format!("\n[{s}]\n"));
        for (_, k, v) in entries.iter().filter(|(es, _, _)| es == s) {
            out.push_str(&format!("{k}={v}\n"));
        }
    }
    out
}

/// f32 settings as the user wrote them (105.7, not 105.69999694824219).
fn round(x: f32) -> f64 {
    (x as f64 * 100.0).round() / 100.0
}

fn config_json(cfg: &Config) -> Vec<u8> {
    let formats = if cfg.file_formats.is_empty() { "all".to_string() } else { cfg.file_formats.join(",") };
    serde_json::json!({
        "frequency": round(cfg.frequency),
        "btGain": round(cfg.bt_gain),
        "storageGain": round(cfg.storage_gain),
        "treble": round(cfg.treble_db),
        "limiter": cfg.limiter,
        "agc": cfg.agc,
        "shuffle": cfg.shuffle,
        "persistentPlaylist": cfg.persistent_playlist,
        "resumePlayback": cfg.resume_playback,
        "fileFormat": formats,
        "stationName": cfg.station_name,
        "rdsPattern": cfg.rds_pattern,
        "updateInterval": cfg.rds_update_interval,
        "charsJump": cfg.rds_chars_jump,
        "scrollPs": cfg.rds_scroll_ps,
        "pty": cfg.pty,
        "checkUpdates": cfg.update_check,
    })
    .to_string()
    .into_bytes()
}

fn status_json(s: &Snapshot, result: &str) -> Vec<u8> {
    let cut = |o: &Option<String>| o.as_deref().unwrap_or("").chars().take(64).collect::<String>();
    serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "update": {
            "state": s.update.state,
            "version": s.update.version,
            "error": s.update.error.chars().take(80).collect::<String>(),
        },
        "source": s.source,
        "paused": s.paused,
        "title": cut(&s.track.title),
        "artist": cut(&s.track.artist),
        "frequency": round(s.cfg.frequency),
        "queue": s.queue.rev,
        "result": result,
    })
    .to_string()
    .into_bytes()
}

/// State shared by the D-Bus objects (called on zbus's thread) and the BLE thread.
struct Shared {
    status: Handle,
    events: Sender<Event>,
    overrides: PathBuf,
    /// Outcome of the last write, shown by the app.
    result: Mutex<String>,
    updater: Option<Sender<Job>>,
    upload: Mutex<Upload>,
    tracks: Mutex<Remote>,
    /// Reply to the last request on the tracks characteristic.
    reply: Mutex<Vec<u8>>,
}

impl Shared {
    fn snapshot(&self) -> Snapshot {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }

    fn send(&self, cmd: Command) -> Result<(), String> {
        self.events.send(Event::Command(cmd)).map_err(|_| "radio not running".to_string())
    }

    fn apply_settings(&self, text: &str) -> Result<String, String> {
        let changes = text.lines().filter(|l| !l.trim().is_empty()).map(validate).collect::<Result<Vec<_>, _>>()?;
        if changes.is_empty() {
            return Err("no settings given".into());
        }
        let old = std::fs::read_to_string(&self.overrides).unwrap_or_default();
        let new = merge_overrides(&old, &changes);
        crate::state::write_atomic(&self.overrides, new.as_bytes()).map_err(|e| format!("save: {e}"))?;
        self.send(Command::Reload)?;
        let keys: Vec<&str> = changes.iter().map(|(_, k, _)| *k).collect();
        Ok(format!("saved {}", keys.join(", ")))
    }

    /// A piece of an update file.
    fn receive(&self, message: &[u8]) -> Result<(), String> {
        let mut upload = self.upload.lock().map_err(|_| "internal error")?;
        let Some(updater) = &self.updater else {
            upload.reject("updates are not available");
            return Ok(());
        };
        // A new attempt: the phone must not take the last one's error for its own.
        if message.starts_with(&[0xff; 4])
            && let Ok(mut s) = self.status.lock()
            && s.update.state == "error"
        {
            s.update = Default::default();
            s.serial += 1;
        }
        if let Some(file) = upload.receive(message) {
            updater.send(Job::File(file)).map_err(|_| "updater not running")?;
        }
        Ok(())
    }

    /// Answer a request about tracks; the phone reads the reply next.
    fn tracks_request(&self, request: &[u8]) -> Result<(), String> {
        let queue = self.snapshot().queue;
        let mut tracks = self.tracks.lock().map_err(|_| "internal error")?;
        let (reply, op) = tracks.handle(request, &queue);
        if let Some(op) = op {
            self.send(Command::Queue(op))?;
        }
        *self.reply.lock().map_err(|_| "internal error")? = reply;
        Ok(())
    }

    fn command(&self, text: &str) -> Result<String, String> {
        let text = text.trim();
        if text.eq_ignore_ascii_case("reset") {
            match std::fs::remove_file(&self.overrides) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("reset: {e}")),
            }
            self.send(Command::Reload)?;
            return Ok("settings reset to the USB stick's".into());
        }
        let cmd = crate::control::parse(text).ok_or_else(|| format!("unknown command {text:?}"))?;
        self.send(cmd)?;
        Ok("ok".into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Role {
    Config,
    Ctl,
    Status,
    Update,
    Tracks,
}

/// The characteristics: (object path, role, UUID, value handle, flags).
/// BlueZ adds them in the order `GetManagedObjects` lists them and puts the
/// status CCC descriptor in the service's first free handle, so the order
/// matters: listed out of order, the CCC lands on a slot a later
/// characteristic overwrites, and phones see no way to subscribe.
const CHARACTERISTICS: [(&str, Role, &str, u16, &[&str]); 5] = [
    (CONFIG_PATH, Role::Config, CONFIG_UUID, CONFIG_HANDLE, &["read", "write"]),
    (CTL_PATH, Role::Ctl, CTL_UUID, CTL_HANDLE, &["write"]),
    (STATUS_PATH, Role::Status, STATUS_UUID, STATUS_HANDLE, &["read", "notify"]),
    (UPDATE_PATH, Role::Update, UPDATE_UUID, UPDATE_HANDLE, &["read", "write", "write-without-response"]),
    (TRACKS_PATH, Role::Tracks, TRACKS_UUID, TRACKS_HANDLE, &["read", "write"]),
];

type Properties = HashMap<String, OwnedValue>;
type ManagedObjects = BTreeMap<SortedPath, HashMap<String, Properties>>;

/// An object path that sorts by its text, so a `BTreeMap` of them is sent
/// in a fixed order (`OwnedObjectPath` is not `Ord`).
#[derive(Debug, PartialEq, Eq)]
struct SortedPath(OwnedObjectPath);

impl Ord for SortedPath {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.as_str().cmp(other.0.as_str())
    }
}

impl PartialOrd for SortedPath {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl serde::Serialize for SortedPath {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}

impl zbus::zvariant::Type for SortedPath {
    const SIGNATURE: &'static zbus::zvariant::Signature = OwnedObjectPath::SIGNATURE;
}

/// `GetManagedObjects` reply for the GATT application, in a fixed order
/// (paths sort as service, config, ctl, status, update, tracks).
fn managed_objects() -> zbus::Result<ManagedObjects> {
    let path = |p: &'static str| SortedPath(ObjectPath::from_static_str_unchecked(p).into());
    let value = |v: Value<'_>| OwnedValue::try_from(v).map_err(zbus::Error::from);
    let mut objects = BTreeMap::new();
    let service: Properties = [
        ("UUID".to_string(), value(SERVICE_UUID.into())?),
        ("Primary".to_string(), value(true.into())?),
        ("Handle".to_string(), value(SERVICE_HANDLE.into())?),
    ]
    .into();
    objects.insert(path(SERVICE_PATH), [("org.bluez.GattService1".to_string(), service)].into());
    for (p, _, uuid, handle, flags) in CHARACTERISTICS {
        let chr: Properties = [
            ("UUID".to_string(), value(uuid.into())?),
            ("Service".to_string(), value(ObjectPath::from_static_str_unchecked(SERVICE_PATH).into())?),
            ("Flags".to_string(), value(flags.to_vec().into())?),
            ("Handle".to_string(), value(handle.into())?),
        ]
        .into();
        objects.insert(path(p), [("org.bluez.GattCharacteristic1".to_string(), chr)].into());
    }
    Ok(objects)
}

/// org.freedesktop.DBus.ObjectManager for the application root (zbus's own
/// lists the objects in hash order, which BlueZ would follow).
struct Application;

#[interface(name = "org.freedesktop.DBus.ObjectManager")]
impl Application {
    fn get_managed_objects(&self) -> fdo::Result<ManagedObjects> {
        managed_objects().map_err(|e| fdo::Error::Failed(e.to_string()))
    }
}

/// org.bluez.GattCharacteristic1
struct Characteristic {
    role: Role,
    uuid: &'static str,
    /// ATT handle of the value.
    handle: u16,
    flags: &'static [&'static str],
    shared: Arc<Shared>,
    /// Last value notified (status only).
    value: Vec<u8>,
}

fn offset(options: &HashMap<String, OwnedValue>) -> usize {
    options.get("offset").and_then(|v| u16::try_from(v).ok()).unwrap_or(0) as usize
}

#[interface(name = "org.bluez.GattCharacteristic1")]
impl Characteristic {
    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        self.uuid.into()
    }

    #[zbus(property)]
    fn handle(&self) -> u16 {
        self.handle
    }

    #[zbus(property)]
    fn set_handle(&mut self, handle: u16) {
        self.handle = handle;
    }

    #[zbus(property)]
    fn service(&self) -> OwnedObjectPath {
        ObjectPath::from_static_str_unchecked(SERVICE_PATH).into()
    }

    #[zbus(property)]
    fn flags(&self) -> Vec<String> {
        self.flags.iter().map(|s| s.to_string()).collect()
    }

    #[zbus(property)]
    fn value(&self) -> Vec<u8> {
        self.value.clone()
    }

    /// Long values are read in pieces: BlueZ passes the offset of each.
    fn read_value(&self, options: HashMap<String, OwnedValue>) -> Vec<u8> {
        let data = match self.role {
            Role::Config => config_json(&self.shared.snapshot().cfg),
            Role::Status => {
                let result = self.shared.result.lock().map(|r| r.clone()).unwrap_or_default();
                status_json(&self.shared.snapshot(), &result)
            }
            Role::Update => self.shared.upload.lock().map(|u| u.reply()).unwrap_or_default(),
            Role::Tracks => self.shared.reply.lock().map(|r| r.clone()).unwrap_or_default(),
            Role::Ctl => Vec::new(),
        };
        let offset = offset(&options);
        log::debug!("ble: read {:?} at {offset} of {} bytes", self.role, data.len());
        data.get(offset..).unwrap_or_default().to_vec()
    }

    fn write_value(&self, value: Vec<u8>, options: HashMap<String, OwnedValue>) -> fdo::Result<()> {
        if offset(&options) != 0 {
            return Err(fdo::Error::NotSupported("long writes are not supported".into()));
        }
        if self.role == Role::Update {
            return self.shared.receive(&value).map_err(fdo::Error::Failed);
        }
        let text = String::from_utf8_lossy(&value);
        if self.role == Role::Tracks {
            // Errors are in the reply; not a "last result" for every phone.
            log::debug!("ble: tracks {text}");
            return self.shared.tracks_request(&value).map_err(fdo::Error::Failed);
        }
        let result = match self.role {
            Role::Config => self.shared.apply_settings(&text),
            Role::Ctl => self.shared.command(&text),
            Role::Status | Role::Update | Role::Tracks => Err("read-only".into()),
        };
        let shown = match &result {
            Ok(m) => m.clone(),
            Err(e) => format!("error: {e}"),
        };
        log::info!("ble: {:?} {:?}: {shown}", self.role, text.trim());
        if let Ok(mut r) = self.shared.result.lock() {
            *r = shown;
        }
        result.map(|_| ()).map_err(fdo::Error::Failed)
    }

    fn start_notify(&self) {}

    fn stop_notify(&self) {}
}

/// org.bluez.GattService1
struct Service;

#[interface(name = "org.bluez.GattService1")]
impl Service {
    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        SERVICE_UUID.into()
    }

    #[zbus(property)]
    fn primary(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn handle(&self) -> u16 {
        SERVICE_HANDLE
    }
}

/// org.bluez.LEAdvertisement1: lets phones find the radio by service UUID.
struct Advertisement {
    name: String,
}

#[interface(name = "org.bluez.LEAdvertisement1")]
impl Advertisement {
    #[zbus(property, name = "Type")]
    fn kind(&self) -> String {
        "peripheral".into()
    }

    #[zbus(property, name = "ServiceUUIDs")]
    fn service_uuids(&self) -> Vec<String> {
        vec![SERVICE_UUID.into()]
    }

    #[zbus(property)]
    fn local_name(&self) -> String {
        self.name.clone()
    }

    fn release(&self) {}
}

/// Start the BLE thread; like the A2DP side it retries until an adapter shows up.
pub fn start(name: &str, events: Sender<Event>, status: Handle, data_dir: PathBuf, updater: Option<Sender<Job>>) {
    // A 128-bit UUID and the flags leave 9 bytes of the 31-byte advertisement for the name.
    let name: String = name.chars().filter(char::is_ascii).take(7).collect();
    let shared = Arc::new(Shared {
        status,
        events,
        overrides: data_dir.join("mpradio.conf"),
        result: Mutex::new(String::new()),
        updater,
        upload: Mutex::default(),
        tracks: Mutex::new(Remote::open(data_dir.join("playlists.json"))),
        reply: Mutex::new(Vec::new()),
    });
    let spawned = std::thread::Builder::new().name("ble".into()).spawn(move || {
        let mut last_error = String::new();
        loop {
            if let Err(e) = run(&name, &shared) {
                let msg = format!("{e:#}");
                if msg != last_error {
                    log::warn!("ble: {msg} (retrying every 5 s)");
                    last_error = msg;
                }
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    });
    if let Err(e) = spawned {
        log::error!("ble: cannot start thread: {e}");
    }
}

fn bluez_owner(conn: &Connection) -> Result<String> {
    let reply = conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetNameOwner",
        &(BLUEZ,),
    )?;
    Ok(reply.body().deserialize()?)
}

fn run(name: &str, shared: &Arc<Shared>) -> Result<()> {
    // A fresh connection each time: our objects go away with the old one.
    let conn = Connection::system().context("D-Bus system bus")?;
    let adapter = crate::bt::dbus::find_adapter(&conn)?.ok_or_else(|| anyhow!("no Bluetooth adapter"))?;
    let owner = bluez_owner(&conn)?;

    let os = conn.object_server();
    os.at(APP_PATH, Application)?;
    os.at(SERVICE_PATH, Service)?;
    for (path, role, uuid, handle, flags) in CHARACTERISTICS {
        os.at(path, Characteristic { role, uuid, handle, flags, shared: shared.clone(), value: Vec::new() })?;
    }
    os.at(ADV_PATH, Advertisement { name: name.to_string() })?;

    let no_options: HashMap<&str, Value<'_>> = HashMap::new();
    conn.call_method(
        Some(BLUEZ),
        adapter.as_str(),
        Some("org.bluez.GattManager1"),
        "RegisterApplication",
        &(ObjectPath::try_from(APP_PATH)?, &no_options),
    )
    .context("RegisterApplication")?;
    conn.call_method(
        Some(BLUEZ),
        adapter.as_str(),
        Some("org.bluez.LEAdvertisingManager1"),
        "RegisterAdvertisement",
        &(ObjectPath::try_from(ADV_PATH)?, &no_options),
    )
    .context("RegisterAdvertisement (does the adapter support Bluetooth LE?)")?;
    log::info!("ble: remote control ready on {adapter}, advertising {name:?}");

    // Notify the status characteristic when the radio or the last result changes.
    let status = os.interface::<_, Characteristic>(STATUS_PATH)?;
    let mut seen = (u64::MAX, String::new());
    let mut checked = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let snap = shared.snapshot();
        let result = shared.result.lock().map(|r| r.clone()).unwrap_or_default();
        if (snap.serial, &result) != (seen.0, &seen.1) {
            status.get_mut().value = status_json(&snap, &result);
            zbus::block_on(status.get().value_changed(status.signal_emitter()))?;
            seen = (snap.serial, result);
        }
        if checked.elapsed() >= Duration::from_secs(5) {
            checked = Instant::now();
            if bluez_owner(&conn).ok().as_deref() != Some(owner.as_str()) {
                return Err(anyhow!("bluetoothd restarted"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_remote_settings() {
        assert_eq!(validate("frequency = 98.5"), Ok(("PIRATERADIO", "frequency", "98.5".into())));
        assert_eq!(validate("STATIONNAME=Morro"), Ok(("RDS", "stationName", "Morro".into())));
        assert_eq!(validate("shuffle=off"), Ok(("PLAYLIST", "shuffle", "false".into())));
        assert!(validate("frequency=120").is_err());
        assert!(validate("frequency=abc").is_err());
        assert!(validate("fmExtraArgs=--evil").is_err(), "raw transmitter args are not remote settings");
        assert!(validate("stationName=toolongname").is_err());
        assert!(validate("rdsPattern=a;b").is_err());
        assert!(validate("rdsPattern=a\n[RDS]").is_err());
        assert!(validate("pty=32").is_err());
        assert!(validate("frequency").is_err());
    }

    #[test]
    fn merges_overrides() {
        let old = "[RDS]\nstationName=Old ; comment\n\n[PIRATERADIO]\nfrequency=100\n";
        let changes = vec![("PIRATERADIO", "frequency", "98.5".to_string()), ("PLAYLIST", "shuffle", "false".into())];
        let new = merge_overrides(old, &changes);
        let mut cfg = Config::default();
        assert!(cfg.merge_ini(&new).is_empty());
        assert_eq!(cfg.frequency, 98.5);
        assert_eq!(cfg.station_name, "Old");
        assert!(!cfg.shuffle);
        assert_eq!(new.matches("frequency").count(), 1);
    }

    #[test]
    fn gatt_objects_are_listed_in_handle_order() {
        let objects = managed_objects().unwrap();
        let paths: Vec<&str> = objects.keys().map(|p| p.0.as_str()).collect();
        assert_eq!(paths, [SERVICE_PATH, CONFIG_PATH, CTL_PATH, STATUS_PATH, UPDATE_PATH, TRACKS_PATH]);
        let handles: Vec<u16> =
            objects.values().map(|ifaces| u16::try_from(&ifaces.values().next().unwrap()["Handle"]).unwrap()).collect();
        assert_eq!(handles, [SERVICE_HANDLE, CONFIG_HANDLE, CTL_HANDLE, STATUS_HANDLE, UPDATE_HANDLE, TRACKS_HANDLE]);
    }

    #[test]
    fn json_fits_and_parses() {
        let cfg = config_json(&Config::default());
        let v: serde_json::Value = serde_json::from_slice(&cfg).unwrap();
        assert_eq!(v["frequency"], 107.0);
        let cfg = Config { frequency: 105.7, ..Default::default() };
        assert!(String::from_utf8(config_json(&cfg)).unwrap().contains("\"frequency\":105.7,"));
        let status = status_json(&Snapshot { source: "storage", ..Default::default() }, "ok");
        assert!(status.len() < 512);
    }
}
