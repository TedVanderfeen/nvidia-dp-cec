// SPDX-License-Identifier: MIT

//! The FFI the standard library lacks (design `docs/reports/oo-design-76859d7.md` §8.3, Decision
//! 2 = A: no external crates; `docs/reports/serio-cec-design.md` §2.6 for the holder's part). The
//! only `extern "C"` block of the daemon.
//!
//! - **The daemon:** `ioctl` with its `EINTR` rule, `poll` of its fds, `sigaction`, `geteuid`,
//!   `getrusage`, `clock_gettime`.
//! - **The holder** (serio design §2.2, §2.5, §3.4, §7.1): the pty (`posix_openpt`, `unlockpt`,
//!   `TIOCGPTN`) and its `serport` attach (`TIOCSETD` `N_MOUSE`, `SPIOCSTYPE`
//!   `SERIO_PULSE8_CEC`), `poll` over N fds, threads with every signal blocked
//!   (`pthread_sigmask`), inotify, `CEC_ADAP_S_PHYS_ADDR` and `CEC_DQEVENT` on a kept
//!   `/dev/cecN` fd, and `sd_notify` (one datagram to `$NOTIFY_SOCKET`, written with `std` alone:
//!   no libsystemd).
//!
//! Layouts and constants are those of x86_64 and aarch64 Linux, identical under glibc and musl
//! (the `offset_of!` assertions below; the C `offsetof` print of every field from `cc` and from
//! the musl headers is recorded with step 6). The glibc/musl differences: the type of `ioctl`'s
//! request argument, the size of `struct rusage`, and which signals `sigfillset` leaves out (each
//! C library's internal ones).

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("sys.rs has the layouts and constants of x86_64 and aarch64 Linux only");

use std::env;
use std::ffi::{c_char, c_int, c_long, c_short, c_ulong, CString, OsStr};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::mem::{offset_of, size_of};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// `O_RDWR` (`asm-generic/fcntl.h`; x86_64 and aarch64, glibc and musl alike).
const O_RDWR: c_int = 0o2;
/// `O_NOCTTY` (`asm-generic/fcntl.h`): a tty opened by the holder, a session leader under
/// systemd, must not become its controlling terminal.
const O_NOCTTY: c_int = 0o400;
/// `O_NONBLOCK` (`asm-generic/fcntl.h`; x86_64 and aarch64); also `IN_NONBLOCK`
/// (`uapi/linux/inotify.h`).
pub(crate) const O_NONBLOCK: c_int = 0o4000;
/// `O_CLOEXEC` (`asm-generic/fcntl.h`; x86_64 and aarch64); also `IN_CLOEXEC`
/// (`uapi/linux/inotify.h`).
const O_CLOEXEC: c_int = 0o2000000;

/// `poll` events (`uapi/asm-generic/poll.h`; glibc `bits/poll.h`, musl `poll.h`).
const POLLIN: c_short = 0x001;
const POLLPRI: c_short = 0x002;
const POLLOUT: c_short = 0x004;
const POLLERR: c_short = 0x008;
const POLLHUP: c_short = 0x010;
const POLLNVAL: c_short = 0x020;
/// Signal numbers (`uapi/asm-generic/signal.h`; x86_64 and aarch64).
const SIGINT: c_int = 2;
const SIGTERM: c_int = 15;
/// `pthread_sigmask`'s `how` (`uapi/asm-generic/signal-defs.h`; glibc `bits/sigaction.h`, musl
/// `signal.h`).
const SIG_BLOCK: c_int = 0;
const SIG_SETMASK: c_int = 2;
/// `RUSAGE_SELF` (`uapi/linux/resource.h`).
const RUSAGE_SELF: c_int = 0;
/// Clock ids (`uapi/linux/time.h`).
const CLOCK_MONOTONIC: c_int = 1;
const CLOCK_BOOTTIME: c_int = 7;

