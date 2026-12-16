#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-or-later
"""Probes of upstream CEC core bug B1 (tests/vm/cec-monitor-all.sh) on drm_dp_cec.c.

Runs as root inside a throwaway VM. dp-cec-fake (tests/vm/dp-cec-fake/) runs the kernel's
drm_dp_cec.c, the DP CEC tunnelling of amdgpu, i915 and nouveau, on an emulated DPCD and logs
every access to DP_CEC_TUNNELING_CONTROL (0x3001); cec-ctl (v4l-utils) is the CEC application.
Each probe passes only with cec-monitor-all.patch applied to the CEC core, and fails on a
kernel splat or a new taint. Output: one "VMTEST <label> <probe> PASS|FAIL[: why]" line each.

    cec_monitor_all.py --dp-ko PATH --label NAME [--cec-ko PATH]

Python 3 standard library only.
"""

import argparse
import errno
import os
import pty
import re
import signal
import subprocess
import sys
import threading
import time

BAD = re.compile(r"(?-i:BUG[: ])|WARNING:|Oops|KASAN|UBSAN|general protection|refcount_t:|ODEBUG|"
                 r"list_(add|del) corruption|circular locking|recursive locking|lock held|"
                 r"blocked for more than|Call Trace|use-after-free|double-free|kernel panic",
                 re.I)
TAINT_BAD = (1 << 4) | (1 << 5) | (1 << 7) | (1 << 9) | (1 << 14)  # M B D W L
HPD = "/sys/kernel/debug/dp_cec_fake/hpd"

CEC_KO = None  # --cec-ko: a cec.ko to load instead of the kernel's own
DP_KO = None  # --dp-ko: tests/vm/dp-cec-fake built for this kernel


class Fail(Exception):
    pass


def check(cond, what):
    if not cond:
        raise Fail(what)


def wait_until(pred, timeout, what, step=0.02):
    end = time.monotonic() + timeout
    while True:
        v = pred()
        if v:
            return v
        if time.monotonic() > end:
            raise Fail(f"timed out after {timeout:g} s waiting for {what}")
        time.sleep(step)


def run(*args, timeout=20):
    r = subprocess.run(args, stdin=subprocess.DEVNULL, capture_output=True, text=True,
                       timeout=timeout)
    return r.returncode, r.stdout + r.stderr


def info(msg):
    print(f"    info: {msg}", flush=True)


class Kmsg:
    """New /dev/kmsg records since construction."""

    def __init__(self):
        self.fd = os.open("/dev/kmsg", os.O_RDONLY | os.O_NONBLOCK)
        os.lseek(self.fd, 0, os.SEEK_END)
        self.lines = []

    def poll(self):
        while True:
            try:
                rec = os.read(self.fd, 8192).decode(errors="replace")
            except BlockingIOError:
                break
            except OSError as e:  # EPIPE: overwritten records
                if e.errno != errno.EPIPE:
                    raise
                continue
            text = rec.split(";", 1)[1] if ";" in rec else rec
            self.lines.append(text.split("\n", 1)[0])
        return self.lines

    def mark(self):
        return len(self.poll())

    def wait(self, pattern, timeout=5):
        rx = re.compile(pattern)
        return wait_until(lambda: any(rx.search(line) for line in self.poll()), timeout,
                          f"log line /{pattern}/")

    def bad(self):
        return [line for line in self.poll() if BAD.search(line)]

    def close(self):
        os.close(self.fd)


def taint():
    with open("/proc/sys/kernel/tainted") as f:
        return int(f.read())


def cec_devs():
    try:
        return sorted(os.listdir("/sys/bus/cec/devices"))
    except FileNotFoundError:
        return []


def cec_ctl(dev, *args, timeout=15):
    return run("cec-ctl", "-d", f"/dev/{dev}", *args, timeout=timeout)


