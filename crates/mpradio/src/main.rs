//! mpradio — FM/RDS pirate radio for the Raspberry Pi.

mod audio;
mod ble;
mod bt;
mod button;
mod config;
mod control;
mod engine;
mod library;
mod logger;
mod output;
mod playlist;
mod rds;
mod state;
mod stats;
mod status;
mod storage;
mod updater;

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Instant;

use anyhow::{Context, Result, bail};

const USAGE: &str = "\
mpradio — FM/RDS radio for the Raspberry Pi (USB stick + Bluetooth speaker)

USAGE:
  mpradio run [OPTIONS]          run the radio (default)
  mpradio play FILE...           play files once to the output, no state kept
  mpradio bench FILE...          measure decoding speed (x real time)
  mpradio ctl COMMAND [ARG]      send a command to the running daemon:
                                 next previous pause resume toggle rescan
                                 reload freq MHZ check-update update restart
                                 poweroff reboot
  mpradio update FILE.mpu        install an update file and restart the radio
  mpradio sbc-decode IN.sbc OUT.wav   decode a raw SBC stream (debugging)

OPTIONS (run, play):
  --output SPEC      pifmadv (default) | wav:- (stdout) | wav:FILE
  --music-dir DIR    play from DIR instead of auto-mounting a USB stick
  --data-dir DIR     persistent state (default /data/mpradio)
  --run-dir DIR      FIFOs (default /run/mpradio)
  --config FILE      extra configuration file (merged last)
  --no-bt            disable Bluetooth
  --force            (update) accept the same or an older version
  --once             (run) stop after playing every track once

ENVIRONMENT:
  MPRADIO_LOG        error|warn|info|debug|trace (default info)
  MPRADIO_PIFMADV    path of the pi_fm_adv binary (default: from PATH)
";

const USB_MOUNT: &str = "/media/usb";
const USB_CONFIG: &str = "pirateradio.config";

struct Args {
    cmd: String,
    output: String,
    music_dir: Option<PathBuf>,
    data_dir: PathBuf,
    run_dir: PathBuf,
    config: Option<PathBuf>,
    bt: bool,
    once: bool,
    force: bool,
    rest: Vec<String>,
}

