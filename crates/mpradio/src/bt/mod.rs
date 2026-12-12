//! Bluetooth A2DP sink, talking to BlueZ (`bluetoothd`) over D-Bus.
//!
//! No bluez-alsa, no PulseAudio/PipeWire: mpradio registers its own SBC sink
//! endpoint, acquires the transport's L2CAP socket when the phone starts
//! streaming, and decodes the SBC frames itself (crate `sbc`).

mod a2dp;
pub(crate) mod dbus;
pub mod ring;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use crate::audio::TrackInfo;
use crate::config::Config;
use crate::engine::{BtControl, BtLink, Event};
use ring::BtRing;

const AGENT_PATH: &str = "/org/mpradio/agent";
const ENDPOINT_PATH: &str = "/org/mpradio/a2dp_sbc_sink";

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
    let mut player: Option<String> = None;
    let result = loop {
        while let Ok(c) = control_rx.try_recv() {
            let _ = tx.send(Msg::Control(c));
        }
        let msg = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break Err(anyhow!("D-Bus listener stopped")),
        };
        match msg {
            Msg::Configured(path, config) => {
                log::info!("bluetooth: transport {} configured, SBC {:02x?}", path.as_str(), config);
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
                    player = Some(path.clone());
                    if let Some(track) = props.get("Track") {
                        let info = dbus::parse_track(track);
                        log::info!("bluetooth: now playing {:?} - {:?}", info.artist, info.title);
                        let _ = events.send(Event::BtTrack(info));
                    }
                }
                "org.bluez.Device1" => {
                    if let Some(c) = props.get("Connected").and_then(|v| bool::try_from(v).ok()) {
                        log::info!("bluetooth: {path} {}", if c { "connected" } else { "disconnected" });
                        if !c {
                            let _ = events.send(Event::BtTrack(TrackInfo::default()));
                            if player.as_deref().is_some_and(|p| p.starts_with(&path)) {
                                player = None;
                            }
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
                let Some(p) = &player else { continue };
                let method = if c == BtControl::Next { "Next" } else { "Previous" };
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