class Proc:
    """A background command on a pty, so its output is line-buffered and readable live."""

    def __init__(self, *args):
        master, slave = pty.openpty()
        self.p = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=slave, stderr=slave,
                                  start_new_session=True)
        os.close(slave)
        self.master = master
        self.buf = ""
        self.lock = threading.Lock()
        self.t = threading.Thread(target=self._pump, daemon=True)
        self.t.start()

    def _pump(self):
        while True:
            try:
                data = os.read(self.master, 4096)
            except OSError:
                break
            if not data:
                break
            with self.lock:
                self.buf += data.decode(errors="replace").replace("\r", "")

    def wait_text(self, pattern, timeout=5):
        rx = re.compile(pattern)
        return wait_until(lambda: rx.search(self.buf), timeout, f"/{pattern}/ from {self.p.args[0]}")

    def stop(self):
        if self.p.poll() is None:
            self.p.send_signal(signal.SIGINT)
            try:
                self.p.wait(5)
            except subprocess.TimeoutExpired:
                self.p.kill()
                self.p.wait()
        self.t.join(2)
        try:
            os.close(self.master)
        except OSError:
            pass


class Ctx:
    def __init__(self, kmsg):
        self.kmsg = kmsg
        self.procs = []
        self.undo = []  # commands run at cleanup, after the processes

    def proc(self, *args):
        p = Proc(*args)
        self.procs.append(p)
        return p

    def cleanup(self):
        for p in self.procs:
            p.stop()
        for cmd in reversed(self.undo):
            run(*cmd, timeout=60)
        self.procs, self.undo = [], []


def load_cec():
    if os.path.exists("/sys/module/cec"):
        return
    if CEC_KO:
        run("modprobe", "rc_core")  # its dependency with CONFIG_MEDIA_CEC_RC, if present
        rc, out = run("insmod", CEC_KO)
        check(rc == 0, f"insmod {CEC_KO}: {out.strip()}")
    else:
        rc, out = run("modprobe", "cec")
        check(rc == 0, f"modprobe cec: {out.strip()}")


def dp_setup(ctx):
    """dp-cec-fake: drm_dp_cec.c's adapter on an emulated DPCD, HPD high."""
    load_cec()
    rc, out = run("modprobe", "drm_display_helper")
    check(rc == 0, f"modprobe drm_display_helper: {out}")
    before = set(cec_devs())
    rc, out = run("insmod", DP_KO)
    check(rc == 0, f"insmod {DP_KO}: {out}")
    ctx.undo.append(("rmmod", "dp_cec_fake"))
    dp_hpd(True)
    devs = wait_until(lambda: set(cec_devs()) - before, 5, "the DP adapter")
    dev = devs.pop()
    wait_until(lambda: os.path.exists(f"/dev/{dev}"), 5, f"/dev/{dev}")
    return dev


def dp_hpd(on):
    with open(HPD, "w") as f:
        f.write("1" if on else "0")


def dp_log(ctx, mark):
    """dp-cec-fake's 0x3001 and HPD-low lines since mark; drm_dp_dpcd_access() retries a
    failed access 32 times, so a run of equal lines becomes one "line (xN)"."""
    out = []
    for line in ctx.kmsg.poll()[mark:]:
        if not line.startswith("dp_cec_fake: ") or not ("0x3001" in line or "HPD low:" in line):
            continue
        line = line.split(": ", 1)[1]
        if out and out[-1][0] == line:
            out[-1][1] += 1
        else:
            out.append([line, 1])
    return [line if n == 1 else f"{line} (x{n})" for line, n in out]


def b1_dp_late_monitor(ctx):
    """Monitor-all opened on an enabled adapter reaches the driver (snooping on)."""
    dev = dp_setup(ctx)
    rc, out = cec_ctl(dev, "--playback")
    check(rc == 0 and "Logical Address          : 4" in out, f"--playback:\n{out}")
    m = ctx.kmsg.mark()
    mon = ctx.proc("cec-ctl", "-d", f"/dev/{dev}", "-M")
    mon.wait_text(r"Initial Event")
    time.sleep(0.5)
    on = dp_log(ctx, m)
    m2 = ctx.kmsg.mark()
    mon.stop()
    time.sleep(0.5)
    off = dp_log(ctx, m2)
    info(f"DPCD 0x3001 opening -M: {on or 'nothing'}; closing it: {off or 'nothing'}")
    check(any("snooping on" in line for line in on), "DP_CEC_SNOOPING_ENABLE never written")
    check(any("snooping off" in line for line in off), "snooping not turned off at close")


