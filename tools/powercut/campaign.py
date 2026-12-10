"""Power-cut campaign: boot, (maybe) observe, SIGKILL QEMU at a random moment, repeat on the same SD.

Every boot that reaches the shell checks how the previous cut was survived; after every cut
the host runs e2fsck on a copy of /data (journal replay + full check).

usage: campaign.py NAME CYCLES SEED
"""

import json
import os
import random
import re
import shutil
import subprocess
import sys
import time

from layout import data_partition
from vm import VM


name, cycles, seed = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
rng = random.Random(seed)
os.makedirs(name, exist_ok=True)
img = f"{name}/sd.img"
shutil.copy("base.img", img)
DATA_OFF, DATA_LEN = data_partition(img)
report = open(f"{name}/report.jsonl", "w")


def host_fsck(tag):
    part = f"{name}/p3.img"
    with open(img, "rb") as f:
        f.seek(DATA_OFF)
        data = f.read(DATA_LEN)
    with open(part, "wb") as f:
        f.write(data)
    p = subprocess.run(["e2fsck", "-fy", part], capture_output=True, text=True, env={**os.environ, "LC_ALL": "C"})
    out = p.stdout + p.stderr
    # Journal replay is the normal outcome; anything else is real damage.
    noise = re.compile(r"^(e2fsck \d|Pass \d|.*: recovering journal|.*: \d+/\d+ files|.*clean,|Free (blocks|inodes) count wrong|Fix\? yes|.*FILE SYSTEM WAS MODIFIED|$)")
    extra = [l for l in out.splitlines() if not noise.match(l) and "Pass " not in l]
    os.remove(part)
    return {"rc": p.returncode, "extra": extra}


def verify(v):
    """Checks run right after boot, about the previous power cut."""
    r = {}
    r["mount"] = v.run("grep ' /data ' /proc/mounts")
    r["dmesg"] = v.run("dmesg | grep -iE 'ext4|jbd2|error|corrupt|I/O' | grep -v 'mounted filesystem'")
    r["files"] = v.run("ls -l /data/mpradio /data/dropbear /data/seedrng /data/bluetooth 2>&1")
    r["position"] = v.run("cat /data/mpradio/position.json 2>&1")
    r["playlist"] = v.run("cat /data/mpradio/playlist.json 2>&1")
    r["usbcfg"] = v.run("cat /data/mpradio/usb.config 2>&1")
    r["dropbear"] = v.run("pidof dropbear >/dev/null && echo running || echo NOT-RUNNING")
    # mpradio may still be scanning the stick: give it a moment to start a track.
    for _ in range(30):
        log = v.run("cat /run/mpradio/mpradio.log") or ""
        if "playing" in log:
            break
        time.sleep(1)
    r["log"] = log
    return r


history = []  # (cycle, event) for the playlist invariant
prev_obs = None
for c in range(cycles):
    stick = rng.choice(["stick.img"] * 4 + ["stickB.img"])  # B: other frequency/PS
    mode = rng.choices(["early", "play", "spam"], [3, 6, 1])[0]
    cut = rng.uniform(0.3, 9.0) if mode == "early" else rng.uniform(5, 75)
    rec = {"cycle": c, "stick": stick, "mode": mode, "cut_after_s": round(cut, 2)}
    v = VM(img, stick, console_log=f"{name}/c{c:03d}.console")
    obs = []
    logged_in = False
    if mode != "early":
        logged_in = v.login(timeout=90)
        rec["login_s"] = round(v.elapsed(), 1)
        if logged_in:
            rec["verify"] = verify(v)
            rec["prev_obs"] = prev_obs
        while v.elapsed() < cut and v.alive():
            if mode == "spam" and logged_in and rng.random() < 0.5:
                v.send("mpradio ctl next")
            if logged_in:
                o = v.run("cat /data/mpradio/position.json; echo; grep -E 'playing|resuming' /run/mpradio/mpradio.log", 5)
                if o is not None:
                    obs.append({"t": round(v.elapsed(), 2), "out": o})
            time.sleep(rng.uniform(0.2, 2.0))
    while v.elapsed() < cut:
        time.sleep(0.05)
    rec["cut_at_s"] = round(v.elapsed(), 2)
    v.power_cut()
    rec["host_fsck"] = host_fsck(c)
    prev_obs = obs[-1] if obs else None
    report.write(json.dumps(rec) + "\n")
    report.flush()
    print(f"[{name}] cycle {c} {mode} cut {rec['cut_at_s']}s fsck rc={rec['host_fsck']['rc']} extra={rec['host_fsck']['extra'][:3]}", flush=True)

# Final boot: check the last cut too.
v = VM(img, "stick.img", console_log=f"{name}/final.console")
rec = {"cycle": "final", "prev_obs": prev_obs}
if v.login(timeout=90):
    rec["verify"] = verify(v)
v.power_cut()
report.write(json.dumps(rec) + "\n")
print(f"[{name}] done", flush=True)
