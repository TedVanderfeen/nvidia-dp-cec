#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""VM test of kmod/nvidia-dp-cec.ko (design docs/reports/userspace-only-option.md §12 U5).

Runs as root inside a throwaway VM (tests/vm/run.sh). A fake daemon drives the uapi v3
protocol of include/uapi/nvidia-dp-cec.h with no GPU: it adds adapters under the PCI host
bridge 0000:00:00.0, answers every TRANSMIT with a TX_DONE and injects RX events, while
cec-ctl (v4l-utils) plays the CEC application on /dev/cecN. Each scenario starts from a
freshly inserted module and fails on any kernel splat (WARNING, BUG, KASAN, lockdep, ODEBUG)
or new taint. Output: one "VMTEST <label> <scenario> PASS|FAIL[: why]" line per scenario.

    ctl_client.py --ko PATH --label NAME [--cycles N] [--only SCENARIO...]

Python 3 standard library only.
"""

import argparse
import errno
import fcntl
import os
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import threading
import time
from collections import namedtuple

# ------------------------------------------------- uapi v3 (§4.1, nvidia-dp-cec.h)

VERSION = 3
IOC_HELLO = 0x40044E01
IOC_ADD = 0xC1004E07
IOC_REMOVE = 0x40044E08
IOC_SET_PA = 0x40084E09

HELLO_FMT = "<I"
ADD_FMT = "<64s32s128s8I"  # key name status caps flags card connector domain bus devfn id
REF_FMT = "<I"
PA_FMT = "<IHH"
REQ_FMT = "<IIIBB16s2x"  # type id value attempts len msg
EVT_FMT = "<IIIB16s3x"  # type id status len msg
for fmt, size in ((HELLO_FMT, 4), (ADD_FMT, 256), (REF_FMT, 4), (PA_FMT, 8), (REQ_FMT, 32),
                  (EVT_FMT, 32)):
    assert struct.calcsize(fmt) == size, fmt
REC = 32

REQ_ENABLE, REQ_MONITOR_ALL, REQ_LOG_ADDR_MASK, REQ_TRANSMIT = 1, 2, 3, 4
EVT_RX, EVT_TX_DONE = 1, 2
TX_OK, TX_ERROR, TX_NACK = 0, 1, 2
CAP_SNOOPING, CAP_MULTIPLE_LA = 1 << 0, 1 << 1
ADD_HAS_CONNECTOR, ADD_REATTACH_ONLY = 1 << 0, 1 << 1
GRACE_S = 10.0  # NVDPCEC_ORPHAN_GRACE_MS

CTL = "/dev/nvidia-dp-cec"
MOD = "nvidia_dp_cec"
KEY = "0000:00:00.0/dp-0x00000100"
KEY2 = "0000:00:00.0/dp-0x00000200"
BCAST = 1 << 15

# A kernel splat or a corrupted structure, anywhere in the log
BAD = re.compile(r"BUG[: ]|WARNING:|Oops|KASAN|UBSAN|general protection|refcount_t:|ODEBUG|"
                 r"list_(add|del) corruption|circular locking|recursive locking|lock held|"
                 r"blocked for more than|Call Trace|use-after-free|double-free|kernel panic",
                 re.I)
TAINT_BAD = (1 << 4) | (1 << 5) | (1 << 7) | (1 << 9) | (1 << 14)  # M B D W L

Req = namedtuple("Req", "type id value attempts msg")


class Fail(Exception):
    pass


def check(cond, what):
    if not cond:
        raise Fail(what)


def expect_errno(code, fn, *args):
    try:
        fn(*args)
    except OSError as e:
        check(e.errno == code, f"{fn.__name__}: {errno.errorcode.get(e.errno)} instead of "
                               f"{errno.errorcode[code]}")
        return
    raise Fail(f"{fn.__name__}: succeeded instead of {errno.errorcode[code]}")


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


# ------------------------------------------------------------------ kernel log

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
            # the message's first line; the rest are " KEY=value" dictionary lines
            text = rec.split(";", 1)[1] if ";" in rec else rec
            self.lines.append(text.split("\n", 1)[0])
        return self.lines

    def mark(self):
        return len(self.poll())

    def has(self, pattern, since=0):
        rx = re.compile(pattern)
        return any(rx.search(line) for line in self.poll()[since:])

    def wait(self, pattern, timeout=5):
        return wait_until(lambda: self.has(pattern), timeout, f"log line /{pattern}/")

    def count(self, pattern):
        rx = re.compile(pattern)
        return sum(1 for line in self.poll() if rx.search(line))

    def bad(self):
        return [line for line in self.poll() if BAD.search(line)]

    def close(self):
        os.close(self.fd)


def taint():
    with open("/proc/sys/kernel/tainted") as f:
        return int(f.read())


# ----------------------------------------------------------------- module, cec

def loaded():
    return os.path.exists(f"/sys/module/{MOD}")


CEC_KO = None  # --cec-ko: a cec.ko to load instead of the kernel's own
DP_KO = None  # --dp-ko: tests/vm/dp-cec-fake built for this kernel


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


def insmod(ko):
    # The driver core removes a driver's sysfs directory only at its kobject's release,
    # which CONFIG_DEBUG_KOBJECT_RELEASE delays by up to 4 s after rmmod; registering the
    # auxiliary driver again before that fails with EEXIST.
    wait_until(lambda: not os.path.exists(f"/sys/bus/auxiliary/drivers/{MOD}.cec"), 10,
               "the previous load's auxiliary driver to leave sysfs")
    load_cec()
    rc, out = run("insmod", ko)
    check(rc == 0, f"insmod: {out.strip()}")
    wait_until(lambda: os.path.exists(CTL), 5, CTL)


def rmmod():
    """rmmod's exit code and output; under CONFIG_DEBUG_KOBJECT_RELEASE it takes seconds."""
    return run("rmmod", MOD, timeout=60)


def refcnt():
    with open(f"/sys/module/{MOD}/refcnt") as f:
        return int(f.read())


def cec_status(dev):
    with open(f"/sys/kernel/debug/cec/{dev}/status") as f:
        return f.read()


def cec_dev(key):
    """cecN of the registered adapter with this key, or None (minors are not predictable
    under CONFIG_DEBUG_KOBJECT_RELEASE, which delays their release)."""
    try:
        names = os.listdir("/sys/kernel/debug/cec")
    except FileNotFoundError:
        return None
    for name in names:
        try:
            if f"key: {key}\n" in cec_status(name):
                return name if os.path.exists(f"/dev/{name}") else None
        except OSError:
            pass
    return None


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

    def out(self):
        with self.lock:
            return self.buf

    def wait_text(self, pattern, timeout=5):
        rx = re.compile(pattern)
        return wait_until(lambda: rx.search(self.out()), timeout,
                          f"/{pattern}/ from {self.p.args[0]}")

    def wait(self, timeout):
        try:
            rc = self.p.wait(timeout)
        except subprocess.TimeoutExpired:
            raise Fail(f"{' '.join(self.p.args)} still running after {timeout:g} s")
        self.t.join(2)
        return rc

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


