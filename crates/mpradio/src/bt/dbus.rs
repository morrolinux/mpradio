//! BlueZ D-Bus plumbing: adapter setup, pairing agent, A2DP endpoint, signals.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::mpsc::Sender;

use anyhow::{Context, Result};
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type as MsgType;
use zbus::zvariant::{self, ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::{MatchRule, fdo, interface};

use super::Msg;
use crate::audio::TrackInfo;

const BLUEZ: &str = "org.bluez";
const A2DP_SINK_UUID: &str = "0000110b-0000-1000-8000-00805f9b34fb";
/// The phone's side of AVRCP: the player being controlled.
const AVRCP_TARGET_UUID: &str = "0000110c-0000-1000-8000-00805f9b34fb";
const SBC_CODEC: u8 = 0x00;

/// SBC capabilities we accept: every rate, channel mode, block length,
/// subband count and allocation method; bitpool 2..=53 (A2DP "high quality").
pub const SBC_CAPABILITIES: [u8; 4] = [0xFF, 0xFF, 2, 53];

type ManagedObjects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

pub fn find_adapter(conn: &Connection) -> Result<Option<String>> {
    let reply = conn
        .call_method(Some(BLUEZ), "/", Some("org.freedesktop.DBus.ObjectManager"), "GetManagedObjects", &())
        .context("is bluetoothd running?")?;
    let objects: ManagedObjects = reply.body().deserialize()?;
    let mut adapters: Vec<String> = objects
        .iter()
        .filter(|(_, ifaces)| ifaces.contains_key("org.bluez.Adapter1"))
        .map(|(p, _)| p.to_string())
        .collect();
    adapters.sort();
    Ok(adapters.into_iter().next())
}

fn set_prop(conn: &Connection, path: &str, iface: &str, name: &str, value: Value<'_>) -> Result<()> {
    conn.call_method(Some(BLUEZ), path, Some("org.freedesktop.DBus.Properties"), "Set", &(iface, name, value))
        .with_context(|| format!("set {iface}.{name}"))?;
    Ok(())
}

pub fn setup_adapter(conn: &Connection, adapter: &str, name: &str) -> Result<()> {
    let a = "org.bluez.Adapter1";
    set_prop(conn, adapter, a, "Powered", true.into())?;
    set_prop(conn, adapter, a, "Alias", name.into())?;
    set_prop(conn, adapter, a, "DiscoverableTimeout", 0u32.into())?;
    set_prop(conn, adapter, a, "PairableTimeout", 0u32.into())?;
    set_prop(conn, adapter, a, "Pairable", true.into())?;
    set_prop(conn, adapter, a, "Discoverable", true.into())?;
    Ok(())
}

pub fn register_agent(conn: &Connection, path: &str) -> Result<()> {
    let path = ObjectPath::try_from(path)?;
    let mgr = Some("org.bluez.AgentManager1");
    conn.call_method(Some(BLUEZ), "/org/bluez", mgr, "RegisterAgent", &(&path, "NoInputNoOutput"))
        .context("RegisterAgent")?;
    conn.call_method(Some(BLUEZ), "/org/bluez", mgr, "RequestDefaultAgent", &(&path,))
        .context("RequestDefaultAgent")?;
    Ok(())
}

pub fn register_endpoint(conn: &Connection, adapter: &str, path: &str) -> Result<()> {
    let path = ObjectPath::try_from(path)?;
    let mut props: HashMap<&str, Value<'_>> = HashMap::new();
    props.insert("UUID", A2DP_SINK_UUID.into());
    props.insert("Codec", SBC_CODEC.into());
    props.insert("Capabilities", Value::from(SBC_CAPABILITIES.to_vec()));
    props.insert("DelayReporting", true.into());
    conn.call_method(Some(BLUEZ), adapter, Some("org.bluez.Media1"), "RegisterEndpoint", &(&path, props))
        .context("RegisterEndpoint (is bluetoothd built with the audio plugins?)")?;
    Ok(())
}

/// Acquire the transport socket: returns the fd and the read MTU.
pub fn acquire(conn: &Connection, transport: &OwnedObjectPath) -> Result<(OwnedFd, u16)> {
    let reply = conn.call_method(Some(BLUEZ), transport.as_str(), Some("org.bluez.MediaTransport1"), "Acquire", &())?;
    let (fd, read_mtu, _write_mtu): (zvariant::OwnedFd, u16, u16) = reply.body().deserialize()?;
    Ok((fd.into(), read_mtu))
}

/// Tell the phone how late the audio is heard, so that it delays the video.
/// Only possible once the transport is acquired.
pub fn report_delay(conn: &Connection, transport: &OwnedObjectPath, ms: u16) -> Result<()> {
    // In tenths of a millisecond.
    set_prop(conn, transport.as_str(), "org.bluez.MediaTransport1", "Delay", (ms * 10).into())
}

pub fn release(conn: &Connection, transport: &OwnedObjectPath) -> Result<()> {
    conn.call_method(Some(BLUEZ), transport.as_str(), Some("org.bluez.MediaTransport1"), "Release", &())?;
    Ok(())
}

pub fn player_command(conn: &Connection, player: &str, method: &str) -> Result<()> {
    conn.call_method(Some(BLUEZ), player, Some("org.bluez.MediaPlayer1"), method, &())?;
    Ok(())
}

fn get_prop(conn: &Connection, path: &str, iface: &str, name: &str) -> Option<OwnedValue> {
    let reply =
        conn.call_method(Some(BLUEZ), path, Some("org.freedesktop.DBus.Properties"), "Get", &(iface, name)).ok()?;
    reply.body().deserialize().ok()
}

/// Bluetooth address of an adapter or a device.
pub fn address(conn: &Connection, path: &str, iface: &str) -> Option<String> {
    get_prop(conn, path, iface, "Address").and_then(|v| String::try_from(v).ok())
}

/// `ConnectProfile` or `DisconnectProfile` for AVRCP only.
pub fn avrcp(conn: &Connection, device: &str, method: &str) -> Result<()> {
    conn.call_method(Some(BLUEZ), device, Some("org.bluez.Device1"), method, &(AVRCP_TARGET_UUID,))?;
    Ok(())
}

/// The player the device is using now (phones have one per app).
pub fn active_player(conn: &Connection, device: &str) -> Option<String> {
    let path = get_prop(conn, device, "org.bluez.MediaControl1", "Player")?;
    OwnedObjectPath::try_from(path).ok().map(|p| p.to_string())
}

/// What `player` is playing; `None` when BlueZ does not know (yet).
pub fn track(conn: &Connection, player: &str) -> Option<TrackInfo> {
    get_prop(conn, player, "org.bluez.MediaPlayer1", "Track").map(|v| parse_track(&v))
}

pub fn trust(conn: &Connection, device: &OwnedObjectPath) -> Result<()> {
    set_prop(conn, device.as_str(), "org.bluez.Device1", "Trusted", true.into())
}

/// `MediaPlayer1.Track` dictionary to [`TrackInfo`].
pub fn parse_track(v: &OwnedValue) -> TrackInfo {
    let mut info = TrackInfo::default();
    let Ok(dict) = HashMap::<String, OwnedValue>::try_from(v.clone()) else { return info };
    let s = |k: &str| {
        let text = dict.get(k).and_then(|v| String::try_from(v.clone()).ok())?;
        // Android says "Not Provided" when no app is playing.
        (!text.trim().is_empty() && text != "Not Provided").then_some(text)
    };
    info.title = s("Title");
    info.artist = s("Artist");
    info.album = s("Album");
    if info == TrackInfo::default() {
        return info; // a duration alone says nothing
    }
    info.genre = s("Genre");
    info.duration_secs = dict.get("Duration").and_then(|v| u32::try_from(v).ok()).map(|ms| ms as f64 / 1000.0);
    info
}

/// Forward BlueZ signals we care about to the Bluetooth thread.
pub fn spawn_signal_listener(conn: &Connection, adapter: &str, tx: Sender<Msg>) -> Result<()> {
    let props_rule = MatchRule::builder()
        .msg_type(MsgType::Signal)
        .sender(BLUEZ)?
        .interface("org.freedesktop.DBus.Properties")?
        .member("PropertiesChanged")?
        .build();
    let removed_rule = MatchRule::builder()
        .msg_type(MsgType::Signal)
        .sender(BLUEZ)?
        .interface("org.freedesktop.DBus.ObjectManager")?
        .member("InterfacesRemoved")?
        .build();
    let owner_rule = MatchRule::builder()
        .msg_type(MsgType::Signal)
        .sender("org.freedesktop.DBus")?
        .interface("org.freedesktop.DBus")?
        .member("NameOwnerChanged")?
        .arg(0, BLUEZ)?
        .build();

    let props = MessageIterator::for_match_rule(props_rule, conn, Some(256))?;
    let removed = MessageIterator::for_match_rule(removed_rule, conn, Some(16))?;
    let owner = MessageIterator::for_match_rule(owner_rule, conn, Some(16))?;

    let t = tx.clone();
    std::thread::Builder::new().name("bt-signals".into()).spawn(move || {
        for msg in props.flatten() {
            let Some(path) = msg.header().path().map(|p| p.to_string()) else { continue };
            if let Ok((iface, changed, _)) =
                msg.body().deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
                && t.send(Msg::Changed(path, iface, changed)).is_err()
            {
                break;
            }
        }
    })?;
    let adapter = adapter.to_string();
    let t = tx.clone();
    std::thread::Builder::new().name("bt-removed".into()).spawn(move || {
        for msg in removed.flatten() {
            if let Ok((path, ifaces)) = msg.body().deserialize::<(OwnedObjectPath, Vec<String>)>()
                && path.as_str() == adapter
                && ifaces.iter().any(|i| i == "org.bluez.Adapter1")
            {
                let _ = t.send(Msg::Restart("adapter removed"));
                break;
            }
        }
    })?;
    std::thread::Builder::new().name("bt-owner".into()).spawn(move || {
        if owner.flatten().next().is_some() {
            let _ = tx.send(Msg::Restart("bluetoothd restarted"));
        }
    })?;
    Ok(())
}

/// Choose a configuration from the remote's SBC capabilities (only used when
/// BlueZ asks us to; as a sink the phone normally decides).
pub fn select_sbc(caps: &[u8]) -> Option<Vec<u8>> {
    if caps.len() < 4 {
        return None;
    }
    let pick = |bits: u8, prefs: &[u8]| prefs.iter().copied().find(|p| bits & p != 0);
    let freq = pick(caps[0] & 0xF0, &[0x20, 0x10, 0x40, 0x80])?; // 44.1, 48, 32, 16 kHz
    let mode = pick(caps[0] & 0x0F, &[0x01, 0x02, 0x04, 0x08])?; // joint, stereo, dual, mono
    let blocks = pick(caps[1] & 0xF0, &[0x10, 0x20, 0x40, 0x80])?; // 16, 12, 8, 4
    let subbands = pick(caps[1] & 0x0C, &[0x04, 0x08])?; // 8, 4
    let alloc = pick(caps[1] & 0x03, &[0x01, 0x02])?; // loudness, SNR
    let min = caps[2].max(SBC_CAPABILITIES[2]);
    let max = caps[3].min(SBC_CAPABILITIES[3]);
    (min <= max).then(|| vec![freq | mode, blocks | subbands | alloc, min, max])
}

/// org.bluez.MediaEndpoint1 implementation (our SBC sink).
pub struct Endpoint {
    pub tx: Sender<Msg>,
}

#[interface(name = "org.bluez.MediaEndpoint1")]
impl Endpoint {
    fn set_configuration(&self, transport: OwnedObjectPath, properties: HashMap<String, OwnedValue>) {
        let config =
            properties.get("Configuration").and_then(|v| Vec::<u8>::try_from(v.clone()).ok()).unwrap_or_default();
        let _ = self.tx.send(Msg::Configured(transport, config));
    }

    fn select_configuration(&self, capabilities: Vec<u8>) -> fdo::Result<Vec<u8>> {
        select_sbc(&capabilities).ok_or_else(|| fdo::Error::InvalidArgs("no usable SBC configuration".into()))
    }

    fn clear_configuration(&self, transport: OwnedObjectPath) {
        let _ = self.tx.send(Msg::Cleared(transport));
    }

    fn release(&self) {
        let _ = self.tx.send(Msg::Restart("endpoint released by bluetoothd"));
    }
}

/// org.bluez.Agent1: accept every pairing (the radio has no display or keys).
pub struct Agent {
    pub tx: Sender<Msg>,
}

#[interface(name = "org.bluez.Agent1")]
impl Agent {
    fn release(&self) {}

    fn request_pin_code(&self, device: OwnedObjectPath) -> String {
        log::info!("bluetooth: PIN requested by {}, answering 0000", device.as_str());
        "0000".into()
    }

    fn display_pin_code(&self, _device: OwnedObjectPath, _pincode: String) {}

    fn request_passkey(&self, _device: OwnedObjectPath) -> u32 {
        0
    }

    fn display_passkey(&self, _device: OwnedObjectPath, _passkey: u32, _entered: u16) {}

    fn request_confirmation(&self, device: OwnedObjectPath, _passkey: u32) {
        log::info!("bluetooth: pairing with {}", device.as_str());
        let _ = self.tx.send(Msg::Trust(device));
    }

    fn request_authorization(&self, device: OwnedObjectPath) {
        let _ = self.tx.send(Msg::Trust(device));
    }

    fn authorize_service(&self, device: OwnedObjectPath, uuid: String) {
        log::info!("bluetooth: authorizing {uuid} for {}", device.as_str());
        let _ = self.tx.send(Msg::Trust(device));
    }

    fn cancel(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track_value(fields: &[(&str, Value<'_>)]) -> OwnedValue {
        let dict: HashMap<String, Value<'_>> =
            fields.iter().map(|(k, v)| (k.to_string(), v.try_clone().unwrap())).collect();
        OwnedValue::try_from(Value::from(dict)).unwrap()
    }

    #[test]
    fn parses_track() {
        let t = parse_track(&track_value(&[
            ("Title", "Halo".into()),
            ("Artist", "Beyonce".into()),
            ("Album", "".into()),
            ("Duration", 261_000u32.into()),
        ]));
        assert_eq!((t.title.as_deref(), t.artist.as_deref(), t.album), (Some("Halo"), Some("Beyonce"), None));
        assert_eq!(t.duration_secs, Some(261.0));
        // Android with no app playing.
        let t = parse_track(&track_value(&[("Title", "Not Provided".into()), ("Duration", 0u32.into())]));
        assert_eq!(t, TrackInfo::default());
    }

    #[test]
    fn selects_high_quality_sbc() {
        assert_eq!(select_sbc(&[0xFF, 0xFF, 2, 250]), Some(vec![0x21, 0x15, 2, 53]));
        // A source offering only 48 kHz stereo, 8 blocks, 4 subbands, SNR:
        assert_eq!(select_sbc(&[0x12, 0x4A, 10, 40]), Some(vec![0x12, 0x4A, 10, 40]));
        assert_eq!(select_sbc(&[0x00, 0xFF, 2, 53]), None);
    }
}
