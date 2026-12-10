"""Record every SD write of a session, for replay.py.

record.py 1: first boot of a fresh image with stick A, `next` spam, playback, clean poweroff.
record.py 2: the next boot with stick B (different configuration), same steps.
"""

import os
import shutil
import sys
import time

from vm import VM

os.makedirs("rec", exist_ok=True)


def session(n, stick, spam):
    open(f"rec/log{n}.bin", "wb").close()
    v = VM("rec/sd.img", stick, logwrites=f"rec/log{n}.bin", console_log=f"rec/s{n}.console")
    assert v.login(90), "login"
    time.sleep(5)
    for i in range(spam):
        v.send("mpradio ctl next")
        time.sleep(0.3 + (i % 4) * 0.7)
    time.sleep(60)  # natural track changes and periodic position saves
    print(v.run("cat /run/mpradio/mpradio.log | tail -n 30; cat /data/mpradio/*.json"))
    v.send("mpradio ctl poweroff")
    v.wait(r"reboot: Power down|System halted", 60)
    time.sleep(2)
    v.power_cut()


if sys.argv[1] == "1":
    shutil.copy("base.img", "rec/sd.img")
    shutil.copy("base.img", "rec/base0.img")
    session(1, "stick.img", 20)
    shutil.copy("rec/sd.img", "rec/base1.img")
elif sys.argv[1] == "2":
    # Session 2 starts from the state left by session 1.
    shutil.copy("rec/base1.img", "rec/sd.img")
    session(2, "stickB.img", 8)