# ----------------------------------------------------------------- fake daemon

def poll_reply(req):
    """Default TX_DONE: polls (address claiming) are NACKed, as for a free address."""
    return TX_NACK if len(req.msg) == 1 else TX_OK


class Daemon:
    """The daemon's half of /dev/nvidia-dp-cec. start() runs a responder thread that logs
    every request and answers each TRANSMIT through self.policy (status, or None to leave
    it pending) plus self.replies (opcode -> RX message sent after a TX_OK)."""

    def __init__(self, hello=True):
        self.fd = os.open(CTL, os.O_RDWR | os.O_NONBLOCK)
        self.reqs = []
        self.cv = threading.Condition()
        self.policy = poll_reply
        self.replies = {}
        self.thread = None
        self.stopping = False
        if hello:
            self.hello()

    # ioctls
    def hello(self, version=VERSION):
        fcntl.ioctl(self.fd, IOC_HELLO, struct.pack(HELLO_FMT, version))

    def add(self, key=KEY, name=b"", status=b"fake daemon\n", caps=CAP_SNOOPING,
            flags=ADD_HAS_CONNECTOR, card=0, conn=1, domain=0, bus=0, devfn=0):
        key = key.encode() if isinstance(key, str) else key
        buf = bytearray(struct.pack(ADD_FMT, key, name, status, caps, flags, card, conn,
                                    domain, bus, devfn, 0))
        fcntl.ioctl(self.fd, IOC_ADD, buf)
        return struct.unpack_from("<I", buf, 252)[0]

    def remove(self, aid):
        fcntl.ioctl(self.fd, IOC_REMOVE, struct.pack(REF_FMT, aid))

    def set_pa(self, aid, pa):
        fcntl.ioctl(self.fd, IOC_SET_PA, struct.pack(PA_FMT, aid, pa, 0))

    # records
    def event(self, etype, aid, status=0, msg=b""):
        return os.write(self.fd, struct.pack(EVT_FMT, etype, aid, status, len(msg), msg))

    def rx(self, aid, msg):
        return self.event(EVT_RX, aid, msg=bytes(msg))

    def tx_done(self, aid, status):
        return self.event(EVT_TX_DONE, aid, status=status)

    def read_reqs(self, size=REC * 8):
        data = os.read(self.fd, size)
        check(len(data) % REC == 0, f"read returned {len(data)} bytes")
        out = []
        for i in range(0, len(data), REC):
            t, aid, v, att, ln, msg = struct.unpack(REQ_FMT, data[i:i + REC])
            out.append(Req(t, aid, v, att, msg[:ln]))
        return out

    def drain(self):
        """Every queued request, without blocking."""
        out = []
        while True:
            try:
                out += self.read_reqs()
            except BlockingIOError:
                return out

    # responder
    def start(self):
        self.stopping = False
        self.thread = threading.Thread(target=self._respond, daemon=True)
        self.thread.start()

    def _respond(self):
        while not self.stopping:
            r, _, _ = select.select([self.fd], [], [], 0.02)
            if not r:
                continue
            try:
                reqs = self.read_reqs()
            except BlockingIOError:
                continue
            for req in reqs:
                with self.cv:
                    self.reqs.append(req)
                    self.cv.notify_all()
                if req.type != REQ_TRANSMIT:
                    continue
                status = self.policy(req)
                if status is None:
                    continue
                self.tx_done(req.id, status)
                if status == TX_OK and len(req.msg) > 1 and req.msg[1] in self.replies:
                    self.rx(req.id, self.replies[req.msg[1]])

    def mark(self):
        with self.cv:
            return len(self.reqs)

    def since(self, mark=0):
        with self.cv:
            return list(self.reqs[mark:])

    def wait_req(self, pred, timeout=5, mark=0, what="request"):
        end = time.monotonic() + timeout
        with self.cv:
            while True:
                for r in self.reqs[mark:]:
                    if pred(r):
                        return r
                left = end - time.monotonic()
                if left <= 0:
                    raise Fail(f"no {what} within {timeout:g} s; got {self.reqs[mark:]}")
                self.cv.wait(left)

    def stop(self):
        if self.thread:
            self.stopping = True
            self.thread.join(2)
            self.thread = None

    def close(self):
        self.stop()
        if self.fd is not None:
            os.close(self.fd)
            self.fd = None


def is_req(t, value=None, aid=None, msg=None):
    return lambda r: (r.type == t and (value is None or r.value == value)
                      and (aid is None or r.id == aid) and (msg is None or r.msg == bytes(msg)))


# ------------------------------------------------------------------- scenarios

def info(msg):
    print(f"    info: {msg}", flush=True)


class Ctx:
    def __init__(self, ko, kmsg):
        self.ko = ko
        self.kmsg = kmsg
        self.daemons = []
        self.procs = []
        self.fds = []
        self.undo = []  # commands run at cleanup, after the processes and files

    def daemon(self, **kw):
        h = Daemon(**kw)
        self.daemons.append(h)
        return h

    def proc(self, *args):
        p = Proc(*args)
        self.procs.append(p)
        return p

    def open_cec(self, dev):
        fd = os.open(f"/dev/{dev}", os.O_RDWR)
        self.fds.append(fd)
        return fd

    def close_fd(self, fd):
        self.fds.remove(fd)
        os.close(fd)

    def cleanup(self):
        for p in self.procs:
            p.stop()
        for h in self.daemons:
            h.close()
        for fd in self.fds:
            os.close(fd)
        for cmd in reversed(self.undo):
            run(*cmd, timeout=60)
        self.procs, self.daemons, self.fds, self.undo = [], [], [], []


def configured(ctx, caps=CAP_SNOOPING, monitor=False):
    """A daemon with KEY added, a physical address and cec-ctl --playback claiming LA 4.
    With monitor, cec-ctl -M runs from before the address, so MONITOR_ALL is on."""
    h = ctx.daemon()
    h.start()
    aid = h.add(caps=caps)
    dev = cec_dev(KEY)
    check(dev, "no /dev/cecN for the key")
    mon = None
    if monitor:
        mon = ctx.proc("cec-ctl", "-d", f"/dev/{dev}", "-M")
        mon.wait_text(r"Initial Event")
    h.set_pa(aid, 0x1000)
    rc, out = cec_ctl(dev, "--playback")
    check(rc == 0 and re.search(r"Logical Address\s+: 4 \(Playback Device 1\)", out),
          f"cec-ctl --playback: rc {rc}\n{out}")
    h.wait_req(is_req(REQ_LOG_ADDR_MASK, BCAST | 1 << 4), what="LOG_ADDR_MASK 0x8010")
    if monitor:
        h.wait_req(is_req(REQ_MONITOR_ALL, 1), what="MONITOR_ALL 1")
    return h, aid, dev, mon


