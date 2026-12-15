// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Logic shared by the kernel module and the userspace helper, unit-tested on the host
//! (`tests/host/`, `make test-rust`).
//!
//! Inclusion rules (design `docs/reports/oo-design-76859d7.md` §1, §3.1):
//! - Each crate includes this tree as source: the module as
//!   `#[path = "../shared/mod.rs"] mod shared;` in `kmod/nvidia_dp_cec.rs`, the host tests as
//!   `#[path = "../../shared/mod.rs"] mod shared;` in `tests/host/lib.rs`.
//! - Only `core`: no `std`, no `alloc`, nothing from the kernel crate, no clock, no I/O.
//! - Items are `pub(crate)`. Modules here refer to each other only through `super::`, never
//!   through `crate::`, so they compile under any crate root.
//! - Nothing newer than rustc 1.78, the kernel's minimum for 6.17
//!   (`scripts/min-tool-version.sh`).
//! - No file named after a built-in crate (`core.rs`, `alloc.rs`, `std.rs`, `kernel.rs`,
//!   `test.rs`).
//! - The module's `W=1` build is the dead-code gate: everything here is used by the module.
//!
//! Ported from the helper (`src/`):
//! - [`dpcd`]: DPCD register map (`src/dpcd.h`) and the rule-1 write window.
//! - [`aux`]: chunked AUX reads/writes with retries over an [`aux::AuxBackend`]
//!   (`src/aux.c`).
//! - [`tunnel`]: CEC tunneling registers and the per-display DPCD probe
//!   (`src/cec_tunnel.c`, `src/discover.c`).
//! - [`edid`]: CEC physical address (`src/edid.c`).
//! - [`pump`]: when to poll, re-check and rescan (`src/service.c`, D17), the
//!   DP IRQ filter and when the pump work runs next.
//! - [`scan`]: what the display scan remembers between scans (display list, probed displays).
//! - [`attach`]: which GPUs are set up as RM attaches them, and the waiting state at boot (D21).
//! - [`uapi`]: mirror of `include/uapi/nvidia-dp-cec.h`, the module ↔ helper interface.
//!
//! Interfaces of the one implementation (design §4):
//! - [`host`]: the platform services `Clock` and `Host`, and the PCI and physical address types.
//! - [`rm`]: the RM call paths `RmCall` and `RmClient`, and the RM ABI both use ([`rm::abi`]).
//! - [`engine`]: what the scan reports (`DisplayFacts`) and where (`CecPort`), `AdapterId`,
//!   `AdapterIo`, `Request`.

pub(crate) mod attach;
pub(crate) mod aux;
pub(crate) mod dpcd;
pub(crate) mod edid;
// Temporary (design §9 step 2): the module's shells adopt these interfaces in steps 3a-4b;
// step 4b removes the `allow`s here and on `rm::{RmCall, RmClient, EventTarget}`.
#[allow(dead_code)]
pub(crate) mod engine;
#[allow(dead_code)]
pub(crate) mod host;
pub(crate) mod pump;
pub(crate) mod rm;
pub(crate) mod scan;
pub(crate) mod tunnel;
pub(crate) mod uapi;
