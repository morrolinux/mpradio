//! A2DP media transport: RTP packets of SBC frames to 44.1 kHz stereo PCM.

use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;

use anyhow::{Result, bail};
use zbus::zvariant::OwnedObjectPath;

use super::Msg;
use super::ring::BtRing;
use crate::audio::RATE;
use crate::audio::resample::Resampler;

/// Decode one A2DP media packet (RTP header + SBC payload header + frames),
/// appending interleaved stereo PCM at the stream's own rate to `out`.
pub fn decode_packet(pkt: &[u8], dec: &mut sbc::Decoder, out: &mut Vec<i16>) -> Result<Option<u32>> {
    if pkt.len() < 13 {
        bail!("short packet ({} bytes)", pkt.len());
    }
    if pkt[0] >> 6 != 2 {
        bail!("not RTP version 2");
    }
    let mut off = 12 + 4 * (pkt[0] & 0x0F) as usize;
    if pkt[0] & 0x10 != 0 {
        // RTP header extension: 16-bit profile, 16-bit length in 32-bit words.
        let Some(len) = pkt.get(off + 2..off + 4) else { bail!("bad RTP extension") };
        off += 4 + 4 * u16::from_be_bytes([len[0], len[1]]) as usize;
    }
    let Some(&media_header) = pkt.get(off) else { bail!("missing SBC payload header") };
    if media_header & 0x80 != 0 {
        bail!("fragmented SBC frames are not supported");
    }
    let frames = (media_header & 0x0F) as usize;
    let mut data = &pkt[off + 1..];
    let mut rate = None;
    let mut mono = Vec::new();
    for _ in 0..frames {
        if data.is_empty() {
            break;
        }
        mono.clear();
        let (h, used) = dec.decode_frame(data, &mut mono)?;
        if h.channels() == 1 {
            out.extend(mono.iter().flat_map(|&s| [s, s]));
        } else {
            out.extend_from_slice(&mono);
        }
        rate = Some(h.sample_rate());
        data = &data[used..];
    }
    Ok(rate)
}

/// Packets missing between two RTP sequence numbers. Jumps too big to be a loss
/// are a new stream.
fn missing(last: Option<u16>, seq: u16) -> u32 {
    let gap = last.map_or(0, |l| seq.wrapping_sub(l).wrapping_sub(1));
    if gap < 1000 { gap as u32 } else { 0 }
}

/// Receiving must not wait for the transmitter's number crunching: the kernel
/// only buffers a few packets. It costs little CPU.
const READER_NICE: libc::c_int = -11;

/// Read the transport socket until stopped or closed, feeding the ring buffer.
pub fn spawn_reader(
    fd: OwnedFd,
    mtu: u16,
    path: OwnedObjectPath,
    ring: Arc<BtRing>,
    stop: Arc<AtomicBool>,
    tx: Sender<Msg>,
) {
    let spawned = std::thread::Builder::new().name("a2dp".into()).spawn(move || {
        // SAFETY: plain syscall; on Linux 0 is the calling thread.
        if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, READER_NICE) } != 0 {
            log::warn!("bluetooth: cannot raise priority: {}", std::io::Error::last_os_error());
        }
        let mut last_seq = None;
        let mut buf = vec![0u8; (mtu as usize).max(1024)];
        let mut dec = sbc::Decoder::new();
        let mut pcm = Vec::new();
        let mut resampler: Option<(u32, Resampler)> = None;
        let (mut f_in, mut f_out) = (Vec::new(), Vec::new());
        let mut errors = 0u32;
        while !stop.load(Ordering::Relaxed) {
            let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            let r = unsafe { libc::poll(&mut pfd, 1, 500) };
            if r < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if r == 0 {
                continue;
            }
            if pfd.revents & (libc::POLLHUP | libc::POLLERR) != 0 && pfd.revents & libc::POLLIN == 0 {
                break;
            }
            // SAFETY: buf is valid for buf.len() bytes.
            let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            if n >= 4 {
                let seq = u16::from_be_bytes([buf[2], buf[3]]);
                let lost = missing(last_seq, seq);
                if lost > 0 {
                    ring.lost(lost);
                }
                last_seq = Some(seq);
            }
            pcm.clear();
            let rate = match decode_packet(&buf[..n as usize], &mut dec, &mut pcm) {
                Ok(Some(r)) => r,
                Ok(None) => continue,
                Err(e) => {
                    errors += 1;
                    if errors.is_power_of_two() {
                        log::warn!("bluetooth: bad packet ({errors} so far): {e:#}");
                    }
                    dec.reset();
                    continue;
                }
            };
            if rate == RATE {
                ring.push(&pcm);
            } else {
                let r = match &mut resampler {
                    Some((rr, r)) if *rr == rate => r,
                    _ => &mut resampler.insert((rate, Resampler::new(rate, RATE))).1,
                };
                f_in.clear();
                f_in.extend(pcm.iter().map(|&s| s as f32));
                f_out.clear();
                r.process(&f_in, &mut f_out);
                pcm.clear();
                pcm.extend(f_out.iter().map(|&s| s.clamp(-32768.0, 32767.0) as i16));
                ring.push(&pcm);
            }
        }
        log::info!("bluetooth: transport reader stopped");
        let _ = tx.send(Msg::ReaderDone(path));
    });
    if let Err(e) = spawned {
        log::error!("bluetooth: cannot start reader: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vector(name: &str) -> Vec<u8> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../sbc/tests/data").join(name);
        std::fs::read(p).unwrap()
    }

    /// Wrap the first `n` frames of an SBC stream in an A2DP RTP packet.
    fn packet(sbc: &[u8], n: usize) -> Vec<u8> {
        let mut pkt = vec![0x80, 0x60, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, n as u8];
        let len = sbc::Header::parse(sbc).unwrap().frame_len();
        pkt.extend_from_slice(&sbc[..n * len]);
        pkt
    }

    #[test]
    fn decodes_stereo_packet() {
        let sbc = vector("joint_44k_8sb_16blk_bp53.sbc");
        let mut dec = sbc::Decoder::new();
        let mut out = Vec::new();
        assert_eq!(decode_packet(&packet(&sbc, 5), &mut dec, &mut out).unwrap(), Some(44100));
        assert_eq!(out.len(), 5 * 128 * 2);
    }

    #[test]
    fn mono_is_duplicated_to_stereo() {
        let sbc = vector("mono_32k_8sb_12blk_bp30.sbc");
        let mut dec = sbc::Decoder::new();
        let mut out = Vec::new();
        assert_eq!(decode_packet(&packet(&sbc, 2), &mut dec, &mut out).unwrap(), Some(32000));
        assert_eq!(out.len(), 2 * 96 * 2);
        assert!(out.chunks(2).all(|f| f[0] == f[1]));
    }

    #[test]
    fn counts_missing_packets() {
        assert_eq!(missing(None, 7), 0);
        assert_eq!(missing(Some(7), 8), 0);
        assert_eq!(missing(Some(65535), 2), 2);
        assert_eq!(missing(Some(500), 1), 0, "restarted");
    }

    #[test]
    fn rejects_garbage() {
        let mut dec = sbc::Decoder::new();
        let mut out = Vec::new();
        assert!(decode_packet(&[0u8; 20], &mut dec, &mut out).is_err());
        assert!(decode_packet(&[0x80; 5], &mut dec, &mut out).is_err());
    }
}