fn parse_args() -> Result<Args> {
    let mut it = std::env::args().skip(1);
    let mut a = Args {
        cmd: "run".into(),
        output: "pifmadv".into(),
        music_dir: None,
        data_dir: "/data/mpradio".into(),
        run_dir: "/run/mpradio".into(),
        config: None,
        bt: true,
        once: false,
        force: false,
        rest: Vec::new(),
    };
    let mut first = true;
    while let Some(arg) = it.next() {
        let mut val = |name: &str| it.next().with_context(|| format!("{name} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "--output" => a.output = val("--output")?,
            "--music-dir" => a.music_dir = Some(val("--music-dir")?.into()),
            "--data-dir" => a.data_dir = val("--data-dir")?.into(),
            "--run-dir" => a.run_dir = val("--run-dir")?.into(),
            "--config" => a.config = Some(val("--config")?.into()),
            "--no-bt" => a.bt = false,
            "--once" => a.once = true,
            "--force" => a.force = true,
            s if s.starts_with("--") => bail!("unknown option {s}\n\n{USAGE}"),
            s if first => a.cmd = s.to_string(),
            s => a.rest.push(s.to_string()),
        }
        first = false;
    }
    Ok(a)
}

extern "C" fn on_signal(_: libc::c_int) {
    engine::STOP.store(true, Ordering::Relaxed);
}

fn install_signal_handlers() {
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
}

/// Where the configuration comes from: the file on the USB stick, a cached
/// copy of it on /data (so the transmitter can start before the stick is
/// even detected), the /data overrides and `--config`.
#[derive(Debug, Clone)]
struct ConfigSource {
    data_dir: PathBuf,
    extra: Option<PathBuf>,
}

impl ConfigSource {
    fn cache(&self) -> PathBuf {
        self.data_dir.join("usb.config")
    }

    fn has_cache(&self) -> bool {
        self.cache().exists()
    }

    fn load(&self, usb_root: Option<&Path>) -> config::Config {
        let cache = self.cache();
        let mut paths: Vec<PathBuf> = Vec::new();
        match usb_root {
            Some(root) => {
                let usb_cfg = root.join(USB_CONFIG);
                match std::fs::read(&usb_cfg) {
                    Ok(bytes) => {
                        if std::fs::read(&cache).ok().as_deref() != Some(&bytes[..]) {
                            let _ = std::fs::create_dir_all(&self.data_dir);
                            if let Err(e) = state::write_atomic(&cache, &bytes) {
                                log::warn!("cannot cache {}: {e}", usb_cfg.display());
                            }
                        }
                        paths.push(usb_cfg);
                    }
                    // A stick without a config file means defaults.
                    Err(_) => {
                        let _ = std::fs::remove_file(&cache);
                    }
                }
            }
            None => paths.push(cache),
        }
        paths.push(self.data_dir.join("mpradio.conf"));
        paths.extend(self.extra.clone());
        let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        config::Config::load(&refs)
    }
}

fn load_config(a: &Args, usb_root: Option<&Path>) -> config::Config {
    ConfigSource { data_dir: a.data_dir.clone(), extra: a.config.clone() }.load(usb_root)
}

fn uptime() -> f64 {
    std::fs::read_to_string("/proc/uptime").ok().and_then(|s| s.split_whitespace().next()?.parse().ok()).unwrap_or(0.0)
}

fn cmd_run(a: Args) -> Result<()> {
    install_signal_handlers();
    if std::fs::create_dir_all(&a.run_dir).is_ok() {
        // Readable over ssh: tail -f /run/mpradio/mpradio.log
        logger::log_to_file(a.run_dir.join("mpradio.log"));
    }
    log::info!("mpradio {} starting (system up {:.2} s)", env!("CARGO_PKG_VERSION"), uptime());
    let mut storage = match &a.music_dir {
        Some(d) => storage::Storage::fixed(d.clone()),
        None => storage::Storage::usb(USB_MOUNT.into()),
    };
    let source = ConfigSource { data_dir: a.data_dir.clone(), extra: a.config.clone() };
    // The configuration lives on the stick. With a cached copy from the last
    // boot the transmitter starts at once (the stick's file is re-read when it
    // shows up); the very first time, give the stick a few seconds.
    let t = Instant::now();
    let mut first_event = storage.poll();
    if first_event.is_none() && !source.has_cache() {
        while first_event.is_none() && t.elapsed().as_secs_f32() < 3.0 {
            std::thread::sleep(std::time::Duration::from_millis(200));
            first_event = storage.poll();
        }
    }
    let cfg = source.load(storage.root());

    let out = output::open(&a.output, &cfg, &a.run_dir)?;
    log::info!("transmitter started at system uptime {:.2} s", uptime());
    let (tx, rx) = std::sync::mpsc::channel();
    control::spawn(&a.run_dir.join("ctl"), tx.clone()).context("control FIFO")?;
    button::spawn(&cfg.button_chip, cfg.button_gpio, tx.clone());
    let bt = if a.bt && cfg.bt_enabled { bt::start(&cfg, tx.clone()) } else { None };
    let status = status::handle();
    let updater = updater::start(&a.data_dir, status.clone());
    if a.bt && cfg.bt_enabled {
        ble::start(&cfg.bt_name, tx.clone(), status.clone(), a.data_dir.clone(), updater.clone());
    }
    let mut eng = engine::Engine::new(
        cfg,
        out,
        rx,
        storage,
        bt,
        engine::Options {
            data_dir: a.data_dir.clone(),
            play_once: a.once,
            initial_event: first_event,
            reload: Box::new(move |root: Option<&Path>| source.load(root)),
            status: Some(status),
            updater,
        },
    );
    eng.run();
    Ok(())
}

fn cmd_play(a: Args) -> Result<()> {
    install_signal_handlers();
    if a.rest.is_empty() {
        bail!("play: no files given");
    }
    let cfg = load_config(&a, None);
    let mut out = output::open(&a.output, &cfg, &a.run_dir)?;
    let mut dsp = audio::dsp::Dsp::new(
        audio::RATE,
        cfg.storage_gain,
        cfg.treble_db,
        &audio::processor::Settings::from_config(&cfg),
    );
    let (mut f32buf, mut pcm) = (Vec::new(), Vec::new());
    for f in &a.rest {
        let mut dec = match audio::decode::FileDecoder::open(Path::new(f)) {
            Ok(d) => d,
            Err(e) => {
                log::error!("{f}: {e:#}");
                continue;
            }
        };
        let text = rds::format(&cfg.rds_pattern, dec.info());
        log::info!("playing {f}: {text}");
        out.set_ps(&cfg.station_name);
        out.set_rt(&text);
        loop {
            if engine::STOP.load(Ordering::Relaxed) {
                return Ok(());
            }
            f32buf.clear();
            pcm.clear();
            if !dec.next_block(&mut f32buf)? {
                break;
            }
            dsp.process(&f32buf, &mut pcm);
            out.write(&pcm)?;
        }
    }
    Ok(())
}

fn cmd_bench(a: Args) -> Result<()> {
    if a.rest.is_empty() {
        bail!("bench: no files given");
    }
    // Loudness processing as configured (`--config`), to measure its cost too.
    let processing = audio::processor::Settings::from_config(&load_config(&a, None));
    println!("processing: limiter {}, agc {}", processing.limiter, processing.agc);
    let mut total_audio = 0.0;
    let mut total_cpu = 0.0;
    for f in &a.rest {
        let t0 = cpu_time();
        let w0 = Instant::now();
        let mut dec = audio::decode::FileDecoder::open(Path::new(f))?;
        let mut dsp = audio::dsp::Dsp::new(audio::RATE, 1.0, 0.0, &processing);
        let (mut f32buf, mut pcm) = (Vec::new(), Vec::new());
        let mut frames = 0usize;
        loop {
            f32buf.clear();
            pcm.clear();
            if !dec.next_block(&mut f32buf)? {
                break;
            }
            dsp.process(&f32buf, &mut pcm);
            frames += pcm.len() / 2;
        }
        let audio_secs = frames as f64 / audio::RATE as f64;
        let cpu = cpu_time() - t0;
        println!(
            "{f}: {audio_secs:.1}s of audio decoded in {cpu:.2}s CPU ({:.2}s wall): {:.1}x real time, {:.1}% of one core",
            w0.elapsed().as_secs_f64(),
            audio_secs / cpu.max(1e-9),
            100.0 * cpu / audio_secs.max(1e-9)
        );
        total_audio += audio_secs;
        total_cpu += cpu;
    }
    if a.rest.len() > 1 {
        println!(
            "total: {:.1}x real time, {:.1}% of one core",
            total_audio / total_cpu,
            100.0 * total_cpu / total_audio
        );
    }
    Ok(())
}

fn cpu_time() -> f64 {
    // SAFETY: getrusage fills the struct we pass.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

fn cmd_update(a: Args) -> Result<()> {
    let [file] = a.rest.as_slice() else { bail!("usage: mpradio update [--force] FILE.mpu") };
    let version = updater::install_file(&a.data_dir, Path::new(file), a.force)?;
    println!("{version} installed");
    control::send(&a.run_dir.join("ctl"), "restart").context("it will be used at the next start")
}

fn cmd_sbc_decode(a: Args) -> Result<()> {
    let [input, output] = a.rest.as_slice() else { bail!("usage: mpradio sbc-decode IN.sbc OUT.wav") };
    let data = std::fs::read(input)?;
    let mut dec = sbc::Decoder::new();
    let mut pcm = Vec::new();
    let h = sbc::decode_stream(&data, &mut dec, &mut pcm)?.context("empty SBC stream")?;
    let mut wav = Vec::from(output::wav::stream_header(h.sample_rate(), h.channels() as u16));
    let mut bytes = Vec::new();
    output::wav::pcm_bytes(&pcm, &mut bytes);
    let data_len = bytes.len() as u32;
    wav[4..8].copy_from_slice(&(36 + data_len).to_le_bytes());
    wav[40..44].copy_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(&bytes);
    std::fs::write(output, wav)?;
    println!("{:?}: {} frames per channel", h, pcm.len() / h.channels());
    Ok(())
}

fn main() {
    logger::init();
    let result = parse_args().and_then(|a| match a.cmd.as_str() {
        "run" => cmd_run(a),
        "play" => cmd_play(a),
        "bench" => cmd_bench(a),
        "ctl" => {
            let cmd = a.rest.join(" ");
            control::send(&a.run_dir.join("ctl"), &cmd)
        }
        "update" => cmd_update(a),
        "sbc-decode" => cmd_sbc_decode(a),
        other => bail!("unknown command {other}\n\n{USAGE}"),
    });
    if let Err(e) = result {
        eprintln!("mpradio: {e:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_config_is_cached_for_the_next_boot() {
        let base = std::env::temp_dir().join(format!("mpradio-cfg-{}", std::process::id()));
        let (data, stick, empty_stick) = (base.join("data"), base.join("usb"), base.join("usb2"));
        for d in [&data, &stick, &empty_stick] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(stick.join(USB_CONFIG), "[PIRATERADIO]\nfrequency=99.9\n").unwrap();
        let src = ConfigSource { data_dir: data.clone(), extra: None };

        assert!(!src.has_cache());
        assert_eq!(src.load(None).frequency, 107.0, "no stick, no cache: defaults");
        assert_eq!(src.load(Some(&stick)).frequency, 99.9);
        assert!(src.has_cache());
        assert_eq!(src.load(None).frequency, 99.9, "next boot, stick not detected yet");
        assert_eq!(src.load(Some(&empty_stick)).frequency, 107.0, "stick without config");
        assert!(!src.has_cache());
        std::fs::remove_dir_all(base).unwrap();
    }
}
