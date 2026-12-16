// SPDX-License-Identifier: GPL-2.0-or-later

//! The daemon's platform services (`shared::host`): the monotonic clock since start,
//! `thread::sleep`, and stderr logging: `error: `, `warning: `, no prefix for information,
//! `debug: ` only with `-v`.

use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::shared::host::{Clock, Host, Level};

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