def sc_load_unload(ctx):
    check(loaded() and os.path.exists(CTL), "module or control device missing after insmod")
    check(refcnt() == 0, f"refcnt {refcnt()} with nothing open")
    st = os.stat(CTL)
    check(st.st_mode & 0o777 == 0o600, f"{CTL} mode {oct(st.st_mode & 0o777)}")
    rc, out = rmmod()
    check(rc == 0, f"rmmod: {out}")
    check(not loaded() and not os.path.exists(CTL), "still present after rmmod")
    insmod(ctx.ko)
    rc, out = rmmod()
    check(rc == 0, f"second rmmod: {out}")


def sc_hello(ctx):
    h = ctx.daemon(hello=False)
    expect_errno(errno.EBUSY, os.open, CTL, os.O_RDWR)
    expect_errno(errno.EPROTO, h.add)
    expect_errno(errno.EPROTO, h.remove, 1)
    expect_errno(errno.EPROTO, h.set_pa, 1, 0x1000)
    expect_errno(errno.EPROTO, os.read, h.fd, REC)
    expect_errno(errno.EPROTO, os.write, h.fd, bytes(REC))
    expect_errno(errno.ENOTTY, fcntl.ioctl, h.fd, 0x40044E02, bytes(4))
    expect_errno(errno.ENOTTY, fcntl.ioctl, h.fd, 0x5401, bytes(64))  # TCGETS
    expect_errno(errno.EPROTONOSUPPORT, h.hello, 2)
    expect_errno(errno.EPROTONOSUPPORT, h.hello, 4)
    ctx.kmsg.wait(r"nvidia_dp_cec: daemon speaks interface \S+, module speaks 0\.3")
    expect_errno(errno.EPROTO, h.add)  # a rejected HELLO attaches nothing
    check(not ctx.kmsg.has(r"daemon attached"), "a rejected HELLO was logged as attached")
    h.hello(3)
    ctx.kmsg.wait(r"nvidia_dp_cec: daemon attached \(interface (version )?(0\.)?3\)")
    expect_errno(errno.EAGAIN, os.read, h.fd, REC)
    h.close()
    h2 = ctx.daemon(hello=False)  # the single opener is free again, HELLO needed again
    expect_errno(errno.EPROTO, h2.add)
    h2.hello()
    h2.add()


def sc_add_connector(ctx):
    h = ctx.daemon()
    aid = h.add(status=b"fake status line\n")
    check(aid >= 1, f"id {aid}")
    dev = cec_dev(KEY)
    check(dev, "no /dev/cecN")
    ctx.kmsg.wait(rf"nvidia_dp_cec: {dev}: registered {re.escape(KEY)} \(id {aid}\)")
    rc, out = cec_ctl(dev)
    check(rc == 0, f"cec-ctl: {out}")
    for want in (r"Driver Name\s+: nvidia_dp_cec\.cec", r"Adapter Name\s+: nvidia-dp-cec\n",
                 r"\n\s+Monitor All", r"\n\s+Needs HPD", r"\n\s+Connector Info",
                 r"DRM Connector Info\s+: card 0, connector 1",
                 r"Available Logical Addresses: 1\n", r"Physical Address\s+: f\.f\.f\.f"):
        check(re.search(want, out), f"cec-ctl lacks /{want}/:\n{out}")
    st = cec_status(dev)
    check(f"fake status line\nkey: {KEY}\norphaned: no\n" in st, f"debugfs status:\n{st}")
    path = os.path.realpath(f"/sys/bus/cec/devices/{dev}")
    check(re.search(r"/pci0000:00/0000:00:00\.0/nvidia_dp_cec\.cec\.\d+/", path),
          f"parent not the auxiliary device under 0000:00:00.0: {path}")
    expect_errno(errno.EEXIST, h.add)
    expect_errno(errno.EEXIST, h.add, KEY, b"", b"", 0, 0)  # other facts, still attached
    check(cec_devs() == [dev], f"devices {cec_devs()}")
    expect_errno(errno.EBUSY, os.open, CTL, os.O_RDWR)  # the opener is single
    check(refcnt() >= 1, "the open control device does not pin the module")


def sc_add_no_connector(ctx):
    h = ctx.daemon()
    aid = h.add(key=KEY2, name=b"DP-3", caps=CAP_MULTIPLE_LA, flags=0, card=7, conn=9)
    dev = cec_dev(KEY2)
    check(dev, "no /dev/cecN")
    rc, out = cec_ctl(dev)
    check(rc == 0, f"cec-ctl: {out}")
    for want in (r"Adapter Name\s+: DP-3\n", r"Available Logical Addresses: 4\n",
                 r"\n\s+Needs HPD", r"Connector Info\s+: None\n"):
        check(re.search(want, out), f"cec-ctl lacks /{want}/:\n{out}")
    for unwanted in (r"\n\s+Connector Info\n", r"DRM Connector Info", r"\n\s+Monitor All"):
        check(not re.search(unwanted, out), f"cec-ctl shows /{unwanted}/:\n{out}")
    check(aid >= 1, f"id {aid}")


def sc_add_errors(ctx):
    h = ctx.daemon()
    expect_errno(errno.EINVAL, h.add, b"")
    expect_errno(errno.EINVAL, h.add, KEY, b"", b"", 0, 1 << 2)
    expect_errno(errno.EINVAL, h.add, KEY, b"", b"", 0, 1 << 31)
    expect_errno(errno.ENODEV, h.add, KEY, b"", b"", 0, 0, 0, 0, 0, 0x42, 0)  # no bus 0x42
    expect_errno(errno.ENODEV, h.add, KEY, b"", b"", 0, 0, 0, 0, 0, 0, 0xff)  # no 00:1f.7
    expect_errno(errno.ENODEV, h.add, KEY, b"", b"", 0, 0, 0, 0, 1, 0, 0)  # no domain 1
    check(cec_devs() == [], f"devices after failed ADDs: {cec_devs()}")
    # unterminated text fields are cut at their last byte
    aid = h.add(key=b"K" * 64, name=b"N" * 32, status=b"S" * 128)
    dev = cec_dev("K" * 63)
    check(dev, "no adapter for the cut 63-byte key")
    rc, out = cec_ctl(dev)
    check(re.search(r"Adapter Name\s+: " + "N" * 31 + r"\n", out), f"name not cut:\n{out}")
    check("S" * 127 + "key: " in cec_status(dev), "status not cut")
    h.remove(aid)