/// `TIOCGPTN` = `_IOR('T', 0x30, unsigned int)` (`uapi/asm-generic/ioctls.h`; x86_64 and
/// aarch64).
const TIOCGPTN: u32 = 0x8004_5430;
/// `TIOCSETD` (`uapi/asm-generic/ioctls.h`; x86_64 and aarch64): takes an `int`.
const TIOCSETD: u32 = 0x5423;
/// `N_MOUSE` (`uapi/linux/tty.h`): the line discipline `serport` registers.
const N_MOUSE: c_int = 2;
/// `SPIOCSTYPE` = `_IOW('q', 0x01, unsigned long)` (`uapi/linux/serio.h`): `serport_set_type()`
/// takes the proto from bits 0–7, the id from 8–15 and the extra byte from 16–23.
const SPIOCSTYPE: u32 = 0x4008_7101;
/// `SERIO_PULSE8_CEC` (`uapi/linux/serio.h`): the proto `pulse8-cec` matches, with the type
/// `SERIO_RS232` that `serport_ldisc_read()` sets itself.
const SERIO_PULSE8_CEC: c_ulong = 0x40;
/// `CEC_ADAP_S_PHYS_ADDR` = `_IOW('a', 2, __u16)` (`uapi/linux/cec.h`).
const CEC_ADAP_S_PHYS_ADDR: u32 = 0x4002_6102;
/// `CEC_DQEVENT` = `_IOWR('a', 7, struct cec_event)` (`uapi/linux/cec.h`).
const CEC_DQEVENT: u32 = 0xc050_6107;
/// `CEC_EVENT_STATE_CHANGE` (`uapi/linux/cec.h`): the adapter's PA or logical addresses changed,
/// or the initial state that every open queues.
pub(crate) const CEC_EVENT_STATE_CHANGE: u32 = 1;

/// The size field of an `_IOC` request (`uapi/asm-generic/ioctl.h`: 14 bits from bit 16).
const fn ioc_size(req: u32) -> usize {
    (req >> 16 & 0x3fff) as usize
}
const _: () = {
    assert!(ioc_size(TIOCGPTN) == size_of::<u32>());
    assert!(ioc_size(SPIOCSTYPE) == size_of::<c_ulong>());
    assert!(ioc_size(CEC_ADAP_S_PHYS_ADDR) == size_of::<u16>());
    assert!(ioc_size(CEC_DQEVENT) == size_of::<CecEventRaw>());
};

/// `ioctl`'s request: `unsigned long` in glibc, `int` in musl.
#[cfg(target_env = "musl")]
type IoctlReq = c_int;
#[cfg(not(target_env = "musl"))]
type IoctlReq = c_ulong;

/// `struct pollfd` (`uapi/asm-generic/poll.h`; glibc `sys/poll.h`, musl `poll.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}
const _: () = {
    assert!(size_of::<PollFd>() == 8);
    assert!(offset_of!(PollFd, fd) == 0);
    assert!(offset_of!(PollFd, events) == 4);
    assert!(offset_of!(PollFd, revents) == 6);
};

/// `sigset_t`: 1024 bits in glibc (`bits/types/__sigset_t.h`) and in musl (`bits/alltypes.h`,
/// `128/sizeof(long)` longs), of which the kernel uses the first 64.
#[repr(C)]
#[derive(Clone, Copy)]
struct SigSet([u64; 16]);
const _: () = assert!(size_of::<SigSet>() == 128);

/// `struct sigaction` of glibc and of musl's public `<signal.h>`: handler, mask, flags, restorer
/// (design §8.3, Revision 3: musl's other order is its internal `k_sigaction`, which libc
/// translates to).
#[repr(C)]
struct SigAction {
    handler: usize,
    mask: SigSet,
    flags: c_int,
    restorer: usize,
}
const _: () = {
    assert!(size_of::<SigAction>() == 152);
    assert!(offset_of!(SigAction, handler) == 0);
    assert!(offset_of!(SigAction, mask) == 8);
    assert!(offset_of!(SigAction, flags) == 136);
    assert!(offset_of!(SigAction, restorer) == 144);
};

/// `struct timeval`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Timeval {
    pub(crate) tv_sec: c_long,
    pub(crate) tv_usec: c_long,
}
const _: () = {
    assert!(size_of::<Timeval>() == 16);
    assert!(offset_of!(Timeval, tv_sec) == 0);
    assert!(offset_of!(Timeval, tv_usec) == 8);
};

