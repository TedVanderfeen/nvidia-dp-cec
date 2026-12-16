#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""VM test of the port holder (design docs/reports/serio-cec-design.md §10.2).

Runs as root inside a throwaway VM (tests/vm/run.sh) with no GPU. The real `nvidia-dp-cecd hold`
keeps its emulated Pulse-Eight dongles on ptys with serport, so the in-tree pulse8-cec registers
/dev/cecN; a fake daemon in this script speaks the holder protocol (holder_proto.rs) and plays a
CEC bus with a TV at logical address 0 (50 ms per frame); cec-ctl (v4l-utils) is the CEC
application. Every scenario fails on a kernel splat or a new taint.

    holder_vm.py --daemon BIN --label NAME [--suite main|systemd] [--cycles N] [--only NAME...]
    holder_vm.py fake-daemon     the fake daemon alone, as nvidia-dp-cecd.service's ExecStart
                                 in the systemd suite (mode in /run/vmtest/daemon-mode)

The main suite runs under vng's own init; the systemd suite needs systemd as PID 1 (vng
--systemd) and runs the units of packaging/ as written, with the daemon's ExecStart replaced
by the fake daemon where noted. Output: one "VMTEST <label> <scenario> PASS|FAIL[: why]" line
per scenario and "    info: ..." lines with measurements. Python 3 standard library only.
"""

import argparse
import errno
import fcntl
import glob
import os
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import threading
import time

SOCK = "/run/nvidia-dp-cec/holder.sock"
SEATS = "/run/systemd/seats"
KEY = "0000:01:00.0/0x00000100"  # discover::adapter_key(): PCI address / display id
PA = 0x2000
PA_INVALID = 0xFFFF
LA4_MASK = 1 << 4
CEC_ADAP_G_PHYS_ADDR = 0x80026101  # _IOR('a', 1, __u16)
CEC_ADAP_S_PHYS_ADDR = 0x40026102  # _IOW('a', 2, __u16)
CEC_ADAP_S_LOG_ADDRS = 0xC05C6104  # _IOWR('a', 4, struct cec_log_addrs), 92 bytes

# inotify
IN_ATTRIB, IN_CLOSE_WRITE, IN_CLOSE_NOWRITE, IN_OPEN = 0x4, 0x8, 0x10, 0x20

# A kernel splat or a corrupted structure, anywhere in the log
BAD = re.compile(r"(?-i:BUG[: ])|WARNING:|Oops|KASAN|UBSAN|general protection|refcount_t:|ODEBUG|"
                 r"list_(add|del) corruption|circular locking|recursive locking|lock held|"
                 r"blocked for more than|Call Trace|use-after-free|double-free|kernel panic",
                 re.I)
TAINT_BAD = (1 << 4) | (1 << 5) | (1 << 7) | (1 << 9) | (1 << 14)  # M B D W L

BIN = None
LIBCEC = None  # an unpacked libcec package: usr/bin/cec-client, usr/lib/libcec.so*
LABEL = "?"
CYCLES = 25
SLOW = 1.0  # timeouts' factor: 3 on a KASAN kernel
KOBJ_DELAY = False  # CONFIG_DEBUG_KOBJECT_RELEASE: a devnode's minor is freed seconds late


class Fail(Exception):
    pass


def check(cond, what):
    if not cond:
        raise Fail(what)


def info(msg):
    print(f"    info: {msg}", flush=True)


def wait_for(pred, timeout, step=0.01):
    """pred()'s first true value within timeout seconds, else its last (false) value."""
    end = time.monotonic() + timeout
    while True:
        v = pred()
        if v or time.monotonic() > end:
            return v
        time.sleep(step)


def run(*args, timeout=30, env=None):
    r = subprocess.run(args, stdin=subprocess.DEVNULL, capture_output=True, text=True,
                       timeout=timeout, env=env)
    return r.returncode, r.stdout + r.stderr


def write(path, text):
    with open(path, "w") as f:
        f.write(text)


def read(path, default=None):
    try:
        with open(path) as f:
            return f.read()
    except OSError:
        return default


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
            text = rec.split(";", 1)[1] if ";" in rec else rec
            self.lines.append(text.split("\n", 1)[0])
        return self.lines

    def mark(self):
        return len(self.poll())

    def since(self, mark):
        return self.poll()[mark:]

    def bad(self):
        return [line for line in self.poll() if BAD.search(line)]

    def close(self):
        os.close(self.fd)


def taint():
    return int(read("/proc/sys/kernel/tainted", "0"))


# ------------------------------------------------------------------ CEC side

def cec_nodes():
    return sorted(glob.glob("/dev/cec[0-9]*"))


def cec_status(node):
    """The adapter's debugfs status: read without opening the node, which the holder would
    count as a consumer (§2.5)."""
    return read(f"/sys/kernel/debug/cec/{os.path.basename(node)}/status", "")


def status_pa(node):
    m = re.search(r"phys_addr: (\S+)", cec_status(node))
    return m.group(1) if m else None


def status_mask(node):
    m = re.search(r"LA mask: 0x([0-9a-f]+)", cec_status(node))
    return int(m.group(1), 16) if m else None


def node_ok(node, mask=None):
    """node exists with PA 2.0.0.0 (and the given LA mask)."""
    return (node and os.path.exists(node) and status_pa(node) == "2.0.0.0"
            and (mask is None or status_mask(node) == mask))


def ctime(node):
    try:
        return os.stat(node).st_ctime_ns
    except OSError:
        return None


def playback(node):
    rc, out = run("cec-ctl", "-d", node, "--playback")
    check(rc == 0, f"cec-ctl --playback: rc {rc}: {out[-300:]}")
    check(wait_for(lambda: status_mask(node) == LA4_MASK, 5 * SLOW),
          f"LA 4 not claimed on {node}: {cec_status(node)!r}")


def power_query(node):
    """One <Give Device Power Status> to the fake TV: (reply 'on', seconds, output)."""
    t = time.monotonic()
    rc, out = run("cec-ctl", "-d", node, "-t0", "--give-device-power-status", timeout=60)
    return "pwr-state: on" in out, time.monotonic() - t, out


class BgQuery:
    """power_query() on a thread."""

    def __init__(self, node):
        self.res = None
        self.t = threading.Thread(target=lambda: setattr(self, "res", power_query(node)),
                                  daemon=True)
        self.t.start()

    def result(self, timeout=30):
        self.t.join(timeout)
        check(self.res is not None, "cec-ctl still running")
        return self.res


def freeze():
    """A system sleep with pm_test=freezer: every task frozen, then thawed (§3.1 step 3)."""
    write("/sys/power/pm_test", "freezer")
    try:
        write("/sys/power/state", "freeze")
    finally:
        write("/sys/power/pm_test", "none")


class Inotify:
    """An inotify watch of our own on path."""

    def __init__(self, path, mask=IN_OPEN | IN_ATTRIB | IN_CLOSE_WRITE | IN_CLOSE_NOWRITE):
        import ctypes
        self.libc = ctypes.CDLL(None, use_errno=True)
        self.fd = self.libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
        check(self.fd >= 0, "inotify_init1 failed")
        wd = self.libc.inotify_add_watch(self.fd, path.encode(), mask)
        check(wd >= 0, f"inotify_add_watch {path}: errno {ctypes.get_errno()}")

    def events(self):
        out = []
        while True:
            try:
                data = os.read(self.fd, 4096)
            except BlockingIOError:
                return out
            i = 0
            while i + 16 <= len(data):
                _, mask, _, n = struct.unpack_from("iIII", data, i)
                out.append(mask)
                i += 16 + n

    def close(self):
        os.close(self.fd)


def names(masks):
    return [n for m in masks for b, n in ((IN_OPEN, "OPEN"), (IN_ATTRIB, "ATTRIB"),
            (IN_CLOSE_WRITE, "CLOSE_WRITE"), (IN_CLOSE_NOWRITE, "CLOSE_NOWRITE")) if m & b]


def set_acl(path, uid=65534):
    """What udev's uaccess does to a node: a POSIX ACL entry for a user, by setxattr()
    (acl_set_file()), without opening it."""
    mode = os.stat(path).st_mode
    ent = [(0x01, (mode >> 6) & 7, 0xFFFFFFFF), (0x02, 6, uid), (0x04, (mode >> 3) & 7, 0xFFFFFFFF),
           (0x10, 6, 0xFFFFFFFF), (0x20, mode & 7, 0xFFFFFFFF)]
    os.setxattr(path, "system.posix_acl_access",
                struct.pack("<I", 2) + b"".join(struct.pack("<HHI", *e) for e in ent))


# ------------------------------------------------------------------ fake daemon

def frame(kind, port, payload=b""):
    return struct.pack("<H", 2 + len(payload)) + kind + bytes([port]) + payload


