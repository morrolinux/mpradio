//! The service records of a phone, which BlueZ needs to create its player.
//!
//! BlueZ reads them when a phone pairs over classic Bluetooth. A phone paired
//! from the remote app pairs over Bluetooth LE instead: both bearers get their
//! keys, but BlueZ never asks for the records, and refuses to when told to
//! connect a profile. Without the AVRCP record it knows neither version nor
//! features of the phone's player: no track titles, no next/previous.
//!
//! So ask the phone here (SDP), and put the answer where BlueZ caches it: it
//! looks there at each AVRCP connection as long as it has none in memory.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

const STORAGE: &str = "/var/lib/bluetooth";
const GROUP: &str = "[ServiceRecords]";
const SDP_PSM: u16 = 1;
const TIMEOUT_SECS: u8 = 5;

/// `struct sockaddr_l2`
#[repr(C)]
struct SockaddrL2 {
    family: libc::sa_family_t,
    psm: u16,
    bdaddr: [u8; 6],
    cid: u16,
    bdaddr_type: u8,
}

/// BlueZ's cache file about `device` (both addresses as `AA:BB:...`).
fn cache_file(adapter: &str, device: &str) -> PathBuf {
    Path::new(STORAGE).join(adapter).join("cache").join(device)
}

/// Does BlueZ have the records of this phone?
pub fn known(adapter: &str, device: &str) -> bool {
    std::fs::read_to_string(cache_file(adapter, device)).is_ok_and(|s| s.lines().any(|l| l.trim() == GROUP))
}

/// Ask the phone (which must be connected) and save the answer for BlueZ.
/// Returns how many records it has.
pub fn fetch(adapter: &str, device: &str) -> Result<usize> {
    let reply = query(device)?;
    let records = parse_records(&reply)?;
    if records.is_empty() {
        bail!("the phone lists no services");
    }
    if known(adapter, device) {
        return Ok(records.len()); // BlueZ was faster
    }
    let path = cache_file(adapter, device);
    let old = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).context("BlueZ cache"),
    };
    crate::state::write_atomic(&path, with_records(&old, &records).as_bytes()).context("BlueZ cache")?;
    Ok(records.len())
}

/// `cache` plus the records, as BlueZ writes them.
fn with_records(cache: &str, records: &[(u32, &[u8])]) -> String {
    let mut out = cache.to_string();
    if !out.is_empty() {
        out.push_str(if out.ends_with('\n') { "\n" } else { "\n\n" });
    }
    out.push_str(GROUP);
    out.push('\n');
    for (handle, record) in records {
        out.push_str(&format!("0x{handle:08X}="));
        record.iter().for_each(|b| out.push_str(&format!("{b:02X}")));
        out.push('\n');
    }
    out
}

/// `AA:BB:CC:DD:EE:FF` to the reversed order used on the wire.
fn parse_address(address: &str) -> Option<[u8; 6]> {
    let mut out = [0; 6];
    let mut parts = address.split(':');
    for b in out.iter_mut().rev() {
        *b = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    parts.next().is_none().then_some(out)
}

fn check(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

fn connect(device: &str) -> Result<OwnedFd> {
    let bdaddr = parse_address(device).with_context(|| format!("bad address {device:?}"))?;
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
    // SAFETY: plain syscall; BTPROTO_L2CAP is 0.
    let fd = check(unsafe { libc::socket(libc::AF_BLUETOOTH, kind, 0) })?;
    // SAFETY: a new descriptor nobody else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: timeval is plain data, zero is valid.
    let mut timeout: libc::timeval = unsafe { std::mem::zeroed() };
    timeout.tv_sec = TIMEOUT_SECS.into();
    for option in [libc::SO_SNDTIMEO, libc::SO_RCVTIMEO] {
        // SAFETY: pointer and length describe `timeout`.
        check(unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                (&raw const timeout).cast(),
                size_of::<libc::timeval>() as libc::socklen_t,
            )
        })?;
    }
    let addr = SockaddrL2 {
        family: libc::AF_BLUETOOTH as libc::sa_family_t,
        psm: SDP_PSM.to_le(),
        bdaddr,
        cid: 0,
        bdaddr_type: 0, // BR/EDR
    };
    // SAFETY: pointer and length describe `addr`.
    check(unsafe {
        libc::connect(fd.as_raw_fd(), (&raw const addr).cast(), size_of::<SockaddrL2>() as libc::socklen_t)
    })
    .context("SDP connection")?;
    Ok(fd)
}

/// ServiceSearchAttributeRequest: every attribute of every L2CAP service.
fn request(id: u16, continuation: &[u8]) -> Vec<u8> {
    let mut params = vec![0x35, 3, 0x19, 0x01, 0x00]; // UUIDs: L2CAP
    params.extend([0xFF, 0xFF]); // longest reply
    params.extend([0x35, 5, 0x0A, 0x00, 0x00, 0xFF, 0xFF]); // attributes 0 to 0xFFFF
    params.push(continuation.len() as u8);
    params.extend(continuation);
    let mut pdu = vec![0x06];
    pdu.extend(id.to_be_bytes());
    pdu.extend((params.len() as u16).to_be_bytes());
    pdu.extend(params);
    pdu
}

