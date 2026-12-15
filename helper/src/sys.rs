// SPDX-License-Identifier: MIT

//! The FFI the standard library lacks (design `docs/reports/oo-design-76859d7.md` §8.3, Decision
//! 2 = A: no external crates): `ioctl`, `poll`, `sigaction`, `geteuid`, `getrusage`,
//! `clock_gettime`. The only `extern "C"` block of the helper.
//!
//! Layouts and constants are those of x86_64 and aarch64 Linux, identical under glibc and musl
//! (the `offset_of!` assertions below; the C `offsetof` print of every field from `cc` and from
//! the musl headers is recorded with step 6). The one glibc/musl difference is the type of
//! `ioctl`'s request argument.

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("sys.rs has the layouts and constants of x86_64 and aarch64 Linux only");

use std::ffi::{c_int, c_long, c_short, c_ulong};
use std::io;
use std::mem::{offset_of, size_of};
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};

/// `O_NONBLOCK` (`asm-generic/fcntl.h`; x86_64 and aarch64).
pub(crate) const O_NONBLOCK: c_int = 0o4000;

const POLLIN: c_short = 0x001;
const POLLERR: c_short = 0x008;
const POLLHUP: c_short = 0x010;
const POLLNVAL: c_short = 0x020;
const SIGINT: c_int = 2;
const SIGTERM: c_int = 15;
const RUSAGE_SELF: c_int = 0;
const CLOCK_MONOTONIC: c_int = 1;
const CLOCK_BOOTTIME: c_int = 7;

/// `ioctl`'s request: `unsigned long` in glibc, `int` in musl.
#[cfg(target_env = "musl")]
type IoctlReq = c_int;
#[cfg(not(target_env = "musl"))]
type IoctlReq = c_ulong;

/// `struct pollfd`.
#[repr(C)]
struct PollFd {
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

/// `struct sigaction` of glibc and of musl's public `<signal.h>`: handler, mask (a 1024-bit
/// `sigset_t`), flags, restorer (design §8.3, Revision 3: musl's other order is its internal
/// `k_sigaction`, which libc translates to).
#[repr(C)]
struct SigAction {
    handler: usize,
    mask: [u64; 16],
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

extern "C" {
    fn ioctl(fd: c_int, req: IoctlReq, ...) -> c_int;
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
    fn sigaction(sig: c_int, act: *const SigAction, old: *mut SigAction) -> c_int;
    fn geteuid() -> u32;
    fn getrusage(who: c_int, usage: *mut Rusage) -> c_int;
    fn clock_gettime(clock: c_int, tp: *mut Timespec) -> c_int;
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

/// What [`poll2`] found.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Ready {
    /// The control device is readable.
    pub(crate) cec: bool,
    /// The control device reports an error or hang-up (`POLLERR`/`POLLHUP`/`POLLNVAL`).
    pub(crate) cec_hangup: bool,
    /// The RM event fd is readable.
    pub(crate) rm: bool,
    /// The RM event fd reports an error or hang-up.
    pub(crate) rm_hangup: bool,
}

const HANGUP: c_short = POLLERR | POLLHUP | POLLNVAL;

/// `poll()` for `POLLIN` on `cec` and, when given, `rm` (nfds 1 or 2: an RM fd without armed
/// OS events is never polled), for at most `timeout_ms`. `EINTR` comes back as
/// `ErrorKind::Interrupted`, so a signal ends the wait.
pub(crate) fn poll2(cec: RawFd, rm: Option<RawFd>, timeout_ms: u64) -> io::Result<Ready> {
    let mut fds = [
        PollFd { fd: cec, events: POLLIN, revents: 0 },
        PollFd { fd: rm.unwrap_or(-1), events: POLLIN, revents: 0 },
    ];
    let nfds: c_ulong = if rm.is_some() { 2 } else { 1 };
    let timeout = c_int::try_from(timeout_ms).unwrap_or(c_int::MAX);
    // SAFETY: `fds` holds `nfds` valid entries for the call.
    if unsafe { poll(fds.as_mut_ptr(), nfds, timeout) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let [c, r] = &fds;
    Ok(Ready {
        cec: c.revents & POLLIN != 0,
        cec_hangup: c.revents & HANGUP != 0,
        rm: rm.is_some() && r.revents & POLLIN != 0,
        rm_hangup: rm.is_some() && r.revents & HANGUP != 0,
    })
}

static TERMINATE: AtomicBool = AtomicBool::new(false);

extern "C" fn on_terminate_signal(_sig: c_int) {
    TERMINATE.store(true, Ordering::Relaxed);
}

/// Has SIGINT and SIGTERM set the flag [`terminated`] reads, with `sa_flags = 0`: no
/// `SA_RESTART`, so a blocking `poll`, `read` or `ioctl` returns `EINTR` and the loops see the
/// flag.
pub(crate) fn on_terminate() -> io::Result<()> {
    let sa = SigAction { handler: on_terminate_signal as extern "C" fn(c_int) as usize, mask: [0; 16], flags: 0, restorer: 0 };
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