class FakeDaemon:
    """The daemon's end of the holder protocol with a fake bus: a TV at 0 ACKs and answers
    <Give Device Power Status> 30 ms after the result; broadcasts are ACKed; every other
    destination NACKs; a result comes `bus_s` after the transmit. `D gen` is answered with
    `U gen` after `up` seconds (None: never; `stale_up`: first a `U` for the generation before).
    `delays`: per coming transmit, (seconds or None for never, answer even after its `K`).
    `dead`: the cable is out: every transmit fails (line error) after `bus_s`."""

    def __init__(self, keys=(KEY,), pa=PA, up=0.0, verbose=False):
        self.cv = threading.Condition()
        self.events = []  # (monotonic time, kind, handle, payload)
        self.pa, self.up, self.stale_up, self.verbose = pa, up, False, verbose
        self.bus_s = 0.05
        self.delays = []
        self.dead = False
        self.on_x = None  # called with (handle, frame) for every transmit
        self.cancelled = set()
        self.closed = False
        self.wlock = threading.Lock()
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.connect(SOCK)
        self.send(b"H", 0, bytes([1, 0]) + b"D")
        threading.Thread(target=self._read, daemon=True).start()
        check(self.wait("H", timeout=3), "no hello reply from the holder")
        for h, key in enumerate(keys, 1):
            self.send(b"O", h, key.encode())

    def log(self, msg):
        if self.verbose:
            print(f"fake daemon: {msg}", file=sys.stderr, flush=True)

    def send(self, kind, port, payload=b""):
        with self.wlock:
            try:
                self.sock.sendall(frame(kind, port, payload))
            except OSError:
                pass

    def later(self, s, fn, *args):
        if s == 0:
            fn(*args)
        else:
            t = threading.Timer(s, fn, args)
            t.daemon = True
            t.start()

    def _read(self):
        buf = b""
        while True:
            try:
                data = self.sock.recv(65536)
            except OSError:
                break
            if not data:
                break
            buf += data
            while len(buf) >= 2:
                n = struct.unpack_from("<H", buf)[0]
                if len(buf) < 2 + n:
                    break
                kind, port, p = chr(buf[2]), buf[3], bytes(buf[4:2 + n])
                buf = buf[2 + n:]
                self._on(kind, port, p)
        with self.cv:
            self.closed = True
            self.cv.notify_all()
        self.log("the holder hung up")

    def _on(self, kind, h, p):
        with self.cv:
            self.events.append((time.monotonic(), kind, h, p))
            self.cv.notify_all()
        if kind == "A":
            self.log(f"handle {h} attached ({'existing' if p[0] else 'new'})")
            if self.pa is not None:
                self.send(b"P", h, struct.pack("<H", self.pa))
        elif kind == "N":
            self.log(f"handle {h}: {p.decode()}")
        elif kind == "F":
            self.log(f"handle {h}: open failed, errno {struct.unpack('<i', p)[0]}")
        elif kind == "X":
            seq = p[0]
            self.cancelled.discard((h, seq))
            if self.on_x:
                self.on_x(h, bytes(p[2:]))
            if self.dead:
                self.later(self.bus_s, self.send, b"T", h, bytes([seq, 1]))
                return
            delay, late = self.delays.pop(0) if self.delays else (self.bus_s, False)
            if delay is not None:
                self.later(delay, self._bus, h, seq, bytes(p[2:]), late)
        elif kind == "K":
            self.cancelled.add((h, p[0]))
        elif kind == "D":
            gen = p[0]
            self.log(f"handle {h} died (generation {gen})")
            if self.stale_up:
                self.send(b"U", h, bytes([(gen - 1) & 0xFF]))
            if self.up is not None:
                self.later(self.up, self.send, b"U", h, bytes([gen]))

    def _bus(self, h, seq, msg, late):
        if (h, seq) in self.cancelled and not late:
            return
        dest = msg[0] & 0xF
        self.send(b"T", h, bytes([seq, 0 if dest in (0, 0xF) else 2]))
        if dest == 0 and len(msg) > 1 and msg[1] == 0x8F:
            self.later(0.03, self.send, b"R", h, bytes([msg[0] >> 4, 0x90, 0x00]))

    def mark(self):
        with self.cv:
            return len(self.events)

    def got(self, kind, since=0, h=None):
        with self.cv:
            return [e for e in self.events[since:] if e[1] == kind and (h is None or e[2] == h)]

    def wait(self, kind, since=0, pred=lambda e: True, timeout=5.0):
        end = time.monotonic() + timeout
        with self.cv:
            while True:
                for e in self.events[since:]:
                    if e[1] == kind and pred(e):
                        return e
                left = end - time.monotonic()
                if left <= 0 or self.closed:
                    return None
                self.cv.wait(left)

    def node(self, h=1):
        """The handle's current node: its last N, if no D came after it."""
        with self.cv:
            for _, kind, eh, p in reversed(self.events):
                if eh != h:
                    continue
                if kind == "D":
                    return None
                if kind == "N":
                    return p.decode()
        return None

    def wait_node(self, h=1, timeout=5.0):
        return wait_for(lambda: node_ok(self.node(h)) and self.node(h), timeout)

    def close(self):
        try:
            self.sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        self.sock.close()
        wait_for(lambda: self.closed, 2)


def fake_daemon_main():
    """nvidia-dp-cecd.service's ExecStart in the systemd suite: like `run`, minus RM. Exit
    codes as §7.3: 0 on SIGTERM, 1 when the holder hangs up, 4 without a holder; the mode file
    can make it exit with any code at once."""
    mode = (read("/run/vmtest/daemon-mode", "serve") or "serve").split()
    if mode[0] == "exit":
        print(f"fake daemon: exiting {mode[1]} as told", file=sys.stderr, flush=True)
        return int(mode[1])
    stop = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: stop.set())
    signal.signal(signal.SIGINT, lambda *_: stop.set())
    first = os.path.exists(SOCK)
    try:
        d = FakeDaemon(verbose=True)
    except (OSError, Fail) as e:
        print(f"fake daemon: holder {SOCK}: {e}", file=sys.stderr, flush=True)
        return 4
    print(f"fake daemon: connected ({'socket there at start' if first else 'socket missing at start'})",
          file=sys.stderr, flush=True)
    while not stop.is_set() and not d.closed:
        stop.wait(0.1)
    if not stop.is_set():
        return 1
    print("fake daemon: stopping", file=sys.stderr, flush=True)
    d.close()
    return 0


# ------------------------------------------------------------------ the holder

class Holder:
    """`nvidia-dp-cecd -v hold`, logging to a file."""
    n = 0

    def __init__(self):
        Holder.n += 1
        self.log = open(f"/tmp/holder-{Holder.n}.log", "w+")
        self.p = subprocess.Popen([BIN, "-v", "hold"], stdin=subprocess.DEVNULL,
                                  stdout=self.log, stderr=subprocess.STDOUT)
        check(wait_for(lambda: "holder protocol" in self.text() or self.p.poll() is not None,
                       5 * SLOW) and self.p.poll() is None, f"holder did not start: {self.text()}")

    def text(self):
        self.log.flush()
        return read(self.log.name, "")

    def alive(self):
        return self.p.poll() is None

    def has(self, pattern, since=0):
        return re.search(pattern, self.text()[since:]) is not None

    def wait_log(self, pattern, since=0, timeout=3.0):
        return wait_for(lambda: self.has(pattern, since), timeout * SLOW)

    def thread(self, comm):
        for tid in os.listdir(f"/proc/{self.p.pid}/task"):
            if read(f"/proc/{self.p.pid}/task/{tid}/comm", "").strip() == comm:
                return int(tid)
        return None

    def stop(self):
        if self.alive():
            self.p.send_signal(signal.SIGTERM)
            try:
                self.p.wait(10)
            except subprocess.TimeoutExpired:
                self.p.kill()
                self.p.wait()
        return self.p.returncode


def status():
    rc, out = run(BIN, "status")
    return rc, out.splitlines()


def port_line():
    rc, lines = status()
    return next((line for line in lines if line.startswith(KEY)), "")


def barrier():
    """`nvidia-dp-cecd resume-barrier`: (exit code, outcome text, holder's ms, seconds)."""
    t = time.monotonic()
    rc, out = run(BIN, "resume-barrier")
    took = time.monotonic() - t
    m = re.search(r"resume barrier: (.*) \(the holder waited (\d+) ms", out)
    return rc, (m.group(1) if m else out.strip()), (int(m.group(2)) if m else None), took


def pts_of_port():
    m = re.search(r" pts (\d+) ", port_line())
    return int(m.group(1)) if m else None


def ptrace_kick(tid):
    """A ptrace attach and detach: SIGSTOP ends the thread's interruptible wait, so its
    serport read() returns (a port death without a suspend, §10.2)."""
    import ctypes
    libc = ctypes.CDLL(None, use_errno=True)
    libc.ptrace.argtypes = [ctypes.c_long, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p]
    check(libc.ptrace(16, tid, None, None) == 0, f"PTRACE_ATTACH: errno {ctypes.get_errno()}")
    os.waitpid(tid, 0x40000000)  # __WALL
    check(libc.ptrace(17, tid, None, None) == 0, f"PTRACE_DETACH: errno {ctypes.get_errno()}")


def claim_playback(fd):
    """CEC_ADAP_S_LOG_ADDRS on fd, as cecd configures its adapter: a playback device, CEC 1.4.
    Blocks until LA 4 is claimed (or the PA is still invalid)."""
    la = struct.pack("<4sHBBII15s4s4s4s48sx", b"", 0, 5, 1, 0xFFFFFFFF, 0, b"vmtest",
                     bytes([4, 0, 0, 0]), bytes([3, 0, 0, 0]), bytes([0x10, 0, 0, 0]), b"")
    fcntl.ioctl(fd, CEC_ADAP_S_LOG_ADDRS, la)


def open_before_watch(pid, trigger, timeout):
    """Holds the holder's main thread (pid) at its inotify_add_watch() of a new /dev/cecN by
    syscall tracing (x86_64) and opens the node then: an open the holder's watch can't see, as
    by a consumer that opens the node on its /dev IN_CREATE before the watch exists (the holder
    opens its own fd first). trigger() starts the node's creation once the trace runs. Returns
    (node, fd)."""
    import ctypes
    PTRACE_SYSCALL, PTRACE_DETACH, PTRACE_SEIZE, PTRACE_INTERRUPT = 24, 17, 0x4206, 0x4207
    PTRACE_GET_SYSCALL_INFO, PTRACE_O_TRACESYSGOOD, WALL = 0x420E, 1, 0x40000000
    NR_INOTIFY_ADD_WATCH = 254
    check(os.uname().machine == "x86_64", "syscall numbers are x86_64's")
    libc = ctypes.CDLL(None, use_errno=True)
    libc.ptrace.argtypes = [ctypes.c_long, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p]
    libc.ptrace.restype = ctypes.c_long

    def stopped(deadline):
        """The tracee's next stop: its wait status. Polled, so that the scenario never hangs."""
        while True:
            wpid, st = os.waitpid(pid, WALL | os.WNOHANG)
            if wpid:
                check(os.WIFSTOPPED(st), f"holder ended while traced: status {st:#x}")
                return st
            if time.monotonic() > deadline:
                return None
            time.sleep(0.0002)

    check(libc.ptrace(PTRACE_SEIZE, pid, None, PTRACE_O_TRACESYSGOOD) == 0,
          f"PTRACE_SEIZE: errno {ctypes.get_errno()}")
    try:
        libc.ptrace(PTRACE_INTERRUPT, pid, None, None)
        check(stopped(time.monotonic() + 5) is not None, "PTRACE_INTERRUPT: no stop")
        trigger()
        end = time.monotonic() + timeout
        info_buf = ctypes.create_string_buffer(88)
        sig = 0
        while True:
            libc.ptrace(PTRACE_SYSCALL, pid, None, sig)
            sig = 0
            st = stopped(end)
            if st is None:
                libc.ptrace(PTRACE_INTERRUPT, pid, None, None)
                stopped(time.monotonic() + 5)
                raise Fail("the holder added no watch on a new node")
            s = os.WSTOPSIG(st)
            if s == signal.SIGTRAP | 0x80:
                libc.ptrace(PTRACE_GET_SYSCALL_INFO, pid, ctypes.c_void_p(88), info_buf)
                if info_buf.raw[0] != 1:  # PTRACE_SYSCALL_INFO_ENTRY
                    continue
                nr, _, path_at = struct.unpack_from("<QQQ", info_buf.raw, 24)
                if nr != NR_INOTIFY_ADD_WATCH:
                    continue
                with open(f"/proc/{pid}/mem", "rb", buffering=0) as mem:
                    mem.seek(path_at)
                    path = mem.read(64).split(b"\0", 1)[0].decode(errors="replace")
                if re.fullmatch(r"/dev/cec\d+", path):
                    return path, os.open(path, os.O_RDWR)
            elif st >> 16 == 0:  # a signal-delivery stop: deliver it
                sig = s
    finally:
        libc.ptrace(PTRACE_DETACH, pid, None, None)