impl Timeval {
    /// In seconds.
    pub(crate) fn secs(self) -> f64 {
        self.tv_sec as f64 + self.tv_usec as f64 / 1e6
    }
}

/// `struct rusage`: glibc's is 144 bytes, musl's 272 (`long __reserved[16]`); the padded struct
/// fits both, and the kernel writes only the first 144 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Rusage {
    pub(crate) utime: Timeval,
    pub(crate) stime: Timeval,
    fields: [c_long; 14],
    reserved: [c_long; 16],
}
const _: () = {
    assert!(size_of::<Rusage>() == 272);
    assert!(offset_of!(Rusage, utime) == 0);
    assert!(offset_of!(Rusage, stime) == 16);
    assert!(offset_of!(Rusage, fields) == 32);
    assert!(offset_of!(Rusage, reserved) == 144);
};

/// `struct timespec` (64-bit `time_t` and `long` on x86_64 and aarch64, glibc and musl).
#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}
const _: () = {
    assert!(size_of::<Timespec>() == 16);
    assert!(offset_of!(Timespec, tv_sec) == 0);
    assert!(offset_of!(Timespec, tv_nsec) == 8);
};

/// `struct cec_event` (`uapi/linux/cec.h`): `payload` is the union of `struct
/// cec_event_state_change` (`phys_addr`, `log_addr_mask`, `have_conn_info`), `struct
/// cec_event_lost_msgs` and `__u32 raw[16]`.
#[repr(C)]
struct CecEventRaw {
    ts: u64,
    event: u32,
    flags: u32,
    payload: [u16; 32],
}
const _: () = {
    assert!(size_of::<CecEventRaw>() == 80);
    assert!(offset_of!(CecEventRaw, ts) == 0);
    assert!(offset_of!(CecEventRaw, event) == 8);
    assert!(offset_of!(CecEventRaw, flags) == 12);
    assert!(offset_of!(CecEventRaw, payload) == 16);
};

/// `struct inotify_event` without the `name[]` that follows it, `len` bytes padded with NULs
/// (`uapi/linux/inotify.h`; glibc and musl `sys/inotify.h`).
#[repr(C)]
struct InotifyEventHead {
    wd: i32,
    mask: u32,
    cookie: u32,
    len: u32,
}
const _: () = {
    assert!(size_of::<InotifyEventHead>() == 16);
    assert!(offset_of!(InotifyEventHead, wd) == 0);
    assert!(offset_of!(InotifyEventHead, mask) == 4);
    assert!(offset_of!(InotifyEventHead, cookie) == 8);
    assert!(offset_of!(InotifyEventHead, len) == 12);
};

extern "C" {
    fn ioctl(fd: c_int, req: IoctlReq, ...) -> c_int;
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
    fn sigaction(sig: c_int, act: *const SigAction, old: *mut SigAction) -> c_int;
    fn sigfillset(set: *mut SigSet) -> c_int;
    fn pthread_sigmask(how: c_int, set: *const SigSet, old: *mut SigSet) -> c_int;
    fn geteuid() -> u32;
    fn getrusage(who: c_int, usage: *mut Rusage) -> c_int;
    fn clock_gettime(clock: c_int, tp: *mut Timespec) -> c_int;
    fn posix_openpt(flags: c_int) -> c_int;
    fn unlockpt(fd: c_int) -> c_int;
    fn inotify_init1(flags: c_int) -> c_int;
    fn inotify_add_watch(fd: c_int, path: *const c_char, mask: u32) -> c_int;
    fn inotify_rm_watch(fd: c_int, wd: c_int) -> c_int;
}

/// What [`ioctl_ptr`] does with an `EINTR` ([`eintr_action`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Eintr {
    /// Call `ioctl` again: no stop was requested (the freezer's case at suspend).
    Retry,
    /// Return `ErrorKind::Interrupted`.
    Fail,
    /// Return `ErrorKind::Interrupted` and set the latch, so that every later call fails without
    /// calling `ioctl`.
    FailAndLatch,
}