def b1_dp_close_hpd_low(ctx):
    """Monitor-all closed while HPD is low makes no AUX access to the absent sink."""
    dev = dp_setup(ctx)
    m0 = ctx.kmsg.mark()
    mon = ctx.proc("cec-ctl", "-d", f"/dev/{dev}", "-M")
    mon.wait_text(r"Initial Event")
    wait_until(lambda: any("snooping on" in line for line in dp_log(ctx, m0)), 3,
               "snooping on (adapter enabled by monitor-all)")
    m = ctx.kmsg.mark()
    dp_hpd(False)
    ctx.kmsg.wait(r"dp_cec_fake: HPD low")
    time.sleep(0.3)
    at_hpd = dp_log(ctx, m)
    m2 = ctx.kmsg.mark()
    mon.stop()
    time.sleep(0.5)
    at_close = dp_log(ctx, m2)
    info(f"DPCD at HPD low: {at_hpd or 'nothing'}; at -M close: {at_close or 'nothing'}")
    check(at_close == [], "AUX access to the absent sink when monitor-all closed")


PROBES = [("b1_dp_late_monitor", b1_dp_late_monitor), ("b1_dp_close_hpd_low", b1_dp_close_hpd_low)]


def alarm(signum, frame):
    raise Fail("probe timed out")


def run_one(label, name, fn, limit=90):
    kmsg = Kmsg()
    ctx = Ctx(kmsg)
    t_before = taint()
    why = None
    t0 = time.monotonic()
    signal.signal(signal.SIGALRM, alarm)
    signal.alarm(limit)
    try:
        fn(ctx)
    except Fail as e:
        why = str(e)
    except Exception as e:  # an unexpected errno is a failure of this probe, not the run
        why = f"{type(e).__name__}: {e}"
    finally:
        signal.alarm(0)
    try:
        ctx.cleanup()
    except Exception as e:
        why = why or f"cleanup: {e}"
    time.sleep(0.1)
    bad = kmsg.bad()
    if bad and not why:
        why = "kernel log: " + " | ".join(bad[:5])
    new_taint = (taint() & ~t_before) & TAINT_BAD
    if new_taint and not why:
        why = f"new taint 0x{new_taint:x}"
    took = time.monotonic() - t0
    if why:
        print(f"VMTEST {label} {name} FAIL ({took:.1f} s): {why}", flush=True)
        for line in kmsg.poll()[-40:]:
            print(f"    kmsg: {line}", flush=True)
    else:
        print(f"VMTEST {label} {name} PASS ({took:.1f} s)", flush=True)
    kmsg.close()
    return why is None


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--dp-ko", required=True, help="tests/vm/dp-cec-fake built for this kernel")
    ap.add_argument("--label", required=True)
    ap.add_argument("--cec-ko", help="load this cec.ko instead of the kernel's own")
    args = ap.parse_args()
    global CEC_KO, DP_KO
    CEC_KO, DP_KO = args.cec_ko, args.dp_ko
    if not os.path.ismount("/sys/kernel/debug"):
        subprocess.run(["mount", "-t", "debugfs", "debugfs", "/sys/kernel/debug"], check=True)
    print(f"VMTEST-START {args.label} {os.uname().release} cec={CEC_KO or 'stock'}", flush=True)
    ok = True
    for name, fn in PROBES:
        ok &= run_one(args.label, name, fn)
    print(f"VMTEST-END {args.label} {'PASS' if ok else 'FAIL'}", flush=True)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