def seat(active):
    """logind's seat file, written as logind does: seat0.XXXXXX, then a rename (§2.5)."""
    os.makedirs(SEATS, exist_ok=True)
    tmp = f"{SEATS}/seat0.{os.getpid()}{int(time.monotonic() * 1000) % 100000}"
    write(tmp, "# This is private data. Do not parse.\nIS_SEAT0=1\nCAN_MULTI_SESSION=1\n"
          "CAN_TTY=1\nCAN_GRAPHICAL=1\n" + ("ACTIVE=c1\nACTIVE_UID=1000\nSESSIONS=c1\nUIDS=1000\n"
                                            if active else ""))
    os.rename(tmp, f"{SEATS}/seat0")


class Consumer:
    """A CEC application such as cecd: keeps the holder's node open; with reopen, opens the
    re-created node 50 ms after it appears (cecd opens it on udev's add, after the holder's
    inotify watch exists)."""

    def __init__(self, reopen=True):
        self.reopen, self.fd, self.opens = reopen, None, 0
        self.stopped = threading.Event()
        self.t = threading.Thread(target=self._run, daemon=True)
        self.t.start()
        check(wait_for(lambda: self.fd is not None, 3), "consumer did not open the node")

    def _run(self):
        seen = {}
        while not self.stopped.is_set():
            if self.fd is not None:
                try:
                    fcntl.ioctl(self.fd, CEC_ADAP_G_PHYS_ADDR, b"\0\0")
                except OSError:
                    os.close(self.fd)
                    self.fd = None
            if self.fd is None and (self.reopen or self.opens == 0):
                now = time.monotonic()
                for n in cec_nodes():
                    seen.setdefault((n, ctime(n)), now)
                    if now - seen[(n, ctime(n))] >= 0.05 or self.opens == 0:
                        try:
                            self.fd = os.open(n, os.O_RDWR)
                            self.opens += 1
                            break
                        except OSError:
                            pass
            time.sleep(0.005)

    def stop(self):
        self.stopped.set()
        self.t.join(2)
        if self.fd is not None:
            os.close(self.fd)
            self.fd = None


# ------------------------------------------------------------------ scenario state

class G:
    holder = None
    daemon = None
    seats = False
    seat_lost = None


def stop_daemon():
    if G.daemon:
        G.daemon.close()
        G.daemon = None


def stop_holder():
    stop_daemon()
    if G.holder:
        G.holder.stop()
        G.holder = None


def live(seats=None, la4=False):
    """A holder (with a seat0 file when seats), a daemon with KEY open and a node with PA
    2.0.0.0; returns the node."""
    if seats is not None and seats != G.seats:
        stop_holder()
        if seats:
            seat(False)
        else:
            shutil.rmtree(SEATS, ignore_errors=True)
        G.seats = seats
    if not (G.holder and G.holder.alive()):
        stop_holder()
        G.holder = Holder()
    if not (G.daemon and not G.daemon.closed):
        G.daemon = FakeDaemon()
    d = G.daemon
    d.up, d.stale_up, d.delays, d.bus_s, d.dead = 0.0, False, [], 0.05, False
    node = d.wait_node(1, 10 * SLOW)
    check(node, f"no node with PA 2.0.0.0; holder log tail: {G.holder.text()[-500:]}")
    if la4 and status_mask(node) != LA4_MASK:
        playback(node)
    return node


def died_and_back(d, mark, timeout=8.0):
    """After a port death: the D since mark and the new node (N after it) with PA 2.0.0.0."""
    D = d.wait("D", mark, timeout=timeout * SLOW)
    check(D, "no D from the holder")
    node = wait_for(lambda: node_ok(d.node(1)) and d.node(1), timeout * SLOW)
    N = d.wait("N", mark, pred=lambda e: e[0] >= D[0], timeout=0)
    return D, node, N


# ------------------------------------------------------------------ main suite

SCENARIOS = []


def scenario(name, limit=240, suite="main"):
    def reg(fn):
        SCENARIOS.append((name, fn, limit, suite))
        return fn
    return reg


@scenario("node_pa")
def sc_node_pa():
    stop_holder()
    node = live(seats=False)
    d = G.daemon
    A = d.got("A")
    check(A and A[0][3] == b"\0", f"first open not answered A new: {A}")
    check(node == "/dev/cec0", f"node {node}")
    line = port_line()
    info(f"status: {line}")
    # The holder opened the node and set the PA on that fd: neither counts as a consumer.
    check(re.search(rf"node {node} adapter serio\d+ pts \d+ pa 2\.0\.0\.0 daemon attached state live opens 0$",
                    line), "status line")
    rc, out = run("cec-ctl", "-d", node)
    check("pulse8-cec" in out, f"driver: {out[:300]}")
    check(G.holder.has(r"Pulse-Eight emulation on /dev/pts/\d+ \(handle 1\)"), "holder log")


@scenario("playback_round_trip")
def sc_playback_round_trip():
    node = live()
    d = G.daemon
    m = d.mark()
    playback(node)
    check(d.wait("E", m, pred=lambda e: e[3] == b"\x01"), "no E on")
    check(d.wait("M", m, pred=lambda e: struct.unpack("<H", e[3])[0] == LA4_MASK), "no M 0x0010")
    m = d.mark()
    ok, took, out = power_query(node)
    check(ok, f"no power status reply: {out[-300:]}")
    X = d.got("X", m)
    info(f"cec-ctl round trip {took * 1000:.0f} ms; transmits {[e[3].hex() for e in X]}")


@scenario("inotify_node")
def sc_inotify_node():
    """§2.5's open question: IN_OPEN on a cecN node for other processes' opens, none for the
    holder's kept fd or its PA ioctls; an ACL change is IN_ATTRIB without IN_OPEN."""
    node = live()
    d = G.daemon
    ino = Inotify(node)
    d.send(b"P", 1, struct.pack("<H", PA))  # the PA worker's ioctl on the kept fd
    time.sleep(0.3)
    own = ino.events()
    check(not any(e & IN_OPEN for e in own), f"IN_OPEN for the holder's PA ioctl: {names(own)}")
    fd = os.open(node, os.O_RDWR)
    opened = wait_for(lambda: " opens 1" in port_line(), 2 * SLOW)
    ev_open = ino.events()
    os.close(fd)
    closed = wait_for(lambda: port_line().endswith(" opens 0"), 2 * SLOW)
    ev_close = ino.events()
    check(any(e & IN_OPEN for e in ev_open), f"no IN_OPEN for another process's open: {names(ev_open)}")
    check(opened and closed, f"holder's consumer count did not follow: {port_line()}")
    check(any(e & (IN_CLOSE_WRITE | IN_CLOSE_NOWRITE) for e in ev_close), "no IN_CLOSE")
    h0 = len(G.holder.text())
    set_acl(node)
    time.sleep(0.3)
    ev_acl = ino.events()
    ino.close()
    info(f"own watch: PA ioctl {names(own) or 'nothing'}; open {names(ev_open)}; "
         f"close {names(ev_close)}; ACL {names(ev_acl)}")
    check(any(e & IN_ATTRIB for e in ev_acl) and not any(e & IN_OPEN for e in ev_acl),
          f"ACL: {names(ev_acl)}")
    check(G.holder.wait_log(r"changed its attributes \(ACL\)", h0), "holder did not see the ACL change")
    check(port_line().endswith(" opens 0"), f"ACL counted as an open: {port_line()}")


@scenario("daemon_restarts")
def sc_daemon_restarts():
    """§4: 12 daemon restarts keep the node, its adapter, LA 4 and an fd opened before; a
    transmit while no daemon is attached is held and given to the next one (Decision 5)."""
    node = live(la4=True)
    fd = os.open(node, os.O_RDWR)
    try:
        c0, km, h0 = ctime(node), G.kmsg.mark(), len(G.holder.text())
        oks, took, replay = [], [], []
        for _ in range(12):
            G.daemon.close()
            q = BgQuery(node)
            time.sleep(0.1)
            G.daemon = d = FakeDaemon()
            A = d.wait("A", timeout=3)
            check(A and A[3] == b"\x01", f"not A existing: {A}")
            check(d.wait("N", timeout=3), "no N replayed")
            order = [e[1] for e in d.events if e[1] in "AEMN"][:4]
            replay.append("".join(order))
            ok, t, out = q.result()
            oks.append(ok)
            took.append(t)
        pa = struct.unpack("H", fcntl.ioctl(fd, CEC_ADAP_G_PHYS_ADDR, b"\0\0"))[0]
    finally:
        os.close(fd)
    held = len(re.findall(r"held transmit \d+ given to the daemon", G.holder.text()[h0:]))
    new_ports = sum("serio: Serial port" in line for line in G.kmsg.since(km))
    info(f"12 restarts: replies {sum(oks)}/12, cec-ctl max {max(took) * 1000:.0f} ms, "
         f"held transmits given to the next daemon {held}, new serio ports {new_ports}")
    check(ctime(node) == c0 and cec_nodes() == [node] and new_ports == 0, "node re-created")
    check(all(r == "AEMN" for r in replay), f"A, E, M, N not replayed in order: {replay}")
    check(all(oks), "a transmit during a restart failed")
    check(pa == PA, f"old fd: G_PHYS_ADDR {pa:#x}")
    check(status_mask(node) == LA4_MASK, "LA 4 lost")