def sc_enable_playback(ctx):
    h = ctx.daemon()
    h.start()
    aid = h.add()
    dev = cec_dev(KEY)
    rc, out = cec_ctl(dev)
    check(rc == 0, out)
    time.sleep(0.3)
    check(not any(r.type == REQ_ENABLE for r in h.since()),
          f"enabled without a physical address: {h.since()}")
    h.set_pa(aid, 0x1000)
    t0 = time.monotonic()
    rc, out = cec_ctl(dev, "--playback")
    took = time.monotonic() - t0
    check(rc == 0, f"cec-ctl --playback rc {rc}:\n{out}")
    check(re.search(r"Physical Address\s+: 1\.0\.0\.0", out), f"no 1.0.0.0:\n{out}")
    check(re.search(r"Logical Address\s+: 4 \(Playback Device 1\)", out), f"no LA 4:\n{out}")
    en = h.wait_req(is_req(REQ_ENABLE, 1, aid), what="ENABLE 1")
    poll = h.wait_req(is_req(REQ_TRANSMIT, aid=aid, msg=[0x44]), what="poll of LA 4")
    lam = h.wait_req(is_req(REQ_LOG_ADDR_MASK, BCAST | 1 << 4, aid), what="LOG_ADDR_MASK 0x8010")
    reqs = h.since()
    check(reqs.index(en) < reqs.index(poll) < reqs.index(lam), f"order: {reqs}")
    check(poll.attempts >= 1, f"poll attempts {poll.attempts}")
    # every TRANSMIT was answered at once, so no 2.1 s framework timeout was hit
    check(took < 2.0, f"--playback took {took:.2f} s")
    h.wait_req(is_req(REQ_TRANSMIT, msg=[0x4f, 0x84, 0x10, 0x00, 0x04]),
               what="REPORT_PHYSICAL_ADDR broadcast")
    st = cec_status(dev)
    check("enabled: 1" in st and "LA mask: 0x0010" in st, f"debugfs:\n{st}")
    # SET_PHYS_ADDR to invalid unconfigures and disables
    m = h.mark()
    h.set_pa(aid, 0xffff)
    h.wait_req(is_req(REQ_ENABLE, 0, aid), mark=m, what="ENABLE 0")


def tx_scenario(ctx, status, pattern):
    h, aid, dev, _ = configured(ctx)
    h.policy = lambda r: status if r.msg[1:2] == b"\x8f" else poll_reply(r)
    h.replies = {0x8f: [0x04, 0x90, 0x00]}  # REPORT_POWER_STATUS on, TV to LA 4
    m = h.mark()
    t0 = time.monotonic()
    rc, out = cec_ctl(dev, "-t0", "--give-device-power-status")
    took = time.monotonic() - t0
    r = h.wait_req(is_req(REQ_TRANSMIT, aid=aid, msg=[0x40, 0x8f]), mark=m,
                   what="TRANSMIT 40 8f")
    check(r.attempts >= 1, f"attempts {r.attempts}")
    check(re.search(pattern, out), f"cec-ctl lacks /{pattern}/ (rc {rc}):\n{out}")
    check(took < 2.0, f"cec-ctl took {took:.2f} s")


def sc_tx_ok(ctx):
    tx_scenario(ctx, TX_OK, r"REPORT_POWER_STATUS \(0x90\):\s+pwr-state: on")


def sc_tx_nack(ctx):
    tx_scenario(ctx, TX_NACK, r"Tx, Not Acknowledged \(1\), Max Retries")


def sc_tx_error(ctx):
    tx_scenario(ctx, TX_ERROR, r"Tx, Error \(1\), Max Retries")


def sc_rx_core(ctx):
    h, aid, dev, _ = configured(ctx)
    m = h.mark()
    check(h.rx(aid, [0x04, 0x83]) == REC, "short write")  # TV: GIVE_PHYSICAL_ADDR to LA 4
    h.wait_req(is_req(REQ_TRANSMIT, aid=aid, msg=[0x4f, 0x84, 0x10, 0x00, 0x04]), mark=m,
               what="the framework's REPORT_PHYSICAL_ADDR answer")


def sc_rx_monitor(ctx):
    h, aid, dev, _ = configured(ctx)
    mon = ctx.proc("cec-ctl", "-d", f"/dev/{dev}", "-m")
    mon.wait_text(r"Initial Event")
    h.rx(aid, [0x04, 0x46])  # GIVE_OSD_NAME
    h.rx(aid, [0x0f, 0x36])  # STANDBY, broadcast
    mon.wait_text(r"Received from TV to Playback Device 1 \(0 to 4\): GIVE_OSD_NAME \(0x46\)")
    mon.wait_text(r"Received from TV to all \(0 to 15\): STANDBY \(0x36\)")


def sc_monitor_all(ctx):
    h = ctx.daemon()
    h.start()
    aid = h.add(caps=CAP_SNOOPING)
    dev = cec_dev(KEY)
    mon = ctx.proc("cec-ctl", "-d", f"/dev/{dev}", "-M")
    mon.wait_text(r"Initial Event")
    h.set_pa(aid, 0x1000)
    h.wait_req(is_req(REQ_MONITOR_ALL, 1, aid), what="MONITOR_ALL 1")
    h.rx(aid, [0x05, 0x8f])  # TV to the audio system: not for this adapter
    mon.wait_text(r"Received from TV to Audio System \(0 to 5\): GIVE_DEVICE_POWER_STATUS")
    m = h.mark()
    mon.stop()
    h.wait_req(is_req(REQ_MONITOR_ALL, 0, aid), mark=m, what="MONITOR_ALL 0")
    # without CAP_SNOOPING there is no monitor-all mode
    aid2 = h.add(key=KEY2, caps=0, flags=0)
    dev2 = cec_dev(KEY2)
    h.set_pa(aid2, 0x2000)
    mon2 = ctx.proc("cec-ctl", "-d", f"/dev/{dev2}", "-M")
    time.sleep(0.5)
    mon2.stop()
    check(not any(r.type == REQ_MONITOR_ALL and r.id == aid2 for r in h.since()),
          f"MONITOR_ALL for an adapter without CAP_SNOOPING:\n{mon2.out()}")


def sc_remove(ctx):
    h = ctx.daemon()
    a = h.add()
    b = h.add(key=KEY2, flags=0)
    dev_a, dev_b = cec_dev(KEY), cec_dev(KEY2)
    check(dev_a and dev_b and dev_a != dev_b, f"devices {dev_a} {dev_b}")
    h.remove(b)
    ctx.kmsg.wait(rf"{dev_b}: unregistered {re.escape(KEY2)} \(id {b}\): removed by the daemon")
    wait_until(lambda: not os.path.exists(f"/dev/{dev_b}"), 5, f"/dev/{dev_b} to go")
    check(cec_dev(KEY) == dev_a, "the other adapter went too")
    expect_errno(errno.ENOENT, h.remove, b)
    expect_errno(errno.ENOENT, h.set_pa, b, 0x1000)
    expect_errno(errno.ENOENT, h.remove, 4242)
    expect_errno(errno.ENOENT, h.set_pa, 4242, 0x1000)
    check(h.rx(b, [0x04, 0x83]) == REC, "event for a removed id not consumed")
    check(h.tx_done(4242, TX_OK) == REC, "event for an unknown id not consumed")
    c = h.add(key=KEY2, flags=0)  # the key is free again; ids are never reused
    check(c not in (a, b) and c > b, f"re-added id {c} (old {a}, {b})")


