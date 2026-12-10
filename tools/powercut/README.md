# Power-cut tests (QEMU)

Two complementary tests of what survives pulling the plug. Both run the real SD image
in `qemu-system-arm -M raspi1ap`, with a USB stick image and a fake transmitter
(`pace.sh`, consumes audio at real time: QEMU cannot run PiFmAdv's DMA).

```sh
tools/dev.sh make image
tools/powercut/setup.sh /tmp/pc          # tracks, two sticks, base.img, kernel
cd /tmp/pc
P=~/git/mpradio/tools/powercut           # wherever the repo is
```

## A. Random power cuts (`campaign.py`)

Boots the same SD over and over and kills QEMU (SIGKILL) at a random moment: early boot
(fsck/mount/first writes), during playback, or while spamming `mpradio ctl next`.
Every boot that reaches the shell checks the previous cut: `/data` mounted ext4 rw,
kernel messages, state files valid, playlist invariant, playback resumed where it was.
After every cut the host runs `e2fsck -f` on a copy of `/data`.

```sh
python3 $P/campaign.py camp1 25 1        # name, cycles, seed (~1 min per cycle)
python3 $P/analyze.py camp1/report.jsonl
```

## B. Every possible cut point (`record.py` + `replay.py`)

QEMU's `blklogwrites` driver logs every SD write in order. The SD is a single queue and
the emulated card writes 512-byte sectors one at a time, so a power cut leaves exactly
some prefix of the log on the card. `replay.py` rebuilds the `/data` partition after
every single write and checks each state: `e2fsck -fy` (anything beyond journal replay,
orphan cleanup and free counters is damage) and mpradio's files (absent, or complete and
valid: JSON parses, the playlist is a round, the cached config is exactly one stick's).

```sh
python3 $P/record.py 1                   # fresh first boot -> clean poweroff
python3 $P/record.py 2                   # next boot, stick with another configuration
python3 $P/replay.py rec/base0.img rec/log1.bin rep1
python3 $P/replay.py rec/base1.img rec/log2.bin rep2
```

Not covered: a real SD card's controller (FTL) can lose or corrupt more than the
sectors being written when power drops. Use a good card; the read-only root and the
`/data` repair in `S01data` limit the damage.