@scenario("tx_bound_late_result")
def sc_tx_bound_late_result():
    """§2.3: a transmit the daemon answers after 2 s fails at 1.5 s with K; the core retries;
    the late result is dropped; no WARN."""
    node = live(la4=True)
    d = G.daemon
    m, h0 = d.mark(), len(G.holder.text())
    d.delays = [(2.0, True)]
    ok, took, out = power_query(node)
    X = d.got("X", m)
    check(X, "no transmit")
    K = d.wait("K", m, pred=lambda e: e[3][0] == X[0][3][0], timeout=0)
    time.sleep(0.8)
    check(K, "no K for the slow transmit")
    bound = K[0] - X[0][0]
    info(f"X -> K {bound * 1000:.0f} ms; reply after {took * 1000:.0f} ms")
    check(1.45 <= bound <= 1.5 + 0.3 * SLOW, f"bound {bound:.3f} s")
    check(ok, f"no reply after the retry: {out[-300:]}")
    t = G.holder.text()[h0:]
    check(re.search(r"unanswered by the daemon for 1500 ms: failed", t), "holder log: bound")
    check(re.search(rf"late result of transmit {X[0][3][0]} dropped", t), "holder log: late result")


@scenario("tx_disconnect_fails_taken")
def sc_tx_disconnect_fails_taken():
    """A transmit a daemon took fails when it disconnects and is never given to the next one
    (AGENTS.md rule 8; the CEC core decides about a retry)."""
    node = live(la4=True)
    d = G.daemon
    m, h0 = d.mark(), len(G.holder.text())
    d.delays = [(None, False)]
    q = BgQuery(node)
    X = d.wait("X", m, timeout=3 * SLOW)
    check(X, "no transmit")
    seq = X[3][0]
    d.close()
    check(G.holder.wait_log(rf"transmit {seq} failed: its daemon disconnected", h0, 1),
          "the taken transmit was not failed at the disconnect")
    G.daemon = d2 = FakeDaemon()
    ok, took, out = q.result()
    t = G.holder.text()[h0:]
    again = [e for e in d2.got("X") if e[3][0] == seq]
    retries = re.findall(r"held transmit (\d+) given", t)
    info(f"cec-ctl after {took * 1000:.0f} ms: {'reply' if ok else 'no reply'}; taken transmit {seq}; "
         f"held retries given to the next daemon: {retries}")
    check(not again and not re.search(rf"held transmit {seq} given", t),
          "the taken transmit was given to the next daemon")


@scenario("tx_held_without_daemon")
def sc_tx_held_without_daemon():
    """Decision 5: within 10 s of a disconnect a transmit is held up to 1.5 s and fails when
    no daemon comes; later it fails at once."""
    node = live(la4=True)
    h0 = len(G.holder.text())
    stop_daemon()
    t0 = time.monotonic()
    ok, took, out = power_query(node)
    check(not ok and took >= 1.4, f"held transmit: reply {ok} after {took:.3f} s")
    check(re.search(r"held without a daemon for 1500 ms: failed", G.holder.text()[h0:]),
          "holder log: held transmit")
    time.sleep(max(0.0, t0 + 10.5 - time.monotonic()))
    ok2, took2, out2 = power_query(node)
    info(f"within 10 s: failed after {took * 1000:.0f} ms; after 10 s: after {took2 * 1000:.0f} ms")
    check(not ok2 and took2 < 1.0, f"after 10 s: reply {ok2} after {took2:.3f} s")
    check(re.search(r"failed: no daemon", G.holder.text()[h0:]), "holder log: no daemon")


@scenario("hpd_bounce")
def sc_hpd_bounce():
    """The TV-wake sequence: the TV asks <Give Physical Address> and broadcasts its vendor id;
    the PA goes invalid 15 ms after the framework's <Report Physical Address> reached the bus
    (50 ms per frame, so its result comes after the invalidation), and returns after 1 s."""
    node = live(la4=True)
    d = G.daemon
    bad, inflight = [], 0
    armed = threading.Event()

    def on_x(h, msg):
        if len(msg) > 1 and msg[1] == 0x84 and armed.is_set():
            armed.clear()
            d.later(0.015, d.send, b"P", h, struct.pack("<H", PA_INVALID))

    d.on_x = on_x
    try:
        for i in range(CYCLES):
            km, m = G.kmsg.mark(), d.mark()
            armed.set()
            d.send(b"R", 1, bytes([0x04, 0x83]))
            d.send(b"R", 1, bytes([0x0F, 0x87, 0x00, 0x10, 0xFA]))
            time.sleep(0.3)
            if armed.is_set():  # no reply: invalidate anyway
                armed.clear()
                d.send(b"P", 1, struct.pack("<H", PA_INVALID))
            else:
                inflight += 1
            time.sleep(1.0)
            d.send(b"P", 1, struct.pack("<H", PA))
            ok = wait_for(lambda: node_ok(node, LA4_MASK), 6 * SLOW)
            w = [line for line in G.kmsg.since(km) if BAD.search(line)]
            if w or not ok or cec_nodes() != [node]:
                bad.append(f"cycle {i}: back {bool(ok)} nodes {cec_nodes()} {'; '.join(w[:2])}")
    finally:
        d.on_x = None
    info(f"{CYCLES} bounces, reply in flight at the PA invalidation in {inflight}")
    check(not bad, "; ".join(bad[:3]))
    check(inflight == CYCLES, "the framework's reply was not on the bus in every cycle")


@scenario("close_ends_reader")
def sc_close_ends_reader():
    """Step 4's question: after a close the master's hang-up ends the reader's read(), and
    the reader ends instead of reporting a death."""
    node = live()
    d = G.daemon
    pts = pts_of_port()
    check(pts is not None and G.holder.thread(f"port {pts}"), "no reader thread")
    h0 = len(G.holder.text())
    d.send(b"C", 1)
    check(wait_for(lambda: not os.path.exists(node), 3 * SLOW), "node still there after C")
    gone = wait_for(lambda: G.holder.thread(f"port {pts}") is None, 3 * SLOW)
    t = G.holder.text()[h0:]
    check(re.search(r"closed by the daemon: its /dev/cecN goes", t), "holder log")
    check(gone, "reader thread still there")
    check("serio port died" not in t, "the close was reported as a death")
    m = d.mark()
    d.send(b"O", 1, KEY.encode())
    check(d.wait("A", m, pred=lambda e: e[3] == b"\0"), "re-open not A new")
    node2 = d.wait_node(1, 5 * SLOW)
    check(node2 == node or KOBJ_DELAY, f"new port on {node2}, not {node}")


@scenario("freezes")
def sc_freezes():
    """25 freezes (pm_test=freezer): each re-creates the node with PA 2.0.0.0 on /dev/cec0
    (the kept fd is closed at the death, §2.5), LA 4 claimed again; generations count up."""
    node = live()
    d = G.daemon
    bad, gaps, gens, minors = [], [], [], set()
    for i in range(CYCLES):
        km, m = G.kmsg.mark(), d.mark()
        freeze()
        t = time.monotonic()
        try:
            D, new, _ = died_and_back(d, m)
            gaps.append(time.monotonic() - t)
            gens.append(D[3][0])
            minors.add(new)
            check(new == "/dev/cec0" or KOBJ_DELAY, f"re-created on {new}")
            playback(new)
        except Fail as e:
            bad.append(f"cycle {i}: {e}")
        w = [line for line in G.kmsg.since(km) if BAD.search(line)]
        if w:
            bad.append(f"cycle {i}: {'; '.join(w[:2])}")
    steps = {(b - a) & 0xFF for a, b in zip(gens, gens[1:])}
    info(f"{CYCLES} freezes: thaw -> node with PA 2.0.0.0 max {max(gaps, default=0):.3f} s "
         f"mean {sum(gaps) / max(len(gaps), 1):.3f} s; nodes {sorted(minors)}"
         + ("; minor not checked (DEBUG_KOBJECT_RELEASE)" if KOBJ_DELAY else ""))
    check(not bad, "; ".join(bad[:3]))
    check(steps == {1}, f"generations {gens}")


@scenario("freeze_k_before_d")
def sc_freeze_k_before_d():
    """R7: the transmit in flight at a death gets K before D."""
    node = live(la4=True)
    d = G.daemon
    m = d.mark()
    d.delays = [(None, False)]
    q = BgQuery(node)
    X = d.wait("X", m, timeout=3 * SLOW)
    check(X, "no transmit")
    freeze()
    D, new, _ = died_and_back(d, m)
    order = [e[1] for e in d.events[m:] if e[1] == "D" or (e[1] == "K" and e[3][0] == X[3][0])]
    check(order[:2] == ["K", "D"], f"order of K and D: {order}")
    q.result()


@scenario("freezes_without_daemon")
def sc_freezes_without_daemon():
    """No daemon: the gate is open; the holder re-registers and re-applies the cached PA."""
    live()
    stop_daemon()
    bad = []
    for i in range(5):
        old = cec_nodes()
        olds = {n: ctime(n) for n in old}
        freeze()
        new = wait_for(lambda: [n for n in cec_nodes() if ctime(n) != olds.get(n) and node_ok(n)],
                       5 * SLOW)
        if not new:
            bad.append(f"cycle {i}: no new node with PA 2.0.0.0 ({cec_nodes()})")
    check(not bad, "; ".join(bad))
    G.daemon = FakeDaemon()
    node = G.daemon.wait_node(1, 5 * SLOW)
    check(node, "no node after the daemon came back")
    playback(node)
    check(power_query(node)[0], "no reply after the daemon came back")