def sc_remove_while_open(ctx):
    """REMOVE while cec-ctl -M holds /dev/cecN in monitor-all mode: closing it afterwards
    calls adap_monitor_all_enable(false) after unregistering on kernels before 5.19."""
    h, aid, dev, mon = configured(ctx, monitor=True)
    hold = ctx.open_cec(dev)
    h.remove(aid)
    ctx.kmsg.wait(r"removed by the daemon")
    check(not os.path.exists(f"/dev/{dev}"), f"/dev/{dev} still there")
    mon.stop()
    ctx.close_fd(hold)
    rc, out = cec_ctl(dev, timeout=5)
    check(rc != 0, "cec-ctl works on a removed adapter")
    wait_until(lambda: refcnt() == 1, 10, "the cec device references to go")  # the daemon


def sc_orphan_reattach(ctx):
    h, aid, dev, mon = configured(ctx, monitor=True)
    rdev = os.stat(f"/dev/{dev}").st_rdev
    # a transmit still pending when the daemon goes ends with an error at once
    h.policy = lambda r: None if r.msg[1:2] == b"\x8f" else poll_reply(r)
    tx = ctx.proc("cec-ctl", "-d", f"/dev/{dev}", "-t0", "--give-device-power-status")
    h.wait_req(is_req(REQ_TRANSMIT, aid=aid, msg=[0x40, 0x8f]), what="TRANSMIT 40 8f")
    h.close()
    t_close = time.monotonic()
    tx.wait(1.5)
    check(re.search(r"Tx, Error", tx.out()), f"pending transmit:\n{tx.out()}")
    ctx.kmsg.wait(r"daemon closed the control device; 1 adapter\(s\) orphaned, unregistered "
                  r"in 10000 ms unless re-added")
    check("orphaned: yes" in cec_status(dev), "debugfs does not say orphaned")
    # no daemon: transmits fail without reaching anyone
    rc, out = cec_ctl(dev, "-t0", "--give-device-power-status", timeout=5)
    check(not re.search(r"REPORT_POWER_STATUS|Not Acknowledged", out),
          f"transmit while orphaned:\n{out}")
    h2 = ctx.daemon()
    m = h2.mark()
    expect_errno(errno.ENOENT, h2.remove, aid)  # an orphan is unknown until re-added
    expect_errno(errno.ENOENT, h2.set_pa, aid, 0x2000)
    h2.start()
    aid2 = h2.add(status=b"restarted daemon\n")
    check(aid2 == aid, f"re-attach returned id {aid2}, not {aid}")
    check(time.monotonic() - t_close < GRACE_S - 2, "re-attach came too late to test")
    ctx.kmsg.wait(rf"{dev}: re-attached {re.escape(KEY)} \(id {aid}\)")
    wait_until(lambda: len(h2.since(m)) >= 3, 3, "three replayed requests")
    got = [(r.type, r.id, r.value) for r in h2.since(m)[:3]]
    want = [(REQ_ENABLE, aid, 1), (REQ_MONITOR_ALL, aid, 1),
            (REQ_LOG_ADDR_MASK, aid, BCAST | 1 << 4)]
    check(got == want, f"replay {got}, expected {want}")
    check(os.stat(f"/dev/{dev}").st_rdev == rdev and cec_dev(KEY) == dev, "not the same node")
    st = cec_status(dev)
    check("restarted daemon\nkey: " in st and "orphaned: no" in st, f"debugfs:\n{st}")
    h2.policy = poll_reply
    h2.replies = {0x8f: [0x04, 0x90, 0x00]}
    rc, out = cec_ctl(dev, "-t0", "--give-device-power-status")
    check("pwr-state: on" in out, f"transmit after re-attach:\n{out}")
    # the grace timer must leave a re-attached adapter alone
    time.sleep(max(0.0, t_close + GRACE_S + 1.0 - time.monotonic()))
    check(cec_dev(KEY) == dev, "re-attached adapter unregistered by the grace timer")
    check(not ctx.kmsg.has(r"not re-added"), "grace timer removed something")


def changed_scenario(ctx, **changed):
    h, aid, dev, mon = configured(ctx)
    h.close()
    ctx.kmsg.wait(r"1 adapter\(s\) orphaned")
    h2 = ctx.daemon()
    aid2 = h2.add(**changed)
    check(aid2 != aid and aid2 > aid, f"id {aid2} after id {aid}")
    ctx.kmsg.wait(rf"unregistered {re.escape(KEY)} \(id {aid}\): re-added with other caps, "
                  r"flags, connector or PCI address")
    ctx.kmsg.wait(rf"registered {re.escape(KEY)} \(id {aid2}\)")
    check(not ctx.kmsg.has(r"re-attached"), "re-attached despite changed facts")
    time.sleep(0.5)
    reqs = h2.drain()
    check(reqs == [], f"replay for a fresh adapter: {reqs}")
    dev2 = cec_dev(KEY)
    check(dev2, "no device for the fresh adapter")
    check("orphaned: no" in cec_status(dev2), "fresh adapter orphaned")
    rc, out = cec_ctl(dev2)
    check(re.search(r"Physical Address\s+: f\.f\.f\.f", out) and
          re.search(r"Logical Addresses\s+: 0", out), f"fresh adapter not unconfigured:\n{out}")
    return out


def sc_orphan_changed_connector(ctx):
    out = changed_scenario(ctx, conn=2)
    check(re.search(r"DRM Connector Info\s+: card 0, connector 2", out), out)


def sc_orphan_changed_caps(ctx):
    out = changed_scenario(ctx, caps=0)
    check(not re.search(r"\n\s+Monitor All", out), out)


def sc_orphan_changed_while_open(ctx):
    """The replaced orphan's node is still open in monitor-all mode; closing it afterwards
    calls into the unregistered adapter on kernels before 5.19."""
    h, aid, dev, mon = configured(ctx, monitor=True)
    h.close()
    ctx.kmsg.wait(r"1 adapter\(s\) orphaned")
    h2 = ctx.daemon()
    h2.start()
    aid2 = h2.add(conn=2)
    check(aid2 > aid, f"id {aid2} after {aid}")
    ctx.kmsg.wait(r"re-added with other caps")
    dev2 = cec_dev(KEY)  # may reuse the minor: it is freed at unregister
    check(dev2, "no node for the fresh adapter")
    mon.stop()
    h2.set_pa(aid2, 0x1000)
    rc, out = cec_ctl(dev2, "--playback")
    check(rc == 0 and "Logical Address          : 4" in out, f"fresh adapter:\n{out}")