/// The `EINTR` rule of [`ioctl_ptr`] (design §5.2). `terminated`: SIGINT or SIGTERM arrived;
/// `stop_interrupted`: an earlier ioctl was already interrupted by the stop. Under
/// `nvidia-suspend.service` an RM ioctl can sleep in nvidia.ko's PM lock until the system
/// resumes; retrying it after a stop request would block the stop past systemd's timeout.
pub(crate) fn eintr_action(terminated: bool, stop_interrupted: bool) -> Eintr {
    match (terminated, stop_interrupted) {
        (_, true) => Eintr::Fail,
        (true, false) => Eintr::FailAndLatch,
        (false, false) => Eintr::Retry,
    }
}

/// Set once an ioctl returned `EINTR` after a stop request ([`Eintr::FailAndLatch`]).
static STOP_INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// `ioctl(fd, req, arg)`, retried on `EINTR` unless a stop was requested ([`eintr_action`]).
/// Once an `EINTR` came after a stop request, this and every later call return
/// `ErrorKind::Interrupted` without calling `ioctl`. Returns its non-negative result.
///
/// # Safety
///
/// `arg` points to memory of the size and direction `req` encodes, valid for the call.
pub(crate) unsafe fn ioctl_ptr<T>(fd: RawFd, req: u32, arg: *mut T) -> io::Result<c_int> {
    if STOP_INTERRUPTED.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    loop {
        // SAFETY: `arg` matches `req` (caller); the cast is the libc's request type (on musl a
        // reinterpretation of the same 32 bits, as the C macros produce).
        let ret = unsafe { ioctl(fd, req as IoctlReq, arg) };
        if ret >= 0 {
            return Ok(ret);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
        match eintr_action(terminated(), STOP_INTERRUPTED.load(Ordering::Relaxed)) {
            Eintr::Retry => {}
            Eintr::Fail => return Err(e),
            Eintr::FailAndLatch => {
                STOP_INTERRUPTED.store(true, Ordering::Relaxed);
                return Err(e);
            }
        }
    }
}

/// A growth of [`boot_offset_ms`] by at least this much between two wakes means the system slept
/// (design §5.2).
pub(crate) const RESUME_GAP_MS: u64 = 1000;

/// `clock_gettime(clock)` in ms.
fn clock_ms(clock: c_int) -> u64 {
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a writable `struct timespec`; both clocks exist on every supported kernel,
    // so the call cannot fail.
    unsafe { clock_gettime(clock, &mut ts) };
    u64::try_from(ts.tv_sec).unwrap_or(0) * 1000 + u64::try_from(ts.tv_nsec).unwrap_or(0) / 1_000_000
}

/// `CLOCK_BOOTTIME` minus `CLOCK_MONOTONIC` in ms: the time the system spent suspended since
/// boot. `CLOCK_MONOTONIC` stops during suspend, `CLOCK_BOOTTIME` does not.
pub(crate) fn boot_offset_ms() -> u64 {
    let mono = clock_ms(CLOCK_MONOTONIC);
    clock_ms(CLOCK_BOOTTIME).saturating_sub(mono)
}

/// How long the system slept between two [`boot_offset_ms`] readings, `before` then `after`:
/// None when the offset grew by less than [`RESUME_GAP_MS`].
pub(crate) fn slept_ms(before: u64, after: u64) -> Option<u64> {
    Some(after.saturating_sub(before)).filter(|&d| d >= RESUME_GAP_MS)
}

impl PollFd {
    /// Polls `fd` for input, and for output too when `write`. A negative `fd` is skipped
    /// (`poll(2)`): its entry reports nothing.
    pub(crate) fn new(fd: RawFd, write: bool) -> Self {
        PollFd { fd, events: if write { POLLIN | POLLOUT } else { POLLIN }, revents: 0 }
    }

    /// Polls `fd` for `POLLPRI` alone: a CEC node's events, not its messages.
    pub(crate) fn new_pri(fd: RawFd) -> Self {
        PollFd { fd, events: POLLPRI, revents: 0 }
    }

    /// `POLLIN`.
    pub(crate) fn readable(&self) -> bool {
        self.revents & POLLIN != 0
    }

    /// `POLLOUT`. Only `tests/host/test_sys.rs` asks: both loops write what waits on every
    /// iteration anyway.
    #[allow(dead_code)]
    pub(crate) fn writable(&self) -> bool {
        self.revents & POLLOUT != 0
    }

    /// `POLLERR`, `POLLHUP` or `POLLNVAL`: an error, a hang-up, or an fd that isn't open.
    pub(crate) fn hangup(&self) -> bool {
        self.revents & (POLLERR | POLLHUP | POLLNVAL) != 0
    }
}

/// `poll()` on every entry of `fds` for at most `timeout`, rounded up to whole ms so that a
/// deadline never wakes the caller early (None: no timeout). Returns how many entries report
/// something. `EINTR` comes back as `ErrorKind::Interrupted`, so a signal ends the wait.
pub(crate) fn poll_fds(fds: &mut [PollFd], timeout: Option<Duration>) -> io::Result<usize> {
    let timeout = timeout.map_or(-1, |t| c_int::try_from(t.as_nanos().div_ceil(1_000_000)).unwrap_or(c_int::MAX));
    // SAFETY: `fds` is `fds.len()` valid `struct pollfd`s for the call.
    let n = unsafe { poll(fds.as_mut_ptr(), fds.len() as c_ulong, timeout) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}

static TERMINATE: AtomicBool = AtomicBool::new(false);

extern "C" fn on_terminate_signal(_sig: c_int) {
    TERMINATE.store(true, Ordering::Relaxed);
}

/// Has SIGINT and SIGTERM set the flag [`terminated`] reads, with `sa_flags = 0`: no
/// `SA_RESTART`, so a blocking `poll`, `read` or `ioctl` returns `EINTR` and the loops see the
/// flag.
pub(crate) fn on_terminate() -> io::Result<()> {
    let sa = SigAction {
        handler: on_terminate_signal as extern "C" fn(c_int) as usize,
        mask: SigSet([0; 16]),
        flags: 0,
        restorer: 0,
    };
    for sig in [SIGINT, SIGTERM] {
        // SAFETY: `sa` is a valid `struct sigaction` with an async-signal-safe handler (one
        // atomic store); the old action is not wanted.
        if unsafe { sigaction(sig, &sa, std::ptr::null_mut()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// SIGINT or SIGTERM arrived since [`on_terminate`].
pub(crate) fn terminated() -> bool {
    TERMINATE.load(Ordering::Relaxed)
}

/// Spawns thread `name` running `f` with every signal blocked that the C library lets a program
/// block (`sigfillset()` leaves out its internal ones: glibc's `SIGCANCEL` and `SIGSETXID`,
/// musl's 32–34). The mask is set in the calling thread around the spawn, so the new thread
/// inherits it and no signal reaches it before `f` runs. A SIGTERM for the process then never
/// ends a port reader's `read()` (its port would die) or the PA worker's ioctl (serio design
/// §2.2); the freezer still ends both, since its wake-up is no signal.
pub(crate) fn spawn_signals_blocked<F, T>(name: String, f: F) -> io::Result<JoinHandle<T>>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let mut all = SigSet([0; 16]);
    let mut old = SigSet([0; 16]);
    // SAFETY: `all` is a writable `sigset_t`; the call cannot fail with a valid pointer.
    unsafe { sigfillset(&mut all) };
    // SAFETY: both are `sigset_t`s; `pthread_sigmask` returns an errno value.
    let e = unsafe { pthread_sigmask(SIG_BLOCK, &all, &mut old) };
    if e != 0 {
        return Err(io::Error::from_raw_os_error(e));
    }
    let spawned = thread::Builder::new().name(name).spawn(f);
    // SAFETY: as above; restoring a mask this thread had cannot fail.
    unsafe { pthread_sigmask(SIG_SETMASK, &old, std::ptr::null_mut()) };
    spawned
}

/// The effective user is root.
pub(crate) fn is_root() -> bool {
    // SAFETY: no arguments, cannot fail.
    unsafe { geteuid() == 0 }
}

/// `getrusage(RUSAGE_SELF)`.
pub(crate) fn rusage_self() -> io::Result<Rusage> {
    let zero = Timeval { tv_sec: 0, tv_usec: 0 };
    let mut ru = Rusage { utime: zero, stime: zero, fields: [0; 14], reserved: [0; 16] };
    // SAFETY: `ru` is a writable `struct rusage` of the larger (musl) size.
    if unsafe { getrusage(RUSAGE_SELF, &mut ru) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ru)
}

/// A pty (serio design §2.2). Both ends are close-on-exec and opened with `O_NOCTTY`.
pub(crate) struct Pty {
    /// Non-blocking: the holder's main thread never blocks on it.
    pub(crate) master: File,
    /// Blocking: a reader thread sits in its `read()`.
    pub(crate) slave: File,
    /// N of `/dev/pts/N`.
    pub(crate) index: u32,
}

impl Pty {
    /// `posix_openpt()`, `unlockpt()`, `TIOCGPTN`, then opens `/dev/pts/N`.
    pub(crate) fn open() -> io::Result<Self> {
        // SAFETY: no pointers.
        let fd = unsafe { posix_openpt(O_RDWR | O_NOCTTY | O_NONBLOCK | O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just opened and has no other owner.
        let master = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        // SAFETY: `master` is an open pty master.
        if unsafe { unlockpt(master.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut index: u32 = 0;
        // SAFETY: TIOCGPTN writes an unsigned int.
        unsafe { ioctl_ptr(master.as_raw_fd(), TIOCGPTN, &mut index) }?;
        let slave = OpenOptions::new().read(true).write(true).custom_flags(O_NOCTTY).open(format!("/dev/pts/{index}"))?;
        Ok(Pty { master, slave, index })
    }

    /// Puts `serport` on the slave as a Pulse-Eight CEC port tagged with [`serio_tag`] of the
    /// pts number (`TIOCSETD` `N_MOUSE`, then `SPIOCSTYPE` `SERIO_PULSE8_CEC`, as
    /// `inputattach --pulse8-cec`), and returns the tag. `TIOCSETD` needs `serport` registered
    /// (or `dev.tty.ldisc_autoload`) and `CAP_SYS_ADMIN` (`serport_ldisc_open()`).
    ///
    /// The serio port, and with it `pulse8-cec`'s `/dev/cecN`, exists only while a thread blocks
    /// in `read()` on the slave (`serport_ldisc_read()`); that `read()` returns 0 once the port
    /// died: the master was closed (a hang-up), a signal, or the freezer at system suspend.
    pub(crate) fn attach_pulse8(&self) -> io::Result<(u8, u8)> {
        let (id, extra) = serio_tag(self.index).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("/dev/pts/{} has no 16-bit serio tag", self.index))
        })?;
        let mut ldisc = N_MOUSE;
        // SAFETY: TIOCSETD reads an int.
        unsafe { ioctl_ptr(self.slave.as_raw_fd(), TIOCSETD, &mut ldisc) }?;
        let mut ty = SERIO_PULSE8_CEC | c_ulong::from(id) << 8 | c_ulong::from(extra) << 16;
        // SAFETY: SPIOCSTYPE reads an unsigned long.
        unsafe { ioctl_ptr(self.slave.as_raw_fd(), SPIOCSTYPE, &mut ty) }?;
        Ok((id, extra))
    }
}

/// The serio `id` and `extra` bytes that tag the port of `/dev/pts/<pts>`
/// (`/sys/bus/serio/devices/serioK/id/{id,extra}`): the low and the high byte of `pts`. None
/// when `pts` doesn't fit in 16 bits.
pub(crate) fn serio_tag(pts: u32) -> Option<(u8, u8)> {
    let [id, extra] = u16::try_from(pts).ok()?.to_le_bytes();
    Some((id, extra))
}

/// Opens a `/dev/cecN` node to keep (serio design §2.5), close-on-exec and non-blocking: on a
/// blocking fd `CEC_ADAP_S_PHYS_ADDR` also waits for the logical-address claim
/// (`cec_adap_s_phys_addr()`), whose polls the holder itself answers.
pub(crate) fn open_cec(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).custom_flags(O_NONBLOCK).open(path)
}

/// `CEC_ADAP_S_PHYS_ADDR` with `pa` on the kept fd [`open_cec`] returned. It blocks until
/// `pulse8-cec`'s commands for it are answered; on an adapter that has gone it fails with
/// `ENODEV` at once (`cec_is_registered()`).
pub(crate) fn cec_set_phys_addr(node: &File, pa: u16) -> io::Result<()> {
    let mut v = pa;
    // SAFETY: CEC_ADAP_S_PHYS_ADDR reads a __u16.
    unsafe { ioctl_ptr(node.as_raw_fd(), CEC_ADAP_S_PHYS_ADDR, &mut v) }.map(drop)
}

/// One event from [`cec_dqevent`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct CecEvent {
    /// `CEC_EVENT_*`.
    pub(crate) event: u32,
    /// The physical address of a [`CEC_EVENT_STATE_CHANGE`].
    pub(crate) phys_addr: u16,
}

/// `CEC_DQEVENT` on the kept fd [`open_cec`] returned (non-blocking): the oldest queued event;
/// None when none is queued (`EAGAIN`). `ENODEV` once the adapter has gone.
pub(crate) fn cec_dqevent(node: &File) -> io::Result<Option<CecEvent>> {
    let mut ev = CecEventRaw { ts: 0, event: 0, flags: 0, payload: [0; 32] };
    // SAFETY: CEC_DQEVENT writes a `struct cec_event` (the size assertion above).
    match unsafe { ioctl_ptr(node.as_raw_fd(), CEC_DQEVENT, &mut ev) } {
        Ok(_) => Ok(Some(CecEvent { event: ev.event, phys_addr: ev.payload[0] })),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e),
    }
}

/// inotify event bits (`uapi/linux/inotify.h`; glibc and musl `sys/inotify.h`).
pub(crate) const IN_ATTRIB: u32 = 0x0000_0004;
pub(crate) const IN_CLOSE_WRITE: u32 = 0x0000_0008;
pub(crate) const IN_CLOSE_NOWRITE: u32 = 0x0000_0010;
pub(crate) const IN_OPEN: u32 = 0x0000_0020;
pub(crate) const IN_MOVED_TO: u32 = 0x0000_0080;
pub(crate) const IN_CREATE: u32 = 0x0000_0100;
pub(crate) const IN_DELETE: u32 = 0x0000_0200;
/// The queue overflowed: events were lost (the event's watch is -1).
pub(crate) const IN_Q_OVERFLOW: u32 = 0x0000_4000;
/// The watch is gone: removed, or its file deleted or unmounted. Its last event.
pub(crate) const IN_IGNORED: u32 = 0x0000_8000;
/// `inotify_add_watch()` flag: fail unless the path is a directory.
pub(crate) const IN_ONLYDIR: u32 = 0x0100_0000;

/// The read buffer of [`Inotify`]: one read needs room for `size_of::<inotify_event>() +
/// NAME_MAX + 1` (`inotify(7)`); this holds 15 such events.
const INOTIFY_BUF: usize = 4096;

/// An inotify watch descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Watch(pub(crate) c_int);

/// One inotify fd (serio design §2.5), non-blocking and close-on-exec, with its read buffer.
pub(crate) struct Inotify {
    file: File,
    buf: Box<[u8]>,
}

impl Inotify {
    /// `inotify_init1(IN_NONBLOCK | IN_CLOEXEC)`.
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: no pointers.
        let fd = unsafe { inotify_init1(O_NONBLOCK | O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just opened and has no other owner.
        let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        Ok(Inotify { file, buf: vec![0; INOTIFY_BUF].into_boxed_slice() })
    }

    /// The fd, for `poll()`.
    pub(crate) fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    /// `inotify_add_watch()`: watches `path` for the events in `mask`. A path already watched
    /// keeps its watch, with `mask` replacing its events.
    pub(crate) fn add_watch(&self, path: &Path, mask: u32) -> io::Result<Watch> {
        let path = CString::new(path.as_os_str().as_bytes()).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        // SAFETY: `path` is a NUL-terminated string valid for the call.
        let wd = unsafe { inotify_add_watch(self.fd(), path.as_ptr(), mask) };
        if wd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Watch(wd))
    }

    /// `inotify_rm_watch()`; the watch's last event is then `IN_IGNORED`. `EINVAL` when the
    /// kernel removed it already (its `IN_IGNORED` came: the file was deleted, or unmounted).
    pub(crate) fn rm_watch(&self, watch: Watch) -> io::Result<()> {
        // SAFETY: no pointers.
        if unsafe { inotify_rm_watch(self.fd(), watch.0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Reads the queued events, as many as the buffer takes; none when the queue is empty.
    pub(crate) fn read(&mut self) -> io::Result<InotifyEvents<'_>> {
        match (&self.file).read(&mut self.buf) {
            Ok(n) => Ok(inotify_events(&self.buf[..n])),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(inotify_events(&[])),
            Err(e) => Err(e),
        }
    }
}

/// One inotify event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InotifyEvent<'a> {
    pub(crate) watch: Watch,
    /// The `IN_*` bits.
    pub(crate) mask: u32,
    /// The file's name in a watched directory; empty for an event on the watched file itself.
    pub(crate) name: &'a OsStr,
}

/// The events of one inotify read ([`inotify_events`]).
pub(crate) struct InotifyEvents<'a> {
    rest: &'a [u8],
}

/// The events in `buf`, what one `read()` of an inotify fd returned: whole `struct
/// inotify_event`s, each followed by its NUL-padded name.
pub(crate) fn inotify_events(buf: &[u8]) -> InotifyEvents<'_> {
    InotifyEvents { rest: buf }
}

impl<'a> Iterator for InotifyEvents<'a> {
    type Item = InotifyEvent<'a>;

    fn next(&mut self) -> Option<InotifyEvent<'a>> {
        const HEAD: usize = size_of::<InotifyEventHead>();
        let head = self.rest.get(..HEAD)?;
        let word = |off: usize| [head[off], head[off + 1], head[off + 2], head[off + 3]];
        let len = u32::from_ne_bytes(word(offset_of!(InotifyEventHead, len))) as usize;
        let name = self.rest.get(HEAD..HEAD + len)?;
        let name = name.split(|&b| b == 0).next().unwrap_or_default();
        let event = InotifyEvent {
            watch: Watch(i32::from_ne_bytes(word(offset_of!(InotifyEventHead, wd)))),
            mask: u32::from_ne_bytes(word(offset_of!(InotifyEventHead, mask))),
            name: OsStr::from_bytes(name),
        };
        self.rest = &self.rest[HEAD + len..];
        Some(event)
    }
}

/// `sd_notify(0, state)` without libsystemd (`sd_notify(3)`; serio design §7.1): `state`, such as
/// `READY=1` or `STOPPING=1`, as one datagram to the socket in `$NOTIFY_SOCKET`. Nothing when the
/// variable is unset (not started by systemd as `Type=notify`).
pub(crate) fn sd_notify(state: &str) -> io::Result<()> {
    match env::var_os("NOTIFY_SOCKET") {
        Some(addr) => notify_socket(&addr, state),
        None => Ok(()),
    }
}

/// [`sd_notify`] to `addr`, in `$NOTIFY_SOCKET`'s form: an `AF_UNIX` path, or `@` and an
/// abstract name. `ErrorKind::Unsupported` for anything else (systemd's `vsock:` form is for
/// guests of a VM).
pub(crate) fn notify_socket(addr: &OsStr, state: &str) -> io::Result<()> {
    let to = match addr.as_bytes() {
        [b'/', ..] => SocketAddr::from_pathname(addr)?,
        [b'@', name @ ..] => SocketAddr::from_abstract_name(name)?,
        _ => return Err(io::Error::new(io::ErrorKind::Unsupported, format!("NOTIFY_SOCKET={addr:?}"))),
    };
    UnixDatagram::unbound()?.send_to_addr(state.as_bytes(), &to).map(drop)
}