@scenario("daemon_gate_delayed_up")
def sc_daemon_gate_delayed_up():
    """§3.3: the node comes only after the daemon's U (here 1.3 s after D)."""
    live()
    d = G.daemon
    d.up = 1.3
    m = d.mark()
    freeze()
    D = d.wait("D", m, timeout=5 * SLOW)
    check(D, "no D")
    time.sleep(0.3)
    st = port_line()
    time.sleep(max(0.0, D[0] + 1.0 - time.monotonic()))
    early = cec_nodes()
    N = d.wait("N", m, timeout=5 * SLOW)
    check(N, "no N")
    dt = N[0] - D[0]
    info(f"D -> N {dt * 1000:.0f} ms with U after 1300 ms; status meanwhile: {st}")
    check("state waiting-for-daemon" in st, "status did not show the daemon gate")
    check(not early, f"node before the U: {early}")
    check(1.29 <= dt <= 1.3 + 1.0 * SLOW, f"D -> N {dt:.3f} s")


@scenario("daemon_gate_fast_up")
def sc_daemon_gate_fast_up():
    """The fast-resume race (reviewer fix 1): a U sent the moment D is read opens the gate."""
    live()
    d = G.daemon
    m = d.mark()
    freeze()
    D, node, N = died_and_back(d, m)
    dt = N[0] - D[0]
    info(f"D -> N {dt * 1000:.0f} ms")
    check(dt < 1.0 * SLOW, f"D -> N {dt:.3f} s")


@scenario("daemon_gate_stale_up")
def sc_daemon_gate_stale_up():
    """A U for an older generation is ignored; the current one opens the gate."""
    live()
    d = G.daemon
    d.stale_up, d.up = True, 1.0
    m, h0 = d.mark(), len(G.holder.text())
    freeze()
    D = d.wait("D", m, timeout=5 * SLOW)
    check(D, "no D")
    time.sleep(max(0.0, D[0] + 0.7 - time.monotonic()))
    early = cec_nodes()
    N = d.wait("N", m, timeout=5 * SLOW)
    check(N and not early, f"node before the current U: {early}")
    dt = N[0] - D[0]
    info(f"D -> N {dt * 1000:.0f} ms (stale U at once, current U after 1000 ms)")
    check(dt >= 0.99, f"D -> N {dt:.3f} s")
    check(G.holder.has(rf"U {(D[3][0] - 1) & 0xFF} ignored \(generation {D[3][0]}\)", h0),
          "holder log: stale U")


@scenario("death_without_suspend")
def sc_death_without_suspend():
    """A ptrace attach to the reader thread ends its read(): a death with no resume to
    detect; the daemon answers it like any other, well under the 10 s cap."""
    node = live()
    d = G.daemon
    tid = G.holder.thread(f"port {pts_of_port()}")
    check(tid, "no reader thread")
    m, h0 = d.mark(), len(G.holder.text())
    t = time.monotonic()
    ptrace_kick(tid)
    D, new, N = died_and_back(d, m)
    info(f"attach -> D {(D[0] - t) * 1000:.0f} ms, D -> N {(N[0] - D[0]) * 1000:.0f} ms, node {new}")
    check(N[0] - D[0] < 1.0 * SLOW, "node too late")
    check(G.holder.has(r"the serio port died", h0), "holder log")
    check(new == node or KOBJ_DELAY, f"re-created on {new}")


@scenario("daemon_gate_disconnect")
def sc_daemon_gate_disconnect():
    """A daemon that disconnects while the gate waits for it opens the gate."""
    live()
    d = G.daemon
    d.up = None
    m = d.mark()
    freeze()
    check(d.wait("D", m, timeout=5 * SLOW), "no D")
    time.sleep(0.5)
    check(not cec_nodes(), "node without a U")
    t = time.monotonic()
    stop_daemon()
    node = wait_for(lambda: [n for n in cec_nodes() if node_ok(n)], 3 * SLOW)
    info(f"disconnect -> node {(time.monotonic() - t) * 1000:.0f} ms")
    check(node, "the gate stayed closed after the disconnect")


@scenario("daemon_gate_cap", limit=300)
def sc_daemon_gate_cap():
    """A daemon that never answers D: the port registers again after 10 s, with a warning."""
    live()
    d = G.daemon
    d.up = None
    m, h0 = d.mark(), len(G.holder.text())
    freeze()
    D = d.wait("D", m, timeout=5 * SLOW)
    check(D, "no D")
    N = d.wait("N", m, timeout=15 * SLOW)
    check(N, "no node after the cap")
    dt = N[0] - D[0]
    info(f"D -> N {dt:.3f} s without U")
    check(9.9 <= dt <= 10.0 + 2 * SLOW, f"D -> N {dt:.3f} s")
    check(G.holder.has(r"registering again after 10000 ms without the daemon's answer", h0),
          "holder log")


def cpu_s(pid):
    """The CPU time of process pid so far, every thread's (utime + stime), in seconds."""
    f = read(f"/proc/{pid}/stat", "").rsplit(")", 1)[1].split()
    return (int(f[11]) + int(f[12])) / os.sysconf("SC_CLK_TCK")


@scenario("pa_from_elsewhere_while_gone")
def sc_pa_from_elsewhere_while_gone():
    """F103, the HDMI replug: while the daemon's PA is f.f.f.f (the cable is out, every transmit
    fails), another process writes 2.0.0.0 (cecd, from DRM's cached EDID) and the core's claim
    fails on the dead link; the holder sets f.f.f.f back, so the daemon's 2.0.0.0 on replug is
    a change and claims LA 4 again for the playback client, with no restart."""
    node = live(la4=True)
    d = G.daemon
    m, h0 = d.mark(), len(G.holder.text())
    d.dead = True
    d.send(b"P", 1, struct.pack("<H", PA_INVALID))
    check(wait_for(lambda: status_pa(node) == "f.f.f.f" and status_mask(node) == 0, 3 * SLOW),
          f"not f.f.f.f without LA: {cec_status(node)!r}")
    fd = os.open(node, os.O_RDWR | os.O_NONBLOCK)
    try:
        fcntl.ioctl(fd, CEC_ADAP_S_PHYS_ADDR, struct.pack("<H", PA))
    finally:
        os.close(fd)
    t = time.monotonic()
    logged = G.holder.wait_log(r"physical address 2\.0\.0\.0 set from elsewhere while the display is "
                               r"gone; back to f\.f\.f\.f", h0)
    back = wait_for(lambda: status_pa(node) == "f.f.f.f", 3 * SLOW)
    took = time.monotonic() - t
    em = [f"{e[1]} {e[3].hex()}" for e in d.events[m:] if e[1] in ("E", "M")]
    info(f"PA from elsewhere -> f.f.f.f again {took * 1000:.0f} ms; E/M to the daemon since its "
         f"f.f.f.f: {em}; adapter: {cec_status(node)!r}")
    check(logged and back, f"the holder left PA {status_pa(node)}")
    # The replug comes seconds later, after the failed claim's thread has ended (a valid PA
    # while it runs is a WARN_ON in 5.15's cec_claim_log_addrs()).
    check(wait_for(lambda: "configuring: 0" in cec_status(node), 5 * SLOW),
          f"the claim on the dead link did not end: {cec_status(node)!r}")
    d.dead = False
    d.send(b"P", 1, struct.pack("<H", PA))
    check(wait_for(lambda: node_ok(node, LA4_MASK), 5 * SLOW),
          f"LA 4 not claimed again after the daemon's PA: {cec_status(node)!r}")
    check(power_query(node)[0], "no reply after the replug")


@scenario("freeze_kept_fd_no_spin")
def sc_freeze_kept_fd_no_spin():
    """At a freeze the kept fd's adapter goes (POLLERR/POLLHUP, then ENODEV) before the reader's
    wake datagram: the holder stops polling it, so poll() doesn't spin: its CPU time over 5
    freezes stays flat."""
    live()
    d = G.daemon
    pid = G.holder.p.pid
    c0, t0 = cpu_s(pid), time.monotonic()
    for _ in range(5):
        m = d.mark()
        freeze()
        died_and_back(d, m)
    time.sleep(0.5)
    used, wall = cpu_s(pid) - c0, time.monotonic() - t0
    info(f"holder CPU {used:.2f} s over 5 freezes in {wall:.1f} s")
    check(used < 0.1 * wall + 0.2 * SLOW, f"holder CPU {used:.2f} s in {wall:.1f} s")


@scenario("r2_peer_not_reading")
def sc_r2_peer_not_reading():
    """R2: a client that stops reading is dropped at its 64 KiB cap; the holder keeps
    answering pulse8-cec and the daemon meanwhile."""
    node = live(la4=True)
    km, h0 = G.kmsg.mark(), len(G.holder.text())
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(SOCK)
    s.sendall(frame(b"H", 0, bytes([1, 0]) + b"S"))
    q = BgQuery(node)
    s.settimeout(10)
    try:
        s.sendall(frame(b"Q", 0) * 8000)
    except OSError:
        pass
    dropped = G.holder.wait_log(r"client \d+: output over 65536 bytes: dropping it", h0, 5)
    ok, took, out = q.result()
    s.close()
    info(f"cec-ctl meanwhile {took * 1000:.0f} ms")
    check(dropped, "the client was not dropped at the cap")
    check(ok, f"no reply meanwhile: {out[-200:]}")
    check(" daemon attached " in port_line(), "the daemon lost its connection")
    check(not any("pulse8" in line and ("timeout" in line or "failed" in line) for line in G.kmsg.since(km)),
          "pulse8-cec timed out")


