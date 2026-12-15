// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Pure logic only the kernel module uses, unit-tested on the host (`tests/host/`,
//! `make test-rust`). Logic the helper shares is in `shared/` ([`crate::shared`]).
//!
//! Uses only `core`: no `alloc`, nothing from the kernel crate, no clock.
//! - [`ctl`]: the helper backend's control-device protocol (the C module at
//!   commit 66794f5).
//! - [`discover`]: adapter names, physical addresses and unregistering for the
//!   display registration (`src/service.c`, `drm_dp_cec.c`).
//! - [`gpu_access`]: the `gpu_access` module parameter and the `nvidia_branches`
//!   modinfo string (D21).
//! - [`registry`]: display registration for both GPU access paths, over a
//!   `Registrar` (D24).

pub(crate) mod ctl;
pub(crate) mod discover;
pub(crate) mod gpu_access;
pub(crate) mod registry;
