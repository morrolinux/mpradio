"""Crash-state replay of a QEMU blklogwrites log (dm-log-writes format).

The SD card is a single queue: QEMU completes one request at a time, in log order. A power cut
leaves the card with some prefix of the log applied, possibly with the last multi-sector write
torn (only its first k sectors written). For each such state of the /data partition:
  1. e2fsck -fy (journal replay + full check): anything beyond replay/summary counters = damage
  2. mpradio's files must be absent or complete and valid (JSON parses, config is A or B, never mixed)

usage: replay.py BASE_IMG LOG OUTDIR [--every N] [--torn K] [--workers W]
"""

import argparse
import json
import os
import random
import re
import struct
import subprocess
import sys
import tempfile
from concurrent.futures import ProcessPoolExecutor

from layout import data_partition
from plinv import playlist_problem

MAGIC = 0x6A736677736872
FLUSH, FUA, DISCARD, MARK = 1, 2, 4, 8

CFG_A = "[PIRATERADIO]\nfrequency=99.9\n[RDS]\nstationName=PLTEST\n"
CFG_B = "[PIRATERADIO]\nfrequency=104.3\n[RDS]\nstationName=STICK-B\n"
TRACKS = {f"t{i:02d}.mp3" for i in range(1, 21)}


def parse(path):
    with open(path, "rb") as f:
        buf = f.read()
    magic, version, nr, ss = struct.unpack_from("<QQQI", buf, 0)
    assert magic == MAGIC, hex(magic)
    entries = []
    pos = ss
    while pos + 32 <= len(buf):
        sector, nsec, flags, dlen = struct.unpack_from("<QQQQ", buf, pos)
        if flags & ~0xF or nsec > 1 << 20:
            break
        data_off = pos + ss
        nbytes = nsec * ss if not flags & DISCARD else 0
        if data_off + nbytes > len(buf):
            break  # last entry cut short by the kill
        entries.append((sector * ss, nsec * ss, flags, data_off))
        pos = data_off + ((nbytes + ss - 1) // ss) * ss
        if nsec == 0 and flags == 0 and sector == 0 and dlen == 0 and pos > ss * 2:
            break  # zeroed tail
    return buf, entries, ss, nr


def check(state_bytes, label):
    fd, path = tempfile.mkstemp(dir="/dev/shm", prefix="mpcrash")
    os.write(fd, state_bytes)
    os.close(fd)
    env = {**os.environ, "LC_ALL": "C"}
    try:
        p = subprocess.run(["e2fsck", "-fy", path], capture_output=True, text=True, env=env)
        noise = re.compile(
            r"^(e2fsck \d|Pass \d|.*: recovering journal|.*: \d+/\d+ files|.*clean,|"
            r"Free (blocks|inodes) count wrong|Clearing orphaned inode|Fix\? yes|.*FILE SYSTEM WAS MODIFIED|$)"
        )
        damage = [l for l in (p.stdout + p.stderr).splitlines() if not noise.match(l)]
        files = {}
        for name in ["position.json", "playlist.json", "usb.config"]:
            q = subprocess.run(["debugfs", "-R", f"cat /mpradio/{name}", path], capture_output=True, env=env)
            files[name] = None if b"File not found" in q.stderr or (not q.stdout and q.returncode) else q.stdout
        problems = []
        for name, raw in files.items():
            if raw is None:
                continue
            txt = raw.decode("utf-8", "replace")
            if name.endswith(".json"):
                try:
                    j = json.loads(txt)
                except ValueError as e:
                    problems.append(f"{name} corrupt ({e}): {txt[:80]!r}")
                    continue
                if name == "position.json" and (j.get("path") not in TRACKS or not isinstance(j.get("secs"), (int, float))):
                    problems.append(f"position.json bad content {txt[:80]!r}")
                if name == "playlist.json":
                    pp = playlist_problem(j)
                    if pp:
                        problems.append(f"playlist.json: {pp}")
            elif txt not in (CFG_A, CFG_B):
                problems.append(f"usb.config mixed/partial: {txt[:80]!r}")
        present = {k: v is not None for k, v in files.items()}
        return {"label": label, "rc": p.returncode, "damage": damage, "problems": problems, "present": present}
    finally:
        os.remove(path)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("base")
    ap.add_argument("log")
    ap.add_argument("out")
    ap.add_argument("--every", type=int, default=1)
    ap.add_argument("--torn", type=int, default=200, help="number of torn-write states to sample")
    ap.add_argument("--workers", type=int, default=4)
    ap.add_argument("--seed", type=int, default=1)
    a = ap.parse_args()
    rng = random.Random(a.seed)

    global DATA_OFF, DATA_LEN
    DATA_OFF, DATA_LEN = data_partition(a.base)
    buf, entries, ss, nr = parse(a.log)
    with open(a.base, "rb") as f:
        f.seek(DATA_OFF)
        cur = bytearray(f.read(DATA_LEN))

    outside = [e for e in entries if e[1] and not (DATA_OFF <= e[0] < DATA_OFF + DATA_LEN)]
    data_entries = [i for i, e in enumerate(entries) if e[1] and DATA_OFF <= e[0] < DATA_OFF + DATA_LEN]
    flushes = sum(1 for e in entries if e[2] & FLUSH)
    fua = sum(1 for e in entries if e[2] & FUA)
    print(f"{a.log}: {len(entries)} entries (super says {nr}), {len(data_entries)} writes to /data, "
          f"{len(outside)} elsewhere, {flushes} flush, {fua} FUA", flush=True)
    for off, n, fl, _ in outside[:10]:
        print(f"  write outside /data: offset {off} ({off // 512}) len {n}")

    torn_pick = set(rng.sample([i for i in data_entries if entries[i][1] > ss],
                               min(a.torn, sum(1 for i in data_entries if entries[i][1] > ss))))
    def states():
        yield bytes(cur), "base"
        for k, i in enumerate(data_entries):
            off, n, fl, doff = entries[i]
            rel = off - DATA_OFF
            if i in torn_pick:
                cut = rng.randrange(1, n // ss) * ss
                torn = bytearray(cur)
                torn[rel:rel + cut] = buf[doff:doff + cut]
                yield bytes(torn), f"entry {i} torn {cut // ss}/{n // ss} sectors"
            cur[rel:rel + n] = buf[doff:doff + n]
            if k % a.every == 0 or k == len(data_entries) - 1:
                yield bytes(cur), f"after entry {i}"

    # Bounded in flight: each state is a 64 MB copy.
    results = []
    with ProcessPoolExecutor(a.workers) as ex:
        pending = []
        for st, label in states():
            pending.append(ex.submit(check, st, label))
            if len(pending) >= a.workers * 2:
                results.append(pending.pop(0).result())
                if len(results) % 500 == 0:
                    print(f"  {len(results)} states checked", flush=True)
        results += [p.result() for p in pending]

    os.makedirs(a.out, exist_ok=True)
    with open(f"{a.out}/results.jsonl", "w") as f:
        for r in results:
            f.write(json.dumps(r) + "\n")
    bad = [r for r in results if r["damage"] or r["problems"]]
    print(f"{len(results)} crash states checked, {len(bad)} with problems", flush=True)
    for r in bad[:30]:
        print(" ", r["label"], r["damage"][:4], r["problems"][:4])


if __name__ == "__main__":
    sys.exit(main())