class CecClient:
    """libcec's cec-client (Linux kernel backend) on the node, commands on its stdin."""

    def __init__(self, node):
        self.log = open(f"/tmp/cec-client-{time.monotonic():.3f}.log", "w+")
        env = dict(os.environ, LD_LIBRARY_PATH=f"{LIBCEC}/usr/lib")
        self.p = subprocess.Popen([f"{LIBCEC}/usr/bin/cec-client", "-t", "p", "-d", "31", node],
                                  stdin=subprocess.PIPE, stdout=self.log, stderr=subprocess.STDOUT,
                                  env=env)

    def text(self):
        self.log.flush()
        return read(self.log.name, "")

    def count(self, pat):
        return len(re.findall(pat, self.text()))

    def registered(self, n, timeout=15.0):
        return wait_for(lambda: self.count(r"CEC client registered") >= n, timeout * SLOW, 0.1)

    def pow0(self):
        """<Give Device Power Status> to the TV through libcec ('tx 40:8f', not 'pow 0', which
        libcec may answer from its cache): True when the TV's reply shows in its traffic log."""
        before = self.count(r">> 04:90:00")
        self.p.stdin.write(b"tx 40:8f\n")
        self.p.stdin.flush()
        return bool(wait_for(lambda: self.count(r">> 04:90:00") > before, 5 * SLOW, 0.05))

    def stop(self):
        if self.p.poll() is None:
            self.p.send_signal(signal.SIGTERM)
            try:
                self.p.wait(10)
            except subprocess.TimeoutExpired:
                self.p.kill()
                self.p.wait()


@scenario("libcec")
def sc_libcec():
    """libcec (Round 3): registers and keeps our PA; a round trip; a daemon restart goes
    unnoticed; a freeze ends its connection and it reconnects to the re-created node."""
    check(LIBCEC, "no libcec (--libcec)")
    node = live()
    c = CecClient(node)
    try:
        check(c.registered(1), f"cec-client did not register: {c.text()[-500:]}")
        check(status_pa(node) == "2.0.0.0" and status_mask(node) == LA4_MASK,
              f"after registering: {cec_status(node)!r}")
        check(c.pow0(), "no round trip through libcec")
        time.sleep(1)  # libcec's own queries after registering
        stop_daemon()
        G.daemon = FakeDaemon()
        check(G.daemon.wait_node(1, 5 * SLOW), "no node after the restart")
        time.sleep(1)
        lost = c.count(r"Connection lost")
        check(lost == 0 and c.pow0(), f"daemon restart: connection lost {lost}")
        freeze()
        lost = wait_for(lambda: c.count(r"Connection lost") >= 1, 5 * SLOW, 0.05)
        back = c.registered(2, 20)
        info(f"freeze: connection lost {bool(lost)}, registered again {bool(back)}, "
             f"failed reconnects {c.count(r'Failed to reconnect')}")
        check(lost and back and c.pow0(), "libcec did not reconnect after the freeze")
    finally:
        c.stop()


@scenario("status_live")
def sc_status_live():
    node = live()
    rc, lines = status()
    info(" | ".join(lines))
    check(rc == 0 and len(lines) >= 3, f"status rc {rc}")
    h = re.fullmatch(r"holder protocol 1\.0 build ([0-9a-f]{16})", lines[0])
    b = re.fullmatch(r"binary protocol 1\.0 build ([0-9a-f]{16})", lines[1])
    check(h and b and h.group(1) == b.group(1), "version lines")
    check(re.fullmatch(rf"{re.escape(KEY)} node {node} adapter serio\d+ pts \d+ pa 2\.0\.0\.0 "
                       rf"daemon attached state live opens 0", lines[2]), "port line")


@scenario("barrier_no_death")
def sc_barrier_no_death():
    """The barrier rows of §3.5 against a live holder, with a fake seat0 (never active yet)."""
    live(seats=True)
    rc, outcome, waited, took = barrier()
    info(f"{outcome}, holder {waited} ms, client {took * 1000:.0f} ms")
    check(rc == 0 and outcome == "no port died since the last barrier", outcome)


@scenario("seat_never_active")
def sc_seat_never_active():
    """§3.2: seat0 never active: no seat wait; the barrier answers at once."""
    live(seats=True)
    d = G.daemon
    m, h0 = d.mark(), len(G.holder.text())
    freeze()
    D, node, N = died_and_back(d, m)
    rc, outcome, waited, took = barrier()
    info(f"D -> N {(N[0] - D[0]) * 1000:.0f} ms; barrier: {outcome}, holder {waited} ms")
    check(N[0] - D[0] < 1.0 * SLOW, "the node waited")
    check("waiting for seat0" not in G.holder.text()[h0:], "seat wait")
    check(outcome == "seat0 had no active session before the freeze", outcome)


@scenario("barrier_no_consumer")
def sc_barrier_no_consumer():
    live(seats=True)
    d = G.daemon
    seat(True)
    time.sleep(1.2)  # no consumer's close within CLOSE_WINDOW_MS of the death
    m = d.mark()
    freeze()
    died_and_back(d, m)
    rc, outcome, waited, took = barrier()
    info(f"{outcome}, holder {waited} ms")
    check(outcome == "no other process had a node open before the freeze", outcome)


@scenario("barrier_opened")
def sc_barrier_opened():
    live(seats=True)
    d = G.daemon
    seat(True)
    c = Consumer(reopen=True)
    try:
        m = d.mark()
        freeze()
        check(d.wait("D", m, timeout=5 * SLOW), "no D")
        rc, outcome, waited, took = barrier()
        info(f"{outcome}, holder {waited} ms, client {took * 1000:.0f} ms; consumer opens {c.opens}")
        check(outcome == "every new node was opened by its consumer", outcome)
        check(waited < 1500, f"waited {waited} ms")
    finally:
        c.stop()


@scenario("barrier_not_opened")
def sc_barrier_not_opened():
    live(seats=True)
    d = G.daemon
    seat(True)
    c = Consumer(reopen=False)
    try:
        m = d.mark()
        freeze()
        check(d.wait("D", m, timeout=5 * SLOW), "no D")
        rc, outcome, waited, took = barrier()
        info(f"{outcome}, holder {waited} ms")
        check(outcome == "a new node was not opened within 300 ms", outcome)
    finally:
        c.stop()


@scenario("barrier_cap")
def sc_barrier_cap():
    live(seats=True)
    d = G.daemon
    seat(True)
    c = Consumer(reopen=True)
    try:
        d.up = 3.0
        m = d.mark()
        freeze()
        check(d.wait("D", m, timeout=5 * SLOW), "no D")
        rc, outcome, waited, took = barrier()
        info(f"{outcome}, holder {waited} ms, client {took * 1000:.0f} ms")
        check(outcome == "hard cap of 1.5 s" and 1490 <= waited <= 1600, f"{outcome}, {waited} ms")
        check(d.wait_node(1, 5 * SLOW), "no node after the U")
    finally:
        c.stop()


@scenario("consumer_open_before_watch")
def sc_consumer_open_before_watch():
    """A consumer that opens a new node before the holder's watch exists (its IN_OPEN missed)
    and configures it, as cecd on udev's add: the holder counts it as a consumer at the next
    death, so the barrier waits for the new node instead of answering "no consumer"."""
    live(seats=True)
    d = G.daemon
    seat(True)

    def recreate():
        d.send(b"C", 1)
        d.send(b"O", 1, KEY.encode())

    node, fd = open_before_watch(G.holder.p.pid, recreate, 10 * SLOW)
    try:
        claim_playback(fd)
        check(wait_for(lambda: status_mask(node) == LA4_MASK, 5 * SLOW),
              f"LA 4 not claimed on {node}: {cec_status(node)!r}")
        line = port_line()
        check(line.endswith(" opens 0"), f"the holder saw the open: {line}")
        m = d.mark()
        freeze()
        died_and_back(d, m)
    finally:
        os.close(fd)
    rc, outcome, waited, took = barrier()
    info(f"{node} opened before the watch, LA 4 claimed; barrier after the freeze: {outcome}, "
         f"holder {waited} ms")
    check(outcome == "a new node was not opened within 300 ms", outcome)


@scenario("consumer_open_new_node_before_watch")
def sc_consumer_open_new_node_before_watch():
    """After a death with a consumer, the consumer opens the re-created node before the
    holder's watch exists and configures it: the barrier counts that as the node's open."""
    live(seats=True)
    d = G.daemon
    seat(True)
    c = Consumer(reopen=False)
    try:
        d.up = 0.3  # the node comes after the trace runs
        m = d.mark()
        freeze()
        check(d.wait("D", m, timeout=5 * SLOW), "no D")
        res = {}
        bt = threading.Thread(target=lambda: res.update(r=barrier()), daemon=True)
        bt.start()
        node, fd = open_before_watch(G.holder.p.pid, lambda: None, 5 * SLOW)
        try:
            claim_playback(fd)
            bt.join(5 * SLOW)
            line = port_line()
        finally:
            os.close(fd)
    finally:
        c.stop()
    check("r" in res, "the barrier did not return")
    rc, outcome, waited, took = res["r"]
    info(f"{node} opened before the watch and configured; barrier: {outcome}, holder {waited} ms")
    check(line.endswith(" opens 0"), f"the holder saw the open: {line}")
    check(outcome == "every new node was opened by its consumer" and waited < 1500, f"{outcome}, {waited} ms")


@scenario("seat_gate_waits")
def sc_seat_gate_waits():
    """§3.2: seat0 lost its session just before the freeze: no node until it is active
    again; the barrier meanwhile answers after 250 ms."""
    live(seats=True)
    d = G.daemon
    seat(True)
    c = Consumer(reopen=True)
    try:
        seat(False)
        m, h0 = d.mark(), len(G.holder.text())
        freeze()
        D = d.wait("D", m, timeout=5 * SLOW)
        check(D, "no D")
        rc, outcome, waited, took = barrier()
        st = port_line()
        time.sleep(max(0.0, D[0] + 1.0 - time.monotonic()))
        early = cec_nodes()
        t = time.monotonic()
        seat(True)
        N = d.wait("N", m, timeout=3 * SLOW)
        info(f"barrier: {outcome}, holder {waited} ms; status meanwhile: {st}; "
             f"seat0 active -> N {(N[0] - t) * 1000 if N else -1:.0f} ms")
        check(not early, f"node before seat0 was active: {early}")
        check(N and N[0] - t < 1.0 * SLOW, "node not back after seat0 was active")
        check("state waiting-for-seat0" in st, "status")
        check(outcome == "seat0 not active within 250 ms" and 240 <= waited <= 400, f"{outcome}, {waited} ms")
        check(G.holder.has(r"waiting for seat0's active session", h0), "holder log")
    finally:
        c.stop()