def sc_orphan_timeout(ctx):
    h, aid, dev, mon = configured(ctx)
    h.close()
    t_close = time.monotonic()
    ctx.kmsg.wait(r"1 adapter\(s\) orphaned")
    time.sleep(GRACE_S - 3)
    check(cec_dev(KEY) == dev, "unregistered before the grace ran out")
    ctx.kmsg.wait(rf"{dev}: unregistered {re.escape(KEY)} \(id {aid}\): not re-added within "
                  r"10000 ms", timeout=6)
    took = time.monotonic() - t_close
    check(GRACE_S - 0.5 < took < GRACE_S + 3, f"unregistered after {took:.1f} s")
    wait_until(lambda: not os.path.exists(f"/dev/{dev}"), 5, f"/dev/{dev} to go")
    check(cec_devs() == [] or cec_dev(KEY) is None, "adapter still registered")
    h2 = ctx.daemon()
    aid2 = h2.add()
    check(aid2 > aid, f"id {aid2} after expiry")
    check(not ctx.kmsg.has(r"re-attached"), "re-attached after expiry")
    time.sleep(0.3)
    check(h2.drain() == [], "replay after expiry")


def sc_rmmod_pinned(ctx):
    h, aid, dev, mon = configured(ctx)
    rc, out = rmmod()
    check(rc != 0 and loaded(), f"rmmod succeeded with the control device open: {out}")
    mon = ctx.proc("cec-ctl", "-d", f"/dev/{dev}", "-m")
    mon.wait_text(r"Initial Event")
    h.close()
    ctx.kmsg.wait(r"1 adapter\(s\) orphaned")
    check(refcnt() >= 1, f"refcnt {refcnt()} with /dev/{dev} open")
    rc, out = rmmod()
    check(rc != 0 and loaded(), f"rmmod succeeded with /dev/{dev} open: {out}")
    check(re.search(r"in use", out), f"rmmod: {out}")
    check(cec_dev(KEY) == dev, "adapter gone after the refused rmmod")
    fd = ctx.open_cec(dev)  # a plain open pins it too
    mon.stop()
    rc, out = rmmod()
    check(rc != 0 and loaded(), f"rmmod succeeded with an open fd on /dev/{dev}: {out}")
    ctx.close_fd(fd)
    wait_until(lambda: refcnt() == 0, 5, "refcnt 0")
    rc, out = rmmod()
    check(rc == 0, f"rmmod after closing: {out}")
    ctx.kmsg.wait(rf"unregistered {re.escape(KEY)} \(id {aid}\): module unload")
    check(not loaded() and not os.path.exists(f"/dev/{dev}"), "leftovers after rmmod")


def sc_rmmod_after_close(ctx):
    h, aid, dev, mon = configured(ctx)
    h.add(key=KEY2, flags=0)
    h.close()
    ctx.kmsg.wait(r"2 adapter\(s\) orphaned")
    t0 = time.monotonic()
    rc, out = rmmod()
    check(rc == 0, f"rmmod: {out}")
    check(ctx.kmsg.count(r"\): module unload$") == 2, "not both adapters unregistered")
    check(not loaded() and cec_devs() == [], f"leftovers: {cec_devs()}")
    # CONFIG_DEBUG_KOBJECT_RELEASE delays each release in the chain by up to 4 s
    check(time.monotonic() - t0 < 45, "rmmod took too long")
    check(not ctx.kmsg.has(r"not re-added"), "grace timer ran after unload")


def sc_bad_inputs(ctx):
    h = ctx.daemon()
    aid = h.add(flags=0)
    expect_errno(errno.EINVAL, os.read, h.fd, REC - 1)  # short read
    expect_errno(errno.EINVAL, os.read, h.fd, 1)
    expect_errno(errno.EAGAIN, os.read, h.fd, REC)
    expect_errno(errno.EINVAL, os.write, h.fd, bytes(REC - 1))  # wrong-size writes
    expect_errno(errno.EINVAL, os.write, h.fd, bytes(REC + 1))
    expect_errno(errno.EINVAL, os.write, h.fd, bytes(1))
    check(os.write(h.fd, b"") == 0, "empty write")
    # skipped, consumed records
    check(h.rx(4242, [0x04, 0x83]) == REC, "unknown id")
    check(h.tx_done(aid, TX_OK) == REC, "TX_DONE with nothing pending")
    check(h.event(9, aid) == REC, "unknown event type")
    check(h.event(EVT_RX, aid, msg=b"") == REC, "RX of length 0")
    bad = struct.pack("<IIIB16s3x", EVT_RX, aid, 0, 17, bytes(16))
    check(os.write(h.fd, bad) == REC, "RX of length 17")
    check(os.write(h.fd, bad * 3) == 3 * REC, "batch of three records")
    # a read buffer one byte longer than a record takes whole records only
    h.set_pa(aid, 0x1000)
    dev = cec_dev(KEY)
    mon = ctx.proc("cec-ctl", "-d", f"/dev/{dev}", "-M")  # caps SNOOPING: enables
    mon.wait_text(r"Initial Event")
    wait_until(lambda: select.select([h.fd], [], [], 0)[0], 3, "a request")
    data = os.read(h.fd, REC + 1)
    check(len(data) == REC, f"read of {REC + 1} returned {len(data)}")
    expect_errno(errno.EFAULT, fcntl.ioctl, h.fd, IOC_HELLO, 0)  # NULL argument
    rc, out = cec_ctl(dev)
    check(rc == 0, "adapter broken after bad input")


def sc_queue_full(ctx):
    """22 orphans re-attached at once queue 66 replay requests; the queue holds 64. While it
    is full, a CEC op that needs the daemon fails, and it works again once drained."""
    n = 22
    keys = [f"0000:00:00.0/dp-0x{0x1000 + i:08x}" for i in range(n)]
    h = ctx.daemon()
    ids = [h.add(key=k, caps=0, flags=0) for k in keys]
    h.close()
    ctx.kmsg.wait(rf"{n} adapter\(s\) orphaned")
    h2 = ctx.daemon()
    for k, aid in zip(keys, ids):
        check(h2.add(key=k, caps=0, flags=0) == aid, f"re-attach of {k}")
    check(select.select([h2.fd], [], [], 0)[0], "poll does not report the queue")
    # full: enabling the first adapter is refused, nothing more is queued
    h2.set_pa(ids[0], 0x1000)
    dev0 = cec_dev(keys[0])
    rc, out = cec_ctl(dev0, "--playback", timeout=10)
    reqs = []
    while True:
        try:
            got = h2.read_reqs(REC * 64)
        except BlockingIOError:
            break
        check(1 <= len(got) <= 64, f"read returned {len(got)} records")
        reqs += got
    want = [(t, aid, v) for aid in ids for t, v in ((REQ_ENABLE, 0), (REQ_MONITOR_ALL, 0),
                                                    (REQ_LOG_ADDR_MASK, BCAST))][:64]
    got = [(r.type, r.id, r.value) for r in reqs]
    check(got == want, f"{len(got)} records, expected the first 64 replays: {got[60:]}")
    check(not select.select([h2.fd], [], [], 0)[0], "poll still readable when empty")
    st = cec_status(dev0)
    check("enabled: 0" in st, f"enabled while the queue was full:\n{st}")
    # drained: a new physical address enables it
    h2.start()
    h2.set_pa(ids[0], 0xffff)
    h2.set_pa(ids[0], 0x1000)
    rc, out = cec_ctl(dev0, "--playback")
    check(rc == 0 and "Logical Address          : 4" in out, f"--playback after drain:\n{out}")
    h2.wait_req(is_req(REQ_ENABLE, 1, ids[0]), what="ENABLE 1 after drain")


