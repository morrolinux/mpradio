"""Drive an mpradio image in QEMU raspi1ap over the serial console (run from the work dir made by setup.sh)."""

import re
import signal
import subprocess
import threading
import time

APPEND = (
    "root=/dev/mmcblk0p2 rootfstype=squashfs ro rootwait console=ttyAMA0,115200 quiet loglevel=3 "
    "initcall_blacklist=bcm2835_power_driver_init "
    "dwc_otg.fiq_enable=0 dwc_otg.fiq_fsm_enable=0 dwc_otg.nak_holdoff=0 MPRADIO_PIFMADV=/data/pace.sh"
)


class VM:
    def __init__(self, img, stick=None, logwrites=None, console_log=None):
        if logwrites:
            sd = (
                f"if=sd,driver=blklogwrites,file.driver=file,file.filename={img},"
                f"log.driver=file,log.filename={logwrites}"
            )
        else:
            sd = f"file={img},format=raw,if=sd"
        cmd = [
            "qemu-system-arm", "-M", "raspi1ap",
            "-kernel", "zImage", "-dtb", "bcm2708-rpi-b-plus.dtb",
            "-drive", sd, "-append", APPEND, "-nographic", "-serial", "stdio", "-monitor", "none",
            "-no-reboot",
        ]
        if stick:
            cmd += ["-drive", f"if=none,id=stick,file={stick},format=raw,readonly=on",
                    "-device", "usb-storage,drive=stick"]
        self.t0 = time.monotonic()
        self.p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        self.buf = b""
        self.lock = threading.Lock()
        self.log = open(console_log, "wb") if console_log else None
        threading.Thread(target=self._reader, daemon=True).start()

    def _reader(self):
        while True:
            b = self.p.stdout.read1(4096)
            if not b:
                return
            with self.lock:
                self.buf += b
            if self.log:
                self.log.write(b)
                self.log.flush()

    def text(self):
        with self.lock:
            return self.buf.decode("utf-8", "replace")

    def elapsed(self):
        return time.monotonic() - self.t0

    def wait(self, pattern, timeout, start=0):
        """Wait for regex in the console output after offset `start`. Returns the match or None."""
        rx = re.compile(pattern)
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            m = rx.search(self.text(), start)
            if m:
                return m
            if self.p.poll() is not None:
                return rx.search(self.text(), start)
            time.sleep(0.1)
        return None

    def send(self, line):
        self.p.stdin.write(line.encode() + b"\n")
        self.p.stdin.flush()

    def login(self, timeout=120):
        if not self.wait(r"login: ", timeout):
            return False
        self.send("root")
        if not self.wait(r"Password: ", 20):
            return False
        self.send("mpradio")
        return bool(self.wait(r"# ", 20))

    def run(self, cmd, timeout=30):
        """Run a shell command, return its output (between unique markers)."""
        tag = f"M{int(time.monotonic() * 1000) % 10**8}"
        start = len(self.text())
        self.send(f"echo {tag}B; {cmd}; echo {tag}E")
        end = time.monotonic() + timeout
        rx = re.compile(rf"\n{tag}B\r?\n(.*?)\r?\n?{tag}E", re.S)
        while time.monotonic() < end:
            m = rx.search(self.text(), start)
            if m:
                return m.group(1).replace("\r", "")
            if not self.alive():
                return None
            time.sleep(0.1)
        return None

    def power_cut(self):
        """SIGKILL QEMU: the guest gets no chance to flush or unmount."""
        if self.p.poll() is None:
            self.p.send_signal(signal.SIGKILL)
        self.p.wait()
        if self.log:
            self.log.close()

    def alive(self):
        return self.p.poll() is None