@scenario("seat_gate_cap", limit=300)
def sc_seat_gate_cap():
    """seat0 never comes back: the port registers after 10 s, with a warning."""
    live(seats=True)
    d = G.daemon
    seat(True)
    seat(False)
    G.seat_lost = time.monotonic()
    m, h0 = d.mark(), len(G.holder.text())
    freeze()
    D = d.wait("D", m, timeout=5 * SLOW)
    check(D, "no D")
    N = d.wait("N", m, timeout=15 * SLOW)
    check(N, "no node after the cap")
    dt = N[0] - D[0]
    info(f"D -> N {dt:.3f} s without seat0")
    check(9.9 <= dt <= 10.0 + 2 * SLOW, f"D -> N {dt:.3f} s")
    check(G.holder.has(r"registering again after 10000 ms without seat0's active session", h0),
          "holder log")


@scenario("seat_lost_long_before", limit=300)
def sc_seat_lost_long_before():
    """seat0 lost its session more than 30 s before the death: no wait (§3.2's window)."""
    check(G.seat_lost is not None and G.seats, "needs seat_gate_cap first")
    live(seats=True)
    d = G.daemon
    time.sleep(max(0.0, G.seat_lost + 31 - time.monotonic()))
    m, h0 = d.mark(), len(G.holder.text())
    freeze()
    D, node, N = died_and_back(d, m)
    info(f"D -> N {(N[0] - D[0]) * 1000:.0f} ms, seat0 lost {time.monotonic() - G.seat_lost:.0f} s before")
    check(N[0] - D[0] < 1.0 * SLOW and "waiting for seat0" not in G.holder.text()[h0:], "seat wait")
    rc, outcome, waited, took = barrier()
    check(outcome == "seat0 had no active session before the freeze", outcome)


@scenario("holder_stop")
def sc_holder_stop():
    """SIGTERM: every node goes; status then exits 4 and the barrier 0 at once."""
    live()
    rc = G.holder.stop()
    stop_holder()
    check(rc == 0, f"holder exit {rc}")
    check(wait_for(lambda: not cec_nodes(), 3 * SLOW), f"nodes left: {cec_nodes()}")
    check(not os.path.exists(SOCK), "socket left")
    src, _ = status()
    brc, outcome, waited, took = barrier()
    info(f"status {src}; barrier rc {brc} after {took * 1000:.0f} ms: {outcome}")
    check(src == 4, f"status exit {src}")
    check(brc == 0 and took < 1.0 * SLOW and "no holder" in outcome, "barrier")


# ------------------------------------------------------------------ systemd suite

PKG = os.path.join(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))),
                   "packaging")
VT = "/run/vmtest"
UNITS = "/run/systemd/system"
HOLDER_U = "nvidia-dp-cec-holder.service"
DAEMON_U = "nvidia-dp-cecd.service"
FAKE_DROPIN = f"{UNITS}/{DAEMON_U}.d/50-vmtest-fake-daemon.conf"


def sctl(*args, timeout=60):
    return run("systemctl", *args, timeout=timeout)


def prop(unit, name):
    return run("systemctl", "show", "-p", name, "--value", unit)[1].strip()


def journal(*units, since=None):
    args = ["journalctl", "-b", "--no-pager", "-o", "cat"]
    for u in units:
        args += ["-u", u]
    return run(*args)[1]


def systemd_version():
    m = re.search(r"systemd (\d+)", run("systemctl", "--version")[1])
    return int(m.group(1)) if m else 0


def install_units(fake=True):
    """The units of packaging/ as written, @DAEMON@ filled in as the installers do, as runtime
    units; the daemon's ExecStart replaced by the fake daemon when fake."""
    os.makedirs(VT, exist_ok=True)
    shutil.copy(BIN, f"{VT}/nvidia-dp-cecd")
    shutil.copy(os.path.abspath(__file__), f"{VT}/holder_vm.py")
    for u in (HOLDER_U, DAEMON_U):
        write(f"{UNITS}/{u}", read(f"{PKG}/{u}").replace("@DAEMON@", f"{VT}/nvidia-dp-cecd"))
    d = f"{UNITS}/systemd-suspend.service.d"
    os.makedirs(d, exist_ok=True)
    write(f"{d}/90-nvidia-dp-cec.conf",
          read(f"{PKG}/90-nvidia-dp-cec.conf").replace("@DAEMON@", f"{VT}/nvidia-dp-cecd"))
    os.makedirs(os.path.dirname(FAKE_DROPIN), exist_ok=True)
    if fake:
        write(FAKE_DROPIN, f"[Service]\nExecStart=\nExecStart={sys.executable} {VT}/holder_vm.py fake-daemon\n")
    elif os.path.exists(FAKE_DROPIN):
        os.remove(FAKE_DROPIN)
    rc, out = sctl("daemon-reload")
    check(rc == 0, f"daemon-reload: {out}")


def link_modules(moddir):
    """vng --systemd links a non-host kernel's modules into /lib/modules before systemd starts,
    but its writable overlay of /usr hides that link from the units: link them again."""
    rel = os.uname().release
    if not moddir or os.path.isdir(f"/lib/modules/{rel}/kernel"):
        return
    try:
        os.symlink(moddir, f"/usr/lib/modules/{rel}")
    except OSError:
        subprocess.run(["mount", "-t", "tmpfs", "tmpfs", "/usr/lib/modules"], check=True)
        os.symlink(moddir, f"/usr/lib/modules/{rel}")
    info(f"modules: /lib/modules/{rel} -> {moddir}")


def daemon_mode(mode):
    write(f"{VT}/daemon-mode", mode)


def unit_node(timeout=10.0):
    """The node of the holder's one port, with PA 2.0.0.0."""
    return wait_for(lambda: next((n for n in cec_nodes() if node_ok(n)), None), timeout * SLOW)


def denials(text):
    return [line for line in text.splitlines()
            if re.search(r"error:|warning:|Operation not permitted|Permission denied|EPERM|EACCES|"
                         r"denied|SECCOMP|Bad system call", line)]


def mono(unit, name):
    v = prop(unit, name)
    return int(v) if v.isdigit() else 0


@scenario("systemd_start", suite="systemd")
def sc_systemd_start():
    """Both units as written, confined: modprobe without a path from the holder's
    ExecStartPre (autoload off), start order, node, PA, LA 4 and a round trip through the
    confined holder; nothing denied."""
    install_units(fake=True)
    daemon_mode("serve")
    modular = "/serport.ko" not in (read(f"/lib/modules/{os.uname().release}/modules.builtin", "") or "")
    for m in ("pulse8_cec", "serport"):
        if os.path.exists(f"/sys/module/{m}/initstate"):
            run("rmmod", m)
    write("/proc/sys/dev/tty/ldisc_autoload", "0")
    rc, out = sctl("start", HOLDER_U)
    check(rc == 0, f"start: {out}")
    check(wait_for(lambda: prop(DAEMON_U, "ActiveState") == "active", 10 * SLOW), "daemon not active")
    node = unit_node()
    check(node, f"no node: {journal(HOLDER_U, DAEMON_U)[-800:]}")
    # a built-in serport has no /sys/module entry
    loaded = [m for m in ("serport", "pulse8_cec") if os.path.exists(f"/sys/module/{m}")
              or (m == "serport" and not modular)]
    ready = mono(HOLDER_U, "ActiveEnterTimestampMonotonic")
    dstart = mono(DAEMON_U, "ExecMainStartTimestampMonotonic")
    playback(node)
    ok, took, out = power_query(node)
    j = journal(HOLDER_U, DAEMON_U)
    info(f"modules {loaded} ({'modular' if modular else 'serport built in'}); holder ready -> "
         f"daemon exec {(dstart - ready) / 1000:.1f} ms; round trip {took * 1000:.0f} ms; node {node}")
    check(set(loaded) == {"serport", "pulse8_cec"}, "modules not loaded")
    check(ready and dstart >= ready, "the daemon started before the holder was ready")
    check("socket there at start" in j, "the daemon found no socket at its start")
    check(ok, f"no reply: {out[-200:]}")
    bad = denials(j)
    check(not bad, " | ".join(bad[:4]))
    rc, out = run(BIN, "status")
    info(out.strip().replace("\n", " | "))
    check(rc == 0 and f"node {node}" in out, "status")


@scenario("systemd_udev_change", suite="systemd")
def sc_systemd_udev_change():
    """Step 4's question with the real udevd: a change uevent re-applies the node's
    permissions (IN_ATTRIB) without opening it (no IN_OPEN, no consumer)."""
    node = unit_node()
    check(node, "no node")
    ino = Inotify(node)
    rc, out = run("udevadm", "trigger", "--action=change", "--settle", node)
    time.sleep(0.3)
    ev = ino.events()
    ino.close()
    rc2, out2 = run(BIN, "status")
    info(f"udevadm trigger rc {rc}: own watch {names(ev) or 'nothing'}")
    check(not any(e & IN_OPEN for e in ev), f"udevd opened the node: {names(ev)}")
    check(out2.rstrip().endswith(" opens 0"), f"counted as a consumer: {out2}")


@scenario("systemd_suspend_barrier", suite="systemd")
def sc_systemd_suspend_barrier():
    """A system sleep through logind with pm_test=freezer: the port dies and comes back, the
    barrier drop-in runs in systemd-suspend.service and answers."""
    node = unit_node()
    check(node, "no node")
    c0 = ctime(node)
    j0 = len(journal("systemd-suspend.service"))
    write("/sys/power/pm_test", "freezer")
    try:
        rc, out = sctl("suspend")
        check(rc == 0, f"systemctl suspend: {out}")
        done = wait_for(lambda: "resume barrier:" in journal("systemd-suspend.service")[j0:], 30 * SLOW, 0.2)
    finally:
        write("/sys/power/pm_test", "none")
    j = journal("systemd-suspend.service")[j0:]
    new = unit_node()
    bl = [line for line in j.splitlines() if "resume barrier" in line]
    hj = journal(HOLDER_U)
    info(f"{bl}; node {new}")
    check(done, f"no barrier line: {j[-600:]}")
    check(new and ctime(new) != c0, "node not re-created")
    check("the serio port died" in hj and "registering again" in hj, "holder log")
    playback(new)
    check(power_query(new)[0], "no reply after the sleep")