def reattach_only_setup(ctx, **facts):
    h = ctx.daemon()
    h.start()
    aid = h.add(**facts)
    dev = cec_dev(KEY)
    h.set_pa(aid, 0x1000)
    rc, out = cec_ctl(dev, "--playback")
    check(rc == 0, f"--playback:\n{out}")
    h.close()
    ctx.kmsg.wait(r"1 adapter\(s\) orphaned")
    return aid, dev, time.monotonic()


def sc_reattach_only(ctx):
    aid, dev, _ = reattach_only_setup(ctx, flags=0, caps=CAP_SNOOPING)
    h = ctx.daemon()
    m = h.mark()
    h.start()
    aid2 = h.add(flags=ADD_REATTACH_ONLY, caps=CAP_SNOOPING)
    check(aid2 == aid, f"id {aid2}, not {aid}")
    ctx.kmsg.wait(rf"{dev}: re-attached {re.escape(KEY)} \(id {aid}\)")
    wait_until(lambda: len(h.since(m)) >= 3, 3, "three replayed requests")
    got = [(r.type, r.value) for r in h.since(m)[:3]]
    check(got == [(REQ_ENABLE, 1), (REQ_MONITOR_ALL, 0), (REQ_LOG_ADDR_MASK, BCAST | 1 << 4)],
          f"replay {got}")
    check("orphaned: no" in cec_status(dev), "still orphaned")
    expect_errno(errno.EEXIST, h.add, KEY, b"", b"", CAP_SNOOPING, 0)


def sc_reattach_only_none(ctx):
    h = ctx.daemon()
    expect_errno(errno.ENOENT, h.add, KEY, b"", b"", CAP_SNOOPING, ADD_REATTACH_ONLY)
    expect_errno(errno.ENOENT, h.add, KEY, b"", b"", CAP_SNOOPING,
                 ADD_REATTACH_ONLY | ADD_HAS_CONNECTOR, 0, 1)
    check(cec_devs() == [] and not ctx.kmsg.has(r"registered"), "something was registered")
    aid = h.add(flags=0)  # attached, not orphaned
    with_conn = h.add(key=KEY2)
    check(with_conn > aid, "ids")
    expect_errno(errno.ENOENT, h.add, KEY, b"", b"", CAP_SNOOPING, ADD_REATTACH_ONLY)
    check(not ctx.kmsg.has(r"unregistered|re-attached"), "an attached adapter was touched")


def sc_reattach_only_mismatch(ctx):
    aid, dev, t_close = reattach_only_setup(ctx, flags=ADD_HAS_CONNECTOR, conn=1)
    m = ctx.kmsg.mark()
    h = ctx.daemon()
    # the orphan has a connector: a re-attach without it does not match
    expect_errno(errno.ENOENT, h.add, KEY, b"", b"", CAP_SNOOPING, ADD_REATTACH_ONLY)
    # other caps, another connector
    expect_errno(errno.ENOENT, h.add, KEY, b"", b"", 0, ADD_REATTACH_ONLY | ADD_HAS_CONNECTOR,
                 0, 1)
    expect_errno(errno.ENOENT, h.add, KEY, b"", b"", CAP_SNOOPING,
                 ADD_REATTACH_ONLY | ADD_HAS_CONNECTOR, 0, 2)
    check(cec_dev(KEY) == dev and "orphaned: yes" in cec_status(dev), "orphan touched")
    check(not ctx.kmsg.has(r"re-attached|registered", m), "orphan touched (log)")
    time.sleep(0.3)
    check(h.drain() == [], "requests after failed REATTACH_ONLY")
    ctx.kmsg.wait(rf"unregistered {re.escape(KEY)} \(id {aid}\): not re-added within 10000 ms",
                  timeout=GRACE_S + 3)
    took = time.monotonic() - t_close
    check(GRACE_S - 0.5 < took < GRACE_S + 3, f"expired after {took:.1f} s")


def cycle(ctx, i):
    insmod(ctx.ko)
    h = Daemon()
    h.start()
    a = h.add(caps=CAP_SNOOPING)
    b = h.add(key=KEY2, flags=0, caps=CAP_SNOOPING | CAP_MULTIPLE_LA)
    dev_a, dev_b = cec_dev(KEY), cec_dev(KEY2)
    h.set_pa(a, 0x1000)
    h.set_pa(b, 0x2000)
    rc, out = cec_ctl(dev_a, "--playback")
    check(rc == 0, f"cycle {i}: --playback: {out}")
    mon = Proc("cec-ctl", "-d", f"/dev/{dev_b}", "-M") if i % 2 else None
    if mon:
        mon.wait_text(r"Initial Event")
    h.rx(a, [0x04, 0x83])
    h.remove(b)  # with cec-ctl -M still holding /dev/cecN on odd cycles
    if mon:
        mon.stop()
    if i % 5 == 4:  # orphan, re-attach, remove
        h.close()
        h = Daemon()
        h.start()
        check(h.add(caps=CAP_SNOOPING) == a, f"cycle {i}: re-attach")
        h.remove(a)
    h.close()
    rc, out = rmmod()
    check(rc == 0, f"cycle {i}: rmmod: {out}")


def sc_cycles(ctx, n):
    rc, out = rmmod()
    check(rc == 0, f"rmmod: {out}")
    for i in range(n):
        cycle(ctx, i)
    check(ctx.kmsg.count(r"nvidia_dp_cec: daemon attached") >= n, "cycles missing from log")


# ------------------------------------------- upstream CEC core bug B1 (probes)
#
# Not part of the default run: they test the kernel's drivers/media/cec/core, and PASS
# only on a kernel with the fix (tests/vm/cec-monitor-all.sh, tests/vm/cec-monitor-all.patch).

def mon_reqs(h, mark, end=None):
    return [r.value for r in h.since(mark)[:end if end is None else end - mark]
            if r.type == REQ_MONITOR_ALL]


def sc_b1_late_monitor(ctx):
    """Monitor-all opened while the adapter is already enabled (configured LA)."""
    h, aid, dev, _ = configured(ctx)
    m = h.mark()
    mon = ctx.proc("cec-ctl", "-d", f"/dev/{dev}", "-M")
    mon.wait_text(r"Initial Event")
    time.sleep(0.5)
    on = mon_reqs(h, m)
    m2 = h.mark()
    mon.stop()
    time.sleep(0.5)
    off = mon_reqs(h, m2)
    info(f"MONITOR_ALL requests: opening -M {on}, closing it {off}")
    check(on == [1], "opening monitor-all on an enabled adapter did not enable it")
    check(off == [0], "closing it did not disable it once")


