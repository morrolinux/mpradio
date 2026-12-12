//! FM transmitter backend: PiFmAdv as a child process.
//!
//! Audio goes to its stdin as an endless WAV stream (so it is never restarted
//! between tracks), RDS text through its `--ctl` FIFO.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::wav::{pcm_bytes, stream_header};
use crate::audio::{CHANNELS, RATE};
use crate::config::Config;

/// Pipe buffer towards the transmitter: ~370 ms of audio. Enough slack for
/// the single-core Pi 1 to schedule mpradio late without starving PiFmAdv.
const PIPE_SIZE: libc::c_int = 64 * 1024;
/// PiFmAdv refills the DMA ring in real time: it must win the CPU over the
/// decoder, or the carrier repeats stale samples (audible stutter).
const TRANSMITTER_NICE: libc::c_int = -10;
/// How long the transmitter gets to clean up after SIGTERM.
const TERM_GRACE: Duration = Duration::from_secs(3);

pub struct PiFmAdv {
    bin: String,
    cfg: Config,
    frequency: f32,
    ctl_path: PathBuf,
    ctl: File,
    child: Option<(Child, ChildStdin)>,
    ps: String,
    rt: String,
    /// RadioText A/B flag: toggled on every new text so receivers clear the old one.
    ab: bool,
    bytes: Vec<u8>,
    last_start: Option<Instant>,
}

fn mkfifo(path: &Path) -> io::Result<()> {
    let _ = std::fs::remove_file(path);
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).map_err(io::Error::other)?;
    // SAFETY: valid NUL-terminated path.
    if unsafe { libc::mkfifo(c.as_ptr(), 0o600) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl PiFmAdv {
    pub fn start(cfg: &Config, run_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(run_dir).with_context(|| format!("create {}", run_dir.display()))?;
        let ctl_path = run_dir.join("rds_ctl");
        mkfifo(&ctl_path).with_context(|| format!("mkfifo {}", ctl_path.display()))?;
        // Read+write so opening never blocks and writes never hit "no reader";
        // non-blocking so a dead transmitter can never stall us.
        let ctl = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&ctl_path)
            .context("open RDS control FIFO")?;
        let mut tx = PiFmAdv {
            bin: std::env::var("MPRADIO_PIFMADV").unwrap_or_else(|_| "pi_fm_adv".into()),
            cfg: cfg.clone(),
            frequency: cfg.frequency,
            ctl_path,
            ctl,
            child: None,
            ps: crate::rds::sanitize(&cfg.station_name, 8),
            rt: String::new(),
            ab: false,
            bytes: Vec::new(),
            last_start: None,
        };
        tx.spawn()?;
        Ok(tx)
    }

    fn spawn(&mut self) -> io::Result<()> {
        // Don't spin if the transmitter keeps dying.
        if let Some(t) = self.last_start {
            let since = t.elapsed();
            if since < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_secs(2) - since);
            }
        }
        self.last_start = Some(Instant::now());
        // A new transmitter starts with the A/B flag cleared.
        self.ab = false;
        let mut cmd = Command::new(&self.bin);
        cmd.arg("--freq")
            .arg(format!("{:.2}", self.frequency))
            .args(["--audio", "-", "--ctl"])
            .arg(&self.ctl_path)
            .args(["--ps", &self.ps, "--pi", &self.cfg.pi, "--pty", &self.cfg.pty.to_string()])
            .args(["--rt", if self.rt.is_empty() { &self.ps } else { &self.rt }])
            .args(&self.cfg.fm_extra_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
        log::info!("starting transmitter: {cmd:?}");
        let mut child = cmd.spawn().map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", self.bin)))?;
        // SAFETY: plain syscall on the child's pid.
        if unsafe { libc::setpriority(libc::PRIO_PROCESS, child.id(), TRANSMITTER_NICE) } != 0 {
            log::warn!("cannot raise transmitter priority: {}", io::Error::last_os_error());
        }
        let mut stdin = child.stdin.take().expect("piped stdin");
        // SAFETY: plain fcntl on a valid fd; failure only leaves the default size.
        unsafe { libc::fcntl(stdin.as_raw_fd(), libc::F_SETPIPE_SZ, PIPE_SIZE) };
        stdin.write_all(&stream_header(RATE, CHANNELS as u16))?;
        self.child = Some((child, stdin));
        Ok(())
    }

    /// Stop the transmitter so that it releases its VideoCore memory.
    ///
    /// PiFmAdv allocates its DMA buffers through the firmware mailbox and frees
    /// them only in its signal handler: SIGKILL leaks them until the next
    /// reboot. With `gpu_mem=16` one or two leaks are enough for every later
    /// start to fail with "Could not allocate memory" (no carrier at all).
    fn kill(&mut self) {
        let Some((mut child, stdin)) = self.child.take() else { return };
        drop(stdin);
        // SAFETY: plain syscall on our own child's pid.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        let deadline = Instant::now() + TERM_GRACE;
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        log::warn!("transmitter ignored SIGTERM, killing it (its GPU memory leaks until reboot)");
        let _ = child.kill();
        let _ = child.wait();
    }

    fn ctl_send(&mut self, line: &str) {
        // One write() of < PIPE_BUF bytes is atomic: PiFmAdv reads whole lines.
        if let Err(e) = self.ctl.write_all(line.as_bytes())
            && e.kind() != io::ErrorKind::WouldBlock
        {
            log::warn!("RDS control: {e}");
        }
    }
}

