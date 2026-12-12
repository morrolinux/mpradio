# mpradio

Morrolinux's pirate radio: turns a Raspberry Pi (the original **Pi 1** included) into an
FM stereo + RDS transmitter. It plays music from a USB stick, or acts as a **Bluetooth
speaker** for your phone, and broadcasts it on FM.

> **mpradio is back, rewritten in Rust.** One static binary on a minimal, read-only Buildroot
> Linux: music in ~5 s from power-on on a Pi 1, native Bluetooth A2DP, safe to unplug, and a
> phone remote over Bluetooth LE with no app to install. See [PLAN.md](PLAN.md) for status,
> decisions and roadmap.
> The old C++ version is in the [`legacy`](https://github.com/morrolinux/mpradio/tree/legacy)
> branch; [mpradio-py](https://github.com/morrolinux/mpradio-py) is deprecated in favour of this.

## Features

- USB stick: mp3, m4a/aac, flac, ogg/vorbis, wav, alac; shuffle; every track played once
  before repeating; resumes the track *and position* after a reboot (CD-like)
- Bluetooth A2DP sink (native: no PulseAudio/PipeWire/bluez-alsa), pairing without PIN,
  track info from the phone shown over RDS, next/previous forwarded to the phone
- RDS: station name (PS), scrolling RadioText with a configurable pattern
- Read-only root filesystem and read-only USB mount: pulling the plug is safe
- Fast boot (BusyBox init, no systemd), transmitter restarted automatically if it dies
- Push button: next / pause / power off (and power on again), GPIO configurable
- Control FIFO: `mpradio ctl next|previous|pause|resume|rescan|reload|freq 101.5|poweroff|reboot`
- Phone remote over Bluetooth Low Energy, no app to install: open
  <https://morrolinux.github.io/mpradio/> in Chrome on Android (installable, works offline),
  see and reorder the play queue, search the stick (file and folder names), make playlists,
  skip and pause; frequency, gains, playback and RDS settings are in the ☰ menu.
  Playlists are kept on the radio, in `/data/mpradio/playlists.json`.
  Settings are saved to `/data/mpradio/mpradio.conf` (overrides the stick) and applied at once;
  protocol in `crates/mpradio/src/ble.rs` and `library.rs`, page in `remote/`
  (see [Connecting the remote automatically](#connecting-the-remote-automatically))
- Updates of mpradio without reflashing the SD card, from the USB stick or the network,
  with automatic rollback (see [Updating](#updating))
- Log: `tail -f /run/mpradio/mpradio.log` (ssh); every 30 s a CPU load line

FM transmission uses [PiFmAdv](https://github.com/miegl/PiFmAdv) on GPIO 4.
Its successor [txengine](https://github.com/miegl/txengine) does not support ARMv6 (Pi 1/Zero).

## Installing

Download `mpradio-*-armv6.img.xz` from the
[latest release](https://github.com/morrolinux/mpradio/releases/latest) and write it to an SD card
with Raspberry Pi Imager ("Use custom", no need to unpack it). It runs on the Pi 1 (A/B/A+/B+);
the Zero and Zero W share the same image but have not been tested.

> SSH is enabled on the Ethernet port with a public password (`root` / `mpradio`):
> do not connect the Pi to a network you do not trust.

## Connecting the remote automatically

While its page is open, the remote connects again by itself whenever it loses the radio. To also
connect when it is opened, without tapping Connect and choosing the radio each time, Chrome must
be allowed to remember the radio, which is still an experimental feature:

1. open `chrome://flags/#enable-experimental-web-platform-features` in Chrome on the phone;
2. set it to **Enabled** and restart Chrome;
3. open the remote and tap Connect one last time.

The flag turns on Chrome's other experimental web features too, for every site. Without it
everything else in the remote works the same. After tapping Disconnect, the remote stays
disconnected until you tap Connect or open it again.

## Updating

From 2.1.0 on, `mpradio` itself updates without touching the SD card (the rest of the system,
such as the kernel and BlueZ, still needs a new image). Playlist position and settings are kept.

- **USB stick**: copy `mpradio-update.mpu` from the
  [latest release](https://github.com/morrolinux/mpradio/releases/latest) to the root of the stick
  and plug it in. It is installed if newer, then ignored: no need to delete it.
- **Ethernet**: the radio looks for a new release once a day (`checkUpdates=false` in `[UPDATE]`
  turns it off) and logs it; install it with `mpradio ctl update`.
- **Phone**: the remote looks for updates by itself, offers them on its main page and sends them
  to the radio over Bluetooth, so the radio needs no network. Once seen with the phone online, an
  update can also be sent offline. Keep the page open and the phone near; if the connection
  drops, it resumes.
- **ssh**: `mpradio update [--force] FILE.mpu` (`--force` accepts the same or an older version).

Updates are signed: the radio refuses anything not signed with the project's key. A new version
must play for a minute to be kept; if it has not after three starts, the radio goes back to the
previous one by itself.

## Building

Everything builds inside a container (podman):

```sh
tools/dev.sh make test     # unit tests (SBC decoder checked against libsbc)
tools/dev.sh make arm      # static ARMv6 binary: target/arm-unknown-linux-musleabihf/release/mpradio
tools/dev.sh make update   # signed update file: .build/mpradio-update.mpu (needs the key, see below)
tools/dev.sh make image    # SD card image: .build/output/images/sdcard.img (first build: ~1 h)
```

Flash `sdcard.img` to an SD card (`dd` or Raspberry Pi Imager → "custom image").
The static binary also runs on an existing Raspberry Pi OS install, for quick tests:
`sudo ./mpradio run` (needs `pi_fm_adv` in `PATH`).

To release a version: set it in `Cargo.toml`, commit, then push an annotated tag `vX.Y.Z` whose
message is the release notes. [GitHub Actions](.github/workflows/release.yml) builds the image and
publishes the release, with the signed update file.

The signing key is in the `MPRADIO_SIGNING_KEY` Actions secret; its public half is
`crates/update/src/release.pub`, built into every radio. In a fork, make your own with
`cargo run -p mpradio-update -- keygen FILE`. If `mpradio` comes to need something new from the
system, raise `MIN_IMAGE` in the `Makefile`, so that older images refuse the update.

Try it on a PC without a Pi:

```sh
cargo run -- run --music-dir ~/Music --data-dir /tmp/mpradio --no-bt --output wav:- | ffplay -
```

## Configuration

Put `pirateradio.config` in the root of the USB stick (the format of the old versions still works):

```ini
[PIRATERADIO]
frequency=107.0       ; MHz
storageGain=1
btGain=1
treble=0              ; dB, high shelf at 3 kHz
;fmExtraArgs=--dev 75000 --mpx 30   ; extra PiFmAdv options (see [PROCESSING])

[PROCESSING]
; Look-ahead limiter: keeps the transmitter within its deviation. PiFmAdv
; boosts the treble (pre-emphasis) and does not limit it: without this, loud
; cymbals and sibilants over-deviate and receivers distort or briefly mute.
; It reads --mpx/--preemph from fmExtraArgs. With it on, raising --mpx (audio
; level, default 20) is safe: --mpx 30 is ~2 dB louder; --dev 75000 (the
; broadcast standard, PiFmAdv defaults to 50000) adds ~3.5 dB.
limiter=true
; Slow automatic gain control: brings quiet recordings up to the target level.
agc=false
agcTarget=-14         ; dBFS RMS
agcMaxBoost=12        ; dB

[PLAYLIST]
shuffle=true
persistentPlaylist=true
resumePlayback=true
fileFormat=all        ; or e.g. mp3,flac

[RDS]
stationName=MPRadio
rdsPattern=$ARTIST_NAME - $SONG_NAME   ; also $ALBUM_NAME $YEAR $GENRE $DURATION
updateInterval=3      ; seconds between scroll steps
charsJump=6
scrollPS=true         ; scroll the title in the 8-char PS too (many car radios only show PS)
pty=10
pi=1234

[BLUETOOTH]
name=MPRadio
enabled=true

[REMOTE]
; Push button between a GPIO and ground (internal pull-up, no resistor needed).
;   click = next track, double click = pause/resume, hold 1 s = power off
buttonGpio=3          ; BCM number. 3 = header pin 5 (default): it also powers
                      ; a halted Pi back on. Old mpradio wiring: 18 (pin 12).
                      ; Pi 1 model B rev 1: header pin 5 is GPIO 1. -1 = no button.
buttonChip=/dev/gpiochip0

[UPDATE]
checkUpdates=true     ; look for new releases daily, when on a network
```

Settings are merged in this order (later wins): built-in defaults, `pirateradio.config`
on the USB stick, `/data/mpradio/mpradio.conf`. The configuration is read at start-up:
after editing it, restart the radio (power cycle, or `mpradio ctl reboot` over ssh).

## Legal

Transmitting on FM broadcast frequencies without a licence is illegal in most countries.
The Pi outputs a square wave with strong harmonics: use a band-pass filter and keep the
power and antenna minimal. For experimentation only.
