//! Bluetooth A2DP sink, talking to BlueZ (`bluetoothd`) over D-Bus.
//!
//! No bluez-alsa, no PulseAudio/PipeWire: mpradio registers its own SBC sink
//! endpoint, acquires the transport's L2CAP socket when the phone starts
//! streaming, and decodes the SBC frames itself (crate `sbc`).

mod a2dp;
pub(crate) mod dbus;
pub mod ring;
mod sdp;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use crate::audio::TrackInfo;
use crate::config::Config;
use crate::engine::{BtControl, BtLink, Event};
use ring::BtRing;

const AGENT_PATH: &str = "/org/mpradio/agent";
const ENDPOINT_PATH: &str = "/org/mpradio/a2dp_sbc_sink";
/// How often to read the track from BlueZ while a phone is connected, in case
/// the signal announcing it was missed.
const TRACK_POLL_EVERY: Duration = Duration::from_secs(3);

/// How late the audio is heard, as told to the phone: our buffer, and PiFmAdv's
/// DMA ring (281 ms) and input block (18 ms).
const DELAY_MS: u16 = ring::TARGET_MS as u16 + 300;

/// Messages handled by the Bluetooth thread.
#[derive(Debug)]
pub(crate) enum Msg {
    /// BlueZ configured our endpoint for a transport (codec configuration bytes).
    Configured(OwnedObjectPath, Vec<u8>),
    Cleared(OwnedObjectPath),
    /// A `PropertiesChanged` signal: (object path, interface, changed properties).
    Changed(String, String, HashMap<String, OwnedValue>),
    /// bluetoothd went away or the adapter disappeared: start over.
    Restart(&'static str),
    Control(BtControl),
    /// A transport reader thread ended.
    ReaderDone(OwnedObjectPath),
    /// The agent accepted a device: mark it trusted so it reconnects freely.
    Trust(OwnedObjectPath),
}

/// Start the Bluetooth thread. It keeps retrying until an adapter shows up,
/// so a USB dongle plugged in later works too.
pub fn start(cfg: &Config, events: Sender<Event>) -> Option<BtLink> {
    let ring = Arc::new(BtRing::default());
    let (control_tx, control_rx) = channel();
    let name = cfg.bt_name.clone();
    let r = ring.clone();
    std::thread::Builder::new()
        .name("bluetooth".into())
        .spawn(move || {
            // Log each distinct failure once: no dongle yet is a normal state.
            let mut last_error = String::new();
            loop {
                match run(&name, &r, &events, &control_rx) {
                    Ok(()) => return,
                    Err(e) => {
                        let msg = format!("{e:#}");
                        if msg != last_error {
                            log::warn!("bluetooth: {msg} (retrying every 3 s)");
                            last_error = msg;
                        }
                    }
                }
                r.clear();
                std::thread::sleep(Duration::from_secs(3));
            }
        })
        .ok()?;
    Some(BtLink { ring, control: control_tx })
}

struct Transport {
    path: OwnedObjectPath,
    stop: Arc<AtomicBool>,
    reading: bool,
}

/// Is `path` the object `device` or one below it (its player, its transports)?
fn belongs_to(path: &str, device: &str) -> bool {
    path.strip_prefix(device).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The device a transport is of: `.../dev_X/fd0`, or `.../dev_X/sep1/fd0`
/// when the radio started the connection.
fn device_of(transport: &str) -> &str {
    let Some(start) = transport.find("/dev_") else { return transport };
    let end = transport[start + 1..].find('/').map_or(transport.len(), |i| start + 1 + i);
    &transport[..end]
}

/// What the phone is playing. Several devices may be connected at once (the
/// remote's Bluetooth LE link often shows up as a device of its own): only the
/// one sending the audio counts.
struct NowPlaying {
    events: Sender<Event>,
    /// The device whose audio transport was configured last.
    device: Option<String>,
    player: Option<String>,
    track: TrackInfo,
    /// Already checked that BlueZ has this phone's service records.
    records_checked: bool,
}

/// Without the phone's service records BlueZ makes no player for it: get them
/// (see [`sdp`]), then connect AVRCP again so that it does. The audio goes on.
fn repair_player(conn: &Connection, adapter: &str, device: &str) -> Result<()> {
    let (Some(local), Some(remote)) =
        (dbus::address(conn, adapter, "org.bluez.Adapter1"), dbus::address(conn, device, "org.bluez.Device1"))
    else {
        return Ok(());
    };
    if sdp::known(&local, &remote) {
        return Ok(());
    }
    let n = sdp::fetch(&local, &remote)?;
    log::info!("bluetooth: read {n} service records from the phone, reconnecting its player");
    let _ = dbus::avrcp(conn, device, "DisconnectProfile");
    std::thread::sleep(Duration::from_secs(1));
    dbus::avrcp(conn, device, "ConnectProfile").context("connect the player")
}

impl NowPlaying {
    fn set_track(&mut self, track: TrackInfo) {
        if track == self.track {
            return;
        }
        if track != TrackInfo::default() {
            log::info!("bluetooth: now playing {:?} - {:?}", track.artist, track.title);
        }
        self.track = track.clone();
        let _ = self.events.send(Event::BtTrack(track));
    }

    fn forget(&mut self) {
        self.player = None;
        self.set_track(TrackInfo::default());
    }

    /// A transport was configured: its device is the source from now on.
    fn device_configured(&mut self, transport: &str) {
        let device = device_of(transport);
        // The player may have come first: keep it if it is this device's.
        if !self.player.as_deref().is_some_and(|p| belongs_to(p, device)) {
            self.forget();
        }
        self.device = Some(device.to_string());
        self.records_checked = false;
    }

    fn player_changed(&mut self, path: &str, track: Option<TrackInfo>) {
        if self.device.as_deref().is_some_and(|d| !belongs_to(path, d)) {
            return;
        }
        self.player = Some(path.to_string());
        if let Some(track) = track {
            self.set_track(track);
        }
    }

    fn device_disconnected(&mut self, path: &str) {
        if self.device.as_deref() == Some(path) {
            self.device = None;
            self.forget();
        } else if self.player.as_deref().is_some_and(|p| belongs_to(p, path)) {
            self.forget();
        }
    }

    /// Ask BlueZ, rather than wait for it to tell.
    fn poll(&mut self, conn: &Connection) {
        let Some(device) = &self.device else { return };
        if let Some(player) = dbus::active_player(conn, device) {
            self.player = Some(player);
        }
        if let Some(track) = self.player.as_deref().and_then(|p| dbus::track(conn, p)) {
            self.set_track(track);
        }
    }

    /// No player some time after the phone connected: find out why, once.
    fn check_records(&mut self, conn: &Connection, adapter: &str) {
        let Some(device) = self.device.clone().filter(|_| self.player.is_none() && !self.records_checked) else {
            return;
        };
        self.records_checked = true;
        let (conn, adapter) = (conn.clone(), adapter.to_string());
        // On its own thread: it waits for the phone.
        let spawned = std::thread::Builder::new().name("bt-records".into()).spawn(move || {
            if let Err(e) = repair_player(&conn, &adapter, &device) {
                log::warn!("bluetooth: no track titles from {device}: {e:#}");
            }
        });
        if let Err(e) = spawned {
            log::warn!("bluetooth: cannot start thread: {e}");
        }
    }
}

fn run(name: &str, ring: &Arc<BtRing>, events: &Sender<Event>, control_rx: &Receiver<BtControl>) -> Result<()> {
    let conn = Connection::system().context("D-Bus system bus")?;
    let adapter = dbus::find_adapter(&conn)?.ok_or_else(|| anyhow!("no Bluetooth adapter"))?;
    log::info!("bluetooth: using adapter {adapter}");
    dbus::setup_adapter(&conn, &adapter, name)?;

    let (tx, rx) = channel::<Msg>();
    conn.object_server().at(AGENT_PATH, dbus::Agent { tx: tx.clone() })?;
    conn.object_server().at(ENDPOINT_PATH, dbus::Endpoint { tx: tx.clone() })?;
    dbus::register_agent(&conn, AGENT_PATH)?;
    dbus::register_endpoint(&conn, &adapter, ENDPOINT_PATH)?;
    dbus::spawn_signal_listener(&conn, &adapter, tx.clone())?;
    log::info!("bluetooth: ready, visible as {name:?}");

    let mut transport: Option<Transport> = None;
    let mut playing = NowPlaying {
        events: events.clone(),
        device: None,
        player: None,
        track: TrackInfo::default(),
        records_checked: false,
    };
    // Forget what a previous run (before bluetoothd restarted) announced.
    let _ = events.send(Event::BtTrack(TrackInfo::default()));
    let mut polled = Instant::now();
    let result = loop {
        while let Ok(c) = control_rx.try_recv() {
            let _ = tx.send(Msg::Control(c));
        }
        if polled.elapsed() >= TRACK_POLL_EVERY {
            polled = Instant::now();
            playing.poll(&conn);
            playing.check_records(&conn, &adapter);
        }
        let msg = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break Err(anyhow!("D-Bus listener stopped")),
        };
        match msg {
            Msg::Configured(path, config) => {
                log::info!("bluetooth: transport {} configured, SBC {:02x?}", path.as_str(), config);
                playing.device_configured(path.as_str());
                playing.poll(&conn);
                polled = Instant::now(); // give the player time to show up
                transport = Some(Transport { path, stop: Arc::new(AtomicBool::new(false)), reading: false });
            }
            Msg::Cleared(path) => {
                if let Some(t) = transport.take_if(|t| t.path == path) {
                    t.stop.store(true, Ordering::Relaxed);
                }
            }
            Msg::Changed(path, iface, props) => match iface.as_str() {
                "org.bluez.MediaTransport1" => {
                    let Some(t) = transport.as_mut().filter(|t| t.path.as_str() == path) else { continue };
                    let state = props.get("State").and_then(|v| String::try_from(v.clone()).ok());
                    match state.as_deref() {
                        Some("pending") if !t.reading => match dbus::acquire(&conn, &t.path) {
                            Ok((fd, mtu)) => {
                                log::info!("bluetooth: streaming (mtu {mtu})");
                                t.stop = Arc::new(AtomicBool::new(false));
                                t.reading = true;
                                a2dp::spawn_reader(fd, mtu, t.path.clone(), ring.clone(), t.stop.clone(), tx.clone());
                                match dbus::report_delay(&conn, &t.path, DELAY_MS) {
                                    Ok(()) => log::info!("bluetooth: told the phone the audio is {DELAY_MS} ms late"),
                                    Err(e) => log::info!("bluetooth: the phone does not take our delay: {e:#}"),
                                }
                            }
                            Err(e) => log::warn!("bluetooth: acquire: {e:#}"),
                        },
                        Some("idle") => {
                            log::info!("bluetooth: stream paused");
                            t.stop.store(true, Ordering::Relaxed);
                        }
                        _ => {}
                    }
                }
                "org.bluez.MediaPlayer1" => {
                    playing.player_changed(&path, props.get("Track").map(dbus::parse_track));
                }
                "org.bluez.Device1" => {
                    if let Some(c) = props.get("Connected").and_then(|v| bool::try_from(v).ok()) {
                        log::info!("bluetooth: {path} {}", if c { "connected" } else { "disconnected" });
                        if !c {
                            playing.device_disconnected(&path);
                        }
                    }
                }
                _ => {}
            },
            Msg::ReaderDone(path) => {
                if let Some(t) = transport.as_mut().filter(|t| t.path == path) {
                    t.reading = false;
                    let _ = dbus::release(&conn, &t.path);
                }
            }
            Msg::Control(c) => {
                let method = match c {
                    BtControl::Next => "Next",
                    BtControl::Previous => "Previous",
                    BtControl::Play => "Play",
                    BtControl::Pause => "Pause",
                };
                let Some(p) = &playing.player else {
                    log::warn!("bluetooth: {method}: the phone has no player");
                    continue;
                };
                if let Err(e) = dbus::player_command(&conn, p, method) {
                    log::warn!("bluetooth: {method}: {e:#}");
                }
            }
            Msg::Trust(device) => {
                if let Err(e) = dbus::trust(&conn, &device) {
                    log::warn!("bluetooth: trust {}: {e:#}", device.as_str());
                }
            }
            Msg::Restart(why) => break Err(anyhow!("{why}")),
        }
    };
    if let Some(t) = transport {
        t.stop.store(true, Ordering::Relaxed);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHONE: &str = "/org/bluez/hci0/dev_D4_3A_2C_4D_E0_B4";

    fn song(title: &str) -> TrackInfo {
        TrackInfo { title: Some(title.into()), ..Default::default() }
    }

    fn playing() -> (NowPlaying, Receiver<Event>) {
        let (events, rx) = channel();
        (NowPlaying { events, device: None, player: None, track: TrackInfo::default(), records_checked: false }, rx)
    }

    #[test]
    fn other_devices_do_not_touch_the_track() {
        let (mut p, rx) = playing();
        p.device_configured(&format!("{PHONE}/fd5"));
        p.player_changed(&format!("{PHONE}/player0"), Some(song("Halo")));
        // The remote's LE link, under a random address, comes and goes.
        p.device_disconnected("/org/bluez/hci0/dev_4A_F0_DF_26_FE_AA");
        p.player_changed("/org/bluez/hci0/dev_50_E0_85_F4_30_A7/player0", Some(song("Other")));
        assert_eq!(p.player, Some(format!("{PHONE}/player0")));
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [Event::BtTrack(song("Halo"))]);

        p.device_disconnected(PHONE);
        assert_eq!(p.player, None);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [Event::BtTrack(TrackInfo::default())]);
    }

    #[test]
    fn device_of_a_transport() {
        assert_eq!(device_of(&format!("{PHONE}/fd5")), PHONE);
        assert_eq!(device_of(&format!("{PHONE}/sep1/fd0")), PHONE);
        assert_eq!(device_of(PHONE), PHONE);
    }

    #[test]
    fn track_known_before_the_transport_is_kept() {
        let (mut p, rx) = playing();
        p.player_changed(&format!("{PHONE}/player0"), Some(song("Halo")));
        p.device_configured(&format!("{PHONE}/fd5"));
        assert_eq!(p.track, song("Halo"));
        // Another phone takes over.
        p.device_configured("/org/bluez/hci0/dev_50_E0_85_F4_30_A7/fd6");
        assert_eq!(p.track, TrackInfo::default());
        assert_eq!(rx.try_iter().count(), 2);
    }
}