impl super::Output for PiFmAdv {
    fn write(&mut self, pcm: &[i16]) -> io::Result<()> {
        pcm_bytes(pcm, &mut self.bytes);
        match &mut self.child {
            Some((_, stdin)) => stdin.write_all(&self.bytes),
            None => Err(io::Error::new(io::ErrorKind::BrokenPipe, "transmitter not running")),
        }
    }

    fn set_ps(&mut self, ps: &str) {
        let ps = crate::rds::sanitize(ps, 8);
        if ps != self.ps {
            self.ctl_send(&format!("PS {ps}\n"));
            self.ps = ps;
        }
    }

    fn set_rt(&mut self, rt: &str) {
        let rt = crate::rds::sanitize(rt, 64);
        if rt != self.rt {
            self.ab = !self.ab;
            self.ctl_send(if self.ab { "AB ON\n" } else { "AB OFF\n" });
            self.ctl_send(&format!("RT {rt}\n"));
            self.rt = rt;
        }
    }

    fn set_frequency(&mut self, mhz: f32) -> io::Result<()> {
        if (mhz - self.frequency).abs() < 0.001 {
            return Ok(());
        }
        self.frequency = mhz;
        self.kill();
        self.last_start = None;
        self.spawn()
    }

    fn reconfigure(&mut self, cfg: &Config) -> io::Result<()> {
        self.cfg = cfg.clone();
        self.frequency = cfg.frequency;
        self.kill();
        self.last_start = None;
        self.spawn()
    }

    fn queued(&self) -> Option<usize> {
        let (_, stdin) = self.child.as_ref()?;
        let mut bytes: libc::c_int = 0;
        // SAFETY: FIONREAD stores an int; it works on both ends of a pipe.
        let r = unsafe { libc::ioctl(stdin.as_raw_fd(), libc::FIONREAD as _, &mut bytes) };
        (r == 0).then_some(bytes as usize / (2 * CHANNELS))
    }

    fn child_pid(&self) -> Option<u32> {
        self.child.as_ref().map(|(c, _)| c.id())
    }

    fn recover(&mut self) -> io::Result<()> {
        if let Some((child, _)) = &mut self.child
            && let Ok(Some(status)) = child.try_wait()
        {
            log::error!("transmitter exited: {status}");
        }
        self.kill();
        self.spawn()
    }
}

impl Drop for PiFmAdv {
    fn drop(&mut self) {
        self.kill();
        let _ = std::fs::remove_file(&self.ctl_path);
    }
}
