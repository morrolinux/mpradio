"""Summarize campaign reports: per boot, how the previous power cut was survived."""

import json
import re
import sys

from plinv import playlist_problem

TRACKS = {f"t{i:02d}.mp3" for i in range(1, 21)}
CFG = {"stick.img": "frequency=99.9", "stickB.img": "frequency=104.3"}

tot = {"cuts": 0, "boots_checked": 0, "fsck_damage": 0, "data_not_rw": 0, "kernel_errors": 0,
       "corrupt_files": 0, "resume_ok": 0, "resume_same_track_new_pos": 0, "resume_checked": 0,
       "resume_bad": 0, "playlist_bad": 0, "no_playback": 0, "dropbear_down": 0, "cfg_mismatch": 0}
issues = []
lags = []
for path in sys.argv[1:]:
    prev = None
    for line in open(path):
        r = json.loads(line)
        c = f"{path.split('/')[0]}#{r['cycle']}"
        if "host_fsck" in r:
            tot["cuts"] += 1
            if [l for l in r["host_fsck"]["extra"] if not l.startswith("Clearing orphaned inode")]:
                tot["fsck_damage"] += 1
                issues.append((c, "fsck", r["host_fsck"]["extra"]))
        v = r.get("verify")
        if v:
            tot["boots_checked"] += 1
            if not (v["mount"] or "").startswith("/dev/mmcblk0p3 /data ext4 rw"):
                tot["data_not_rw"] += 1
                issues.append((c, "mount", v["mount"]))
            dm = [l for l in (v["dmesg"] or "").splitlines()
                  if "disables delayed allocation" not in l and "recovery complete" not in l and l.strip()]
            if dm:
                tot["kernel_errors"] += 1
                issues.append((c, "dmesg", dm))
            log = v["log"] or ""
            if re.search(r"corrupt|cannot|ERROR", log):
                tot["corrupt_files"] += 1
                issues.append((c, "log", [l for l in log.splitlines() if re.search(r"corrupt|cannot|ERROR", l)]))
            for k in ("position", "playlist"):
                try:
                    json.loads(v[k])
                except Exception:
                    tot["corrupt_files"] += 1
                    issues.append((c, k, v[k]))
            try:
                pl = json.loads(v["playlist"])
                if playlist_problem(pl):
                    tot["playlist_bad"] += 1
                    issues.append((c, "playlist", v["playlist"]))
            except Exception:
                pass
            if r.get("stick") and CFG[r["stick"]] not in (v["usbcfg"] or ""):
                # The config is cached from the stick at mount time; verify runs after that.
                tot["cfg_mismatch"] += 1
                issues.append((c, "usb.config", v["usbcfg"]))
            if "running" != (v["dropbear"] or "").strip():
                tot["dropbear_down"] += 1
                issues.append((c, "dropbear", v["dropbear"]))
            m = re.search(r"playing (t\d+\.mp3)", log)
            if not m:
                tot["no_playback"] += 1
                issues.append((c, "no playback", log[-300:]))
            o = r.get("prev_obs")
            if m and o:
                tot["resume_checked"] += 1
                res = re.search(r"resuming at (\d+)s", log)
                track = m.group(1)
                try:
                    p = json.loads(o["out"].split("\n")[0])
                except Exception:
                    p = None
                played = re.findall(r"playing (t\d+\.mp3)", o["out"])
                cur = played[-1] if played else None
                secs = int(res.group(1)) if res else 0
                if p and track == p["path"] == cur:
                    lags.append(p["secs"] - secs)
                    # Must not go back more than one save (5 s) + rounding before what was on disk.
                    if secs >= p["secs"] - 1.0:
                        tot["resume_ok"] += 1
                    else:
                        tot["resume_bad"] += 1
                        issues.append((c, "resume went back", f"observed {p} resumed {track}@{secs}"))
                elif cur and track != cur:
                    # Track changed between the last observation and the cut: the next one is fine.
                    tot["resume_same_track_new_pos"] += 1
                    issues.append((c, "resume other track (check)", f"observed current {cur} pos {p} -> {track}@{secs}"))
                else:
                    tot["resume_ok"] += 1

print(json.dumps(tot, indent=1))
if lags:
    print(f"resume lag behind the last observed save: min {min(lags):.1f}s max {max(lags):.1f}s")
for i in issues:
    print(i)
