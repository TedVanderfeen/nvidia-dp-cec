// SPDX-License-Identifier: GPL-2.0 OR MIT

//! The helper's core logic, unit-tested on the host (`tests/host/`, `make test`). It keeps the
//! rules it had while the kernel module shared it, for one release (design
//! `docs/reports/userspace-only-option.md` §6, decision E).
//!
//! Inclusion rules (design `docs/reports/oo-design-76859d7.md` §1, §3.1):
//! - Each crate includes this tree as source: the helper and the host tests as
//!   `#[path = "../../shared/mod.rs"] mod shared;` in `helper/src/main.rs` and
//!   `tests/host/lib.rs`.
//! - Only `core`: no `std`, no `alloc`, nothing from the kernel crate, no clock, no I/O.
//! - Items are `pub(crate)`. Modules here refer to each other only through `super::`, never
//!   through `crate::`, so they compile under any crate root.
//! - Nothing newer than rustc 1.78, the kernel's minimum for 6.17
//!   (`scripts/min-tool-version.sh`).
//! - No file named after a built-in crate (`core.rs`, `alloc.rs`, `std.rs`, `kernel.rs`,
//!   `test.rs`).
//! - The helper build is the dead-code gate: `helper/src/main.rs` declares `mod shared` with
//!   `#[deny(dead_code)]`, so an item the helper does not use fails `make` and `make static`.
//!
//! DisplayPort and CEC tunneling:
//! - [`dpcd`]: DPCD register map and the rule-1 write window.
//! - [`aux`]: chunked AUX reads/writes with retries over an [`aux::AuxBackend`].
//! - [`tunnel`]: CEC tunneling registers and the per-display DPCD probe.
//! - [`edid`]: CEC physical address.
//! - [`pump`]: when to poll, re-check and rescan (D17), and the DP IRQ filter.
//! - [`scan`]: what the display scan remembers between scans (display list, probed displays).
//! - [`attach`]: which GPUs are set up as RM attaches them, and the waiting state at boot (D21).
//! - [`uapi`]: mirror of `include/uapi/nvidia-dp-cec.h`, the module ↔ helper interface.
//!
//! Interfaces of the one implementation (design §4):
//! - [`host`]: the platform services `Clock` and `Host`, and the PCI and physical address types.
//! - [`rm`]: the RM call paths `RmCall` and `RmClient`, and the RM ABI both use ([`rm::abi`]).
//! - [`engine`]: the one implementation of the pump run, scan and adapter requests (`Engine`,
//!   `adapter_request`, `adapter_release`, `Signals`), what the scan reports (`DisplayFacts`)
//!   and where (`CecPort`), `AdapterId`, `AdapterIo`, `Request`.

pub(crate) mod attach;
pub(crate) mod aux;
pub(crate) mod dpcd;
pub(crate) mod edid;
pub(crate) mod engine;
pub(crate) mod host;
pub(crate) mod pump;
pub(crate) mod rm;
pub(crate) mod scan;
pub(crate) mod tunnel;
pub(crate) mod uapi;