def sc_b1_close_hpd_low(ctx):
    """Monitor-all closed while the adapter is disabled (physical address invalid)."""
    h, aid, dev, mon = configured(ctx, monitor=True)
    m = h.mark()
    h.set_pa(aid, 0xffff)
    h.wait_req(is_req(REQ_ENABLE, 0, aid), mark=m, what="ENABLE 0")
    time.sleep(0.3)
    m2 = h.mark()
    mon.stop()
    time.sleep(0.5)
    at_hpd, at_close = mon_reqs(h, m, m2), mon_reqs(h, m2)
    info(f"MONITOR_ALL requests: physical address invalidated {at_hpd}, -M closed {at_close}")
    check(at_hpd == [0], "invalidating the physical address did not disable monitor-all")
    check(at_close == [], "monitor-all disabled again on a disabled adapter")


def dp_setup(ctx):
    """dp-cec-fake: drm_dp_cec.c's adapter on an emulated DPCD, HPD high."""
    check(DP_KO, "needs --dp-ko")
    rc, out = run("modprobe", "drm_display_helper")
    check(rc == 0, f"modprobe drm_display_helper: {out}")
    before = set(cec_devs())
    rc, out = run("insmod", DP_KO)
    check(rc == 0, f"insmod {DP_KO}: {out}")
    ctx.undo.append(("rmmod", "dp_cec_fake"))
    with open("/sys/kernel/debug/dp_cec_fake/hpd", "w") as f:
        f.write("1")
    devs = wait_until(lambda: set(cec_devs()) - before, 5, "the DP adapter")
    dev = devs.pop()
    wait_until(lambda: os.path.exists(f"/dev/{dev}"), 5, f"/dev/{dev}")
    return dev


def dp_hpd(on):
    with open("/sys/kernel/debug/dp_cec_fake/hpd", "w") as f:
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


def sc_b1_dp_late_monitor(ctx):
    """drm_dp_cec.c (amdgpu, i915, nouveau): monitor-all opened on an enabled adapter."""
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


def sc_b1_dp_close_hpd_low(ctx):
    """drm_dp_cec.c: monitor-all closed while HPD is low."""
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


PROBES = [
    ("b1_late_monitor", sc_b1_late_monitor),
    ("b1_close_hpd_low", sc_b1_close_hpd_low),
    ("b1_dp_late_monitor", sc_b1_dp_late_monitor),
    ("b1_dp_close_hpd_low", sc_b1_dp_close_hpd_low),
]


SCENARIOS = [
    ("load_unload", sc_load_unload),
    ("hello_version", sc_hello),
    ("add_connector", sc_add_connector),
    ("add_no_connector", sc_add_no_connector),
    ("add_errors", sc_add_errors),
    ("enable_playback", sc_enable_playback),
    ("tx_ok", sc_tx_ok),
    ("tx_nack", sc_tx_nack),
    ("tx_error", sc_tx_error),
    ("rx_core", sc_rx_core),
    ("rx_monitor", sc_rx_monitor),
    ("monitor_all", sc_monitor_all),
    ("remove", sc_remove),
    ("remove_while_open", sc_remove_while_open),
    ("orphan_reattach", sc_orphan_reattach),
    ("orphan_changed_connector", sc_orphan_changed_connector),
    ("orphan_changed_caps", sc_orphan_changed_caps),
    ("orphan_changed_while_open", sc_orphan_changed_while_open),
    ("orphan_timeout", sc_orphan_timeout),
    ("reattach_only", sc_reattach_only),
    ("reattach_only_none", sc_reattach_only_none),
    ("reattach_only_mismatch", sc_reattach_only_mismatch),
    ("rmmod_pinned", sc_rmmod_pinned),
    ("rmmod_after_close", sc_rmmod_after_close),
    ("bad_inputs", sc_bad_inputs),
    ("queue_full", sc_queue_full),
]


def alarm(signum, frame):
    raise Fail("scenario timed out")


def run_one(label, name, fn, ko, limit=90):
    kmsg = Kmsg()
    ctx = Ctx(ko, kmsg)
    t_before = taint()
    why = None
    t0 = time.monotonic()
    signal.signal(signal.SIGALRM, alarm)
    signal.alarm(limit)
    try:
        if loaded():
            rc, out = rmmod()
            check(rc == 0, f"setup rmmod: {out}")
        insmod(ko)
        fn(ctx)
    except Fail as e:
        why = str(e)
    except Exception as e:  # an unexpected errno is a failure of this scenario, not the run
        why = f"{type(e).__name__}: {e}"
    finally:
        signal.alarm(0)
    try:
        ctx.cleanup()
        if loaded():
            rc, out = rmmod()
            if rc and not why:
                why = f"cleanup rmmod: {out}"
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
    ap.add_argument("--ko", required=True)
    ap.add_argument("--label", required=True)
    ap.add_argument("--cycles", type=int, default=0)
    ap.add_argument("--only", nargs="*", help="scenarios; the b1_* probes run only if named")
    ap.add_argument("--cec-ko", help="load this cec.ko instead of the kernel's own")
    ap.add_argument("--dp-ko", help="tests/vm/dp-cec-fake built for this kernel")
    args = ap.parse_args()
    global CEC_KO, DP_KO
    CEC_KO, DP_KO = args.cec_ko, args.dp_ko
    if not os.path.ismount("/sys/kernel/debug"):
        subprocess.run(["mount", "-t", "debugfs", "debugfs", "/sys/kernel/debug"], check=True)
    boot_log = run("dmesg")[1]
    debug = [name for name, line in (("KASAN", "KernelAddressSanitizer initialized"),
                                     ("lockdep", "Lock dependency validator"))
             if line in boot_log]
    debug.append(f"cec={CEC_KO or 'stock'}")
    print(f"VMTEST-START {args.label} {os.uname().release} {' '.join(debug)}", flush=True)
    ok = True
    todo = [(n, f) for n, f in SCENARIOS if not args.only or n in args.only]
    todo += [(n, f) for n, f in PROBES if args.only and n in args.only]
    for name, fn in todo:
        ok &= run_one(args.label, name, fn, args.ko)
    if args.cycles and (not args.only or "cycles" in args.only):
        n = args.cycles
        ok &= run_one(args.label, "cycles", lambda ctx: sc_cycles(ctx, n), args.ko,
                      limit=60 + 20 * n)
    delayed = run("dmesg")[1].count("kobject_release, parent")
    print(f"VMTEST-END {args.label} {'PASS' if ok else 'FAIL'} (delayed kobject releases: "
          f"{delayed})", flush=True)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