@scenario("systemd_holder_kill", suite="systemd")
def sc_systemd_holder_kill():
    """§4: kill -9 the holder: systemd restarts it, the daemon's Requires= stops the daemon,
    the holder's Wants= starts it again; a new node and a round trip."""
    node = unit_node()
    check(node, "no node")
    pid, inv = int(prop(HOLDER_U, "MainPID")), prop(DAEMON_U, "InvocationID")
    n0 = int(prop(HOLDER_U, "NRestarts") or 0)
    t = time.monotonic()
    os.kill(pid, signal.SIGKILL)
    back = wait_for(lambda: prop(HOLDER_U, "ActiveState") == "active" and prop(HOLDER_U, "MainPID") != str(pid)
                    and prop(DAEMON_U, "ActiveState") == "active" and prop(DAEMON_U, "InvocationID") != inv,
                    15 * SLOW, 0.1)
    new = unit_node()
    took = time.monotonic() - t
    check(back, f"holder {prop(HOLDER_U, 'ActiveState')}, daemon {prop(DAEMON_U, 'ActiveState')}")
    check(int(prop(HOLDER_U, "NRestarts")) == n0 + 1, "holder NRestarts")
    check(new, "no new node")
    playback(new)
    ok, rt, _ = power_query(new)
    info(f"kill -> both active and a node {took:.2f} s; node {new}")
    check(ok, "no reply after the restart")


@scenario("systemd_exit_codes", suite="systemd", limit=300)
def sc_systemd_exit_codes():
    """§7.3 through RestartPreventExitStatus=2 3: 2 and 3 stay failed, 0 stays inactive, 1 and
    4 are restarted, 4 with a growing delay (RestartSteps=, systemd >= 254)."""
    res = {}
    for code in (2, 3, 0, 1, 4):
        daemon_mode(f"exit {code}")
        sctl("reset-failed", DAEMON_U)
        n0 = int(prop(DAEMON_U, "NRestarts") or 0)
        sctl("restart", DAEMON_U)
        starts, last = [], None
        end = time.monotonic() + (11 if code == 4 else 5)
        while time.monotonic() < end:
            s = mono(DAEMON_U, "ExecMainStartTimestampMonotonic")
            if s and s != last:
                starts.append(s)
                last = s
            time.sleep(0.05)
        sctl("stop", DAEMON_U)
        res[code] = (prop(DAEMON_U, "Result"), int(prop(DAEMON_U, "NRestarts") or 0) - n0,
                     [round((b - a) / 1e6, 2) for a, b in zip(starts, starts[1:])])
    daemon_mode("serve")
    sctl("reset-failed", DAEMON_U)
    sctl("start", DAEMON_U)
    info("; ".join(f"exit {c}: restarts {r[1]}, intervals {r[2]} s" for c, r in res.items()))
    for c in (2, 3, 0):
        check(res[c][1] == 0, f"exit {c} was restarted")
    check(res[1][1] >= 1, "exit 1 not restarted")
    iv = res[4][2]
    check(len(iv) >= 2 and 1.9 <= iv[0] <= 2.6, f"exit 4 intervals {iv}")
    if systemd_version() >= 254:
        check(iv[1] > iv[0] + 1.0, f"exit 4 delay not growing: {iv}")
    check(unit_node(), "no node after the daemon came back")


@scenario("systemd_holder_stop", suite="systemd")
def sc_systemd_holder_stop():
    """An explicit holder stop stops the daemon too (Requires=); both stay stopped."""
    check(unit_node(), "no node")
    rc, out = sctl("stop", HOLDER_U)
    time.sleep(3)
    states = (prop(HOLDER_U, "ActiveState"), prop(DAEMON_U, "ActiveState"))
    info(f"after 3 s: holder {states[0]}, daemon {states[1]}")
    check(states == ("inactive", "inactive"), f"states {states}")
    check(not cec_nodes(), f"nodes left: {cec_nodes()}")


@scenario("systemd_real_daemon", suite="systemd", limit=300)
def sc_systemd_real_daemon():
    """The real `nvidia-dp-cecd run` under its unit as written (pulling in the holder): no
    NVIDIA driver in the VM, so after the 30 s node wait it exits 2 and stays stopped."""
    install_units(fake=False)
    sctl("reset-failed", DAEMON_U)
    sctl("start", DAEMON_U)
    check(wait_for(lambda: prop(HOLDER_U, "ActiveState") == "active", 10 * SLOW), "holder not pulled in")
    t = time.monotonic()
    failed = wait_for(lambda: prop(DAEMON_U, "ActiveState") == "failed", 45 * SLOW, 0.5)
    took = time.monotonic() - t
    time.sleep(4)
    j = journal(DAEMON_U)
    st = (prop(DAEMON_U, "ActiveState"), prop(DAEMON_U, "ExecMainStatus"), prop(DAEMON_U, "NRestarts"))
    info(f"failed after {took:.1f} s: state {st[0]}, status {st[1]}, restarts {st[2]}")
    check(failed and st[0] == "failed" and st[1] == "2" and st[2] == "0", f"{st}")
    check("cannot read /proc/driver/nvidia/version" in j, f"log: {j[-400:]}")
    sctl("stop", HOLDER_U)


# ------------------------------------------------------------------ runner

def alarm(signum, frame):
    raise Fail("scenario timed out")


def run_one(kmsg, name, fn, limit):
    t_before = taint()
    mark = kmsg.mark()
    why = None
    t0 = time.monotonic()
    signal.signal(signal.SIGALRM, alarm)
    signal.alarm(int(limit * SLOW))
    try:
        fn()
    except Fail as e:
        why = str(e)
    except Exception as e:  # an unexpected errno is a failure of this scenario, not the run
        why = f"{type(e).__name__}: {e}"
    finally:
        signal.alarm(0)
    time.sleep(0.1)
    bad = [line for line in kmsg.since(mark) if BAD.search(line)]
    if bad and not why:
        why = "kernel log: " + " | ".join(bad[:5])
    new_taint = (taint() & ~t_before) & TAINT_BAD
    if new_taint and not why:
        why = f"new taint 0x{new_taint:x}"
    took = time.monotonic() - t0
    if why:
        print(f"VMTEST {LABEL} {name} FAIL ({took:.1f} s): {why}", flush=True)
        for line in kmsg.since(mark)[-30:]:
            print(f"    kmsg: {line}", flush=True)
        if G.holder:
            for line in G.holder.text().splitlines()[-30:]:
                print(f"    holder: {line}", flush=True)
        elif name.startswith("systemd_"):
            for line in journal(HOLDER_U, DAEMON_U).splitlines()[-30:]:
                print(f"    journal: {line}", flush=True)
    else:
        print(f"VMTEST {LABEL} {name} PASS ({took:.1f} s)", flush=True)
    return why is None


def main():
    global BIN, LIBCEC, LABEL, CYCLES, SLOW, KOBJ_DELAY
    if sys.argv[1:2] == ["fake-daemon"]:
        return fake_daemon_main()
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--daemon", required=True, help="the nvidia-dp-cecd binary")
    ap.add_argument("--label", required=True)
    ap.add_argument("--suite", choices=("main", "systemd"), default="main")
    ap.add_argument("--cycles", type=int, default=25)
    ap.add_argument("--only", nargs="*")
    ap.add_argument("--libcec", help="an unpacked libcec package (usr/bin/cec-client)")
    ap.add_argument("--moddir", help="the kernel's module directory, linked as /lib/modules/RELEASE "
                    "when vng --systemd's own link isn't visible")
    args = ap.parse_args()
    BIN, LABEL, CYCLES, LIBCEC = os.path.abspath(args.daemon), args.label, args.cycles, args.libcec
    if not os.path.ismount("/sys/kernel/debug"):
        subprocess.run(["mount", "-t", "debugfs", "debugfs", "/sys/kernel/debug"], check=True)
    boot_log = run("dmesg")[1]
    debug = [n for n, line in (("KASAN", "KernelAddressSanitizer initialized"),
                               ("lockdep", "Lock dependency validator")) if line in boot_log]
    SLOW = 3.0 if "KASAN" in debug else 1.0
    config = read(f"/lib/modules/{os.uname().release}/build/.config", "") or ""
    KOBJ_DELAY = "CONFIG_DEBUG_KOBJECT_RELEASE=y" in config or "vmtest-debug" in os.uname().release
    print(f"VMTEST-START {LABEL} {os.uname().release} {args.suite} {' '.join(debug)}", flush=True)
    if os.path.exists("/sys/module/suspend/parameters/pm_test_delay"):
        write("/sys/module/suspend/parameters/pm_test_delay", "1")
    if args.suite == "main":
        shutil.rmtree(SEATS, ignore_errors=True)
        rc, out = run("modprobe", "-a", "serport", "pulse8-cec")
        if rc:
            print(f"VMTEST {LABEL} modules FAIL: modprobe: {out}", flush=True)
            return 1
    else:
        run("systemctl", "is-system-running", "--wait", timeout=120)
        link_modules(args.moddir)
    kmsg = Kmsg()
    G.kmsg = kmsg
    t0 = taint()
    ok = True
    for name, fn, limit, suite in SCENARIOS:
        if suite == args.suite and (not args.only or name in args.only):
            ok &= run_one(kmsg, name, fn, limit)
    stop_holder()
    if args.suite == "systemd":
        sctl("stop", DAEMON_U, HOLDER_U)
    bad = kmsg.bad()
    new_taint = (taint() & ~t0) & TAINT_BAD
    print(f"VMTEST {LABEL} {args.suite}_kernel_log {'FAIL' if bad or new_taint else 'PASS'}"
          f"{': ' + ' | '.join(bad[:5]) if bad else ''}{f' taint 0x{new_taint:x}' if new_taint else ''}",
          flush=True)
    ok &= not bad and not new_taint
    print(f"VMTEST-END {LABEL} {args.suite} {'PASS' if ok else 'FAIL'} (taint {taint()})", flush=True)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
