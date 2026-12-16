// SPDX-License-Identifier: GPL-2.0-or-later

//! Platform services the shared code needs, and the address types both shells print.
//!
//! - [`Clock`]: monotonic time and sleeping.
//! - [`Host`]: a [`Clock`] plus logging at a [`Level`].
//! - [`PciAddr`] (`0000:01:00.0`) and [`PhysAddr`] (`2.0.0.0`), with their `Display` forms.
//!
//! The DRM connector lookup is not a platform service: it is the display registry's
//! (`daemon/src/registry.rs`, `Registrar::find_connector`).

use core::fmt;

/// Monotonic time and sleeping. Kernel: `Instant<Monotonic>` since load, `fsleep`. Daemon: the
/// standard library's `Instant` since start and `thread::sleep`. Tests: a settable clock that
/// records sleeps.
pub(crate) trait Clock {
    /// Milliseconds since an arbitrary fixed point (the shell's start).
    fn now_ms(&self) -> u64;
    /// May sleep: process context only (AUX retries, F15).
    fn sleep_us(&self, us: u32);
}

/// Severity of a log message, most severe first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    /// Kernel `pr_err!`; daemon `error: `.
    // Only the daemon's own code logs at this level; the shared code the module runs does not,
    // so the module's dead-code check would flag it.
    #[allow(dead_code)]
    Err,
    /// Kernel `pr_warn!`; daemon `warning: `.
    Warn,
    /// Kernel `pr_info!`; daemon without prefix.
    Info,
    /// Kernel `pr_debug!`; daemon `debug: `, only with `-v`.
    Debug,
}

/// Logging for the shared code. Kernel: `pr_*!`. Daemon: stderr (`error: `, `warning: `, ``,
/// `debug: `). Tests: a capturing log.
pub(crate) trait Host: Clock {
    /// One message, without a trailing newline.
    fn log(&self, level: Level, msg: fmt::Arguments<'_>);
    /// Callers skip formatting debug messages when false.
    fn log_enabled(&self, level: Level) -> bool;
}

/// PCI address of a GPU, as the daemon's DRM connector lookup matches it (the `device` link of
/// `/sys/class/drm/cardN`) and as uapi 0.3's `struct nvdpcec_adapter_add` carries it.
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
