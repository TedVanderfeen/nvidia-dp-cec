// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Pure logic of nvidia-dp-cec, shared by both backends and unit-tested on the
//! host (`tests/kmod-logic/`, `make test-rust`).
//!
//! Uses only `core`: no `alloc`, no `kernel::`, no clock. Ported from the
//! helper (`src/`), which stays the reference implementation:
//! - [`dpcd`]: DPCD register map (`src/dpcd.h`).
//! - [`aux`]: chunked AUX reads/writes with retries over an [`aux::AuxBackend`]
//!   (`src/aux.c`).
//! - [`tunnel`]: CEC tunneling registers and the per-display DPCD probe
//!   (`src/cec_tunnel.c`, `src/discover.c`).
//! - [`edid`]: CEC physical address (`src/edid.c`).
//! - [`pump`]: when to poll, re-check and rescan (`src/service.c`, D17), the
//!   DP IRQ filter and when the pump work runs next.
//! - [`scan`]: what the RM backend's display scan remembers between scans
//!   (display list, probed displays).
//! - [`uapi`]: mirror of `include/uapi/nvidia-dp-cec.h` for the helper backend.
//! - [`ctl`]: the helper backend's control-device protocol (the C module at
//!   commit 66794f5).
//! - [`discover`]: adapter names, physical addresses and unregistering for the
//!   in-kernel RM backend's display scan (`src/service.c`, `drm_dp_cec.c`).
//! - [`attach`]: which GPUs the in-kernel RM backend sets up as RM attaches
//!   them, and the waiting state at boot (D21).
//! - [`backend`]: the `backend` module parameter and the `nvidia_branches`
//!   modinfo string (D21).

pub(crate) mod attach;
pub(crate) mod aux;
pub(crate) mod backend;
pub(crate) mod ctl;
pub(crate) mod discover;
pub(crate) mod dpcd;
pub(crate) mod edid;
pub(crate) mod pump;
pub(crate) mod scan;
pub(crate) mod tunnel;
pub(crate) mod uapi;
