// SPDX-License-Identifier: GPL-2.0-or-later

//! Platform services and the address types the daemon prints.
//!
//! - [`Clock`]: monotonic time and sleeping; [`Host`]: a [`Clock`] plus logging at a [`Level`].
//!   The daemon's is [`UserHost`] (the monotonic clock since start, `thread::sleep`, stderr);
//!   the host tests have a settable clock and a capturing log.
//! - [`log`]: stderr logging, `error: `, `warning: `, no prefix for information, `debug: ` only
//!   with `-v` ([`set_debug`]); also for code without a [`Host`] at hand (the RM call path, the
//!   holder).
//! - [`PciAddr`] (`0000:01:00.0`) and [`PhysAddr`] (`2.0.0.0`), with their `Display` forms.
//!
//! The DRM connector lookup is not a platform service: it is the display registry's
//! (`daemon/src/registry.rs`, `Registrar::find_connector`).

use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Monotonic time and sleeping. Daemon: the standard library's `Instant` since start and
/// `thread::sleep`. Tests: a settable clock that records sleeps.
pub(crate) trait Clock {
    /// Milliseconds since an arbitrary fixed point (the daemon's start).
    fn now_ms(&self) -> u64;
    /// Sleeps (AUX retries, F15).
    fn sleep_us(&self, us: u32);
}

/// Severity of a log message, most severe first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    /// `error: `.
    Err,
    /// `warning: `.
    Warn,
    /// No prefix.
    Info,
    /// `debug: `, only with `-v`.
    Debug,
}

/// Logging at a [`Level`]. Daemon: stderr ([`log`]). Tests: a capturing log.
pub(crate) trait Host: Clock {
    /// One message, without a trailing newline.
    fn log(&self, level: Level, msg: fmt::Arguments<'_>);
    /// Callers skip formatting debug messages when false.
    fn log_enabled(&self, level: Level) -> bool;
}

/// PCI address of a GPU, as the daemon's DRM connector lookup matches it (the `device` link of
/// `/sys/class/drm/cardN`) and the holder's port key names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PciAddr {
    pub(crate) domain: u32,
    pub(crate) bus: u32,
    /// `PCI_DEVFN(slot, 0)`: RM reports domain, bus and slot only (`NV0000_CTRL_GPU_GET_PCI_INFO`),
    /// and NVIDIA GPUs are function 0 (nvkms prints them the same way).
    pub(crate) devfn: u32,
}

/// `0000:01:00.0`.
impl fmt::Display for PciAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04x}:{:02x}:{:02x}.{:x}", self.domain, self.bus, self.devfn >> 3, self.devfn & 7)
    }
}

/// A CEC physical address, printed as `2.0.0.0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PhysAddr(pub(crate) u16);

impl fmt::Display for PhysAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let p = self.0;
        write!(f, "{:x}.{:x}.{:x}.{:x}", p >> 12, (p >> 8) & 0xf, (p >> 4) & 0xf, p & 0xf)
    }
}

static DEBUG: AtomicBool = AtomicBool::new(false);

/// Enables debug messages (`-v`).
pub(crate) fn set_debug(on: bool) {
    DEBUG.store(on, Ordering::Relaxed);
}

/// Whether messages at `level` are printed.
pub(crate) fn log_enabled(level: Level) -> bool {
    level != Level::Debug || DEBUG.load(Ordering::Relaxed)
}

/// One message on stderr, with its level's prefix and a newline, if `level` is enabled. Also for
/// code without a [`UserHost`] at hand (the RM call path).
pub(crate) fn log(level: Level, msg: fmt::Arguments<'_>) {
    if !log_enabled(level) {
        return;
    }
    let prefix = match level {
        Level::Err => "error: ",
        Level::Warn => "warning: ",
        Level::Info => "",
        Level::Debug => "debug: ",
    };
    // Nothing to do when stderr is gone.
    let _ = writeln!(std::io::stderr().lock(), "{prefix}{msg}");
}

/// `Clock` + `Host` of the daemon. A copy shares the clock.
#[derive(Clone, Copy)]
pub(crate) struct UserHost {
    t0: Instant,
}

impl UserHost {
    pub(crate) fn new() -> Self {
        UserHost { t0: Instant::now() }
    }
}

impl Clock for UserHost {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.t0.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn sleep_us(&self, us: u32) {
        std::thread::sleep(Duration::from_micros(u64::from(us)));
    }
}

impl Host for UserHost {
    fn log(&self, level: Level, msg: fmt::Arguments<'_>) {
        log(level, msg);
    }

    fn log_enabled(&self, level: Level) -> bool {
        log_enabled(level)
    }
}