/// A piece of the reply and the state to ask for the next one (empty: done).
fn parse_response(id: u16, pdu: &[u8]) -> Option<(&[u8], &[u8])> {
    if pdu.first() != Some(&0x07) || pdu.get(1..3)? != id.to_be_bytes() {
        return None;
    }
    let len = u16::from_be_bytes(pdu.get(5..7)?.try_into().ok()?) as usize;
    let piece = pdu.get(7..7 + len)?;
    let (&n, rest) = pdu.get(7 + len..)?.split_first()?;
    (n <= 16).then_some((piece, rest.get(..n as usize)?))
}

fn query(device: &str) -> Result<Vec<u8>> {
    let fd = connect(device)?;
    let mut reply = Vec::new();
    let mut continuation = Vec::new();
    let mut buf = [0u8; 4096];
    for id in 1..=200u16 {
        let pdu = request(id, &continuation);
        // SAFETY: pointer and length describe `pdu`.
        if unsafe { libc::send(fd.as_raw_fd(), pdu.as_ptr().cast(), pdu.len(), libc::MSG_NOSIGNAL) } < 0 {
            return Err(io::Error::last_os_error()).context("SDP request");
        }
        // SAFETY: pointer and length describe `buf`.
        let n = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n < 0 {
            return Err(io::Error::last_os_error()).context("SDP reply");
        }
        let (piece, next) = parse_response(id, &buf[..n as usize]).context("bad SDP reply")?;
        reply.extend_from_slice(piece);
        if next.is_empty() {
            return Ok(reply);
        }
        continuation = next.to_vec();
    }
    bail!("endless SDP reply")
}

/// Split a data element sequence off `data`: (whole element, content, rest).
fn sequence(data: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let (header, len): (usize, usize) = match *data.first()? {
        0x35 => (2, *data.get(1)? as usize),
        0x36 => (3, u16::from_be_bytes(data.get(1..3)?.try_into().ok()?) as usize),
        0x37 => (5, u32::from_be_bytes(data.get(1..5)?.try_into().ok()?) as usize),
        _ => return None,
    };
    let end = header.checked_add(len)?;
    Some((data.get(..end)?, data.get(header..end)?, &data[end..]))
}

/// The records in a reply, with their handles.
fn parse_records(reply: &[u8]) -> Result<Vec<(u32, &[u8])>> {
    let (_, mut list, _) = sequence(reply).context("bad SDP record list")?;
    let mut records = Vec::new();
    while !list.is_empty() {
        let (record, content, rest) = sequence(list).context("bad SDP record")?;
        // Attributes are sorted: the first is 0x0000, the handle.
        if let Some(handle) = content.strip_prefix(&[0x09, 0, 0, 0x0A]).and_then(|c| c.get(..4)) {
            records.push((u32::from_be_bytes(handle.try_into()?), record));
        }
        list = rest;
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORD: [u8; 13] = [0x35, 11, 0x09, 0, 0, 0x0A, 0, 1, 0, 6, 0x09, 0, 1];

    #[test]
    fn splits_records() {
        let mut reply = vec![0x36, 0, 26];
        reply.extend(RECORD);
        reply.extend(RECORD);
        assert_eq!(parse_records(&reply).unwrap(), [(0x10006, &RECORD[..]), (0x10006, &RECORD[..])]);
        assert!(parse_records(&reply[..20]).is_err());
        assert!(parse_records(&[0x35, 0]).unwrap().is_empty());
    }

    #[test]
    fn reads_responses() {
        let pdu = [0x07, 0, 9, 0, 8, 0, 3, 1, 2, 3, 2, 0xAA, 0xBB];
        assert_eq!(parse_response(9, &pdu), Some((&[1, 2, 3][..], &[0xAA, 0xBB][..])));
        assert_eq!(parse_response(8, &pdu), None);
        for n in 0..pdu.len() {
            assert_eq!(parse_response(9, &pdu[..n]), None);
        }
        assert_eq!(request(9, &[0xAA])[3..5], [0, 16]);
    }

    #[test]
    fn writes_the_cache_like_bluez() {
        let cache = with_records("[General]\nName=Pixel 8\n", &[(0x10006, &RECORD)]);
        assert_eq!(cache, "[General]\nName=Pixel 8\n\n[ServiceRecords]\n0x00010006=350B0900000A00010006090001\n");
    }

    #[test]
    fn addresses() {
        assert_eq!(parse_address("D4:3A:2C:4D:E0:B4"), Some([0xB4, 0xE0, 0x4D, 0x2C, 0x3A, 0xD4]));
        assert_eq!(parse_address("D4:3A"), None);
        assert_eq!(parse_address("D4:3A:2C:4D:E0:B4:00"), None);
    }
}
