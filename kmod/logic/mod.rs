// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Pure logic only the kernel module uses, unit-tested on the host (`tests/host/`,
//! `make test-rust`). Logic the helper shares is in `shared/` ([`crate::shared`]).
//!
//! Uses only `core`: no `alloc`, nothing from the kernel crate, no clock.
//! - [`ctl`]: the helper backend's control-device protocol (the C module at
//!   commit 66794f5).
//! - [`discover`]: adapter names, physical addresses and unregistering for the
//!   in-kernel RM backend's display scan (`src/service.c`, `drm_dp_cec.c`).
//! - [`backend`]: the `backend` module parameter and the `nvidia_branches`
//!   modinfo string (D21).
//! - [`registry`]: display registration for both backends, over a
//!   `Registrar` (D24).

pub(crate) mod backend;
pub(crate) mod ctl;
pub(crate) mod discover;
// Temporary (design §9 step 2): the module's shells adopt the registry in steps 4a-4b; step 4b
// removes this `allow`.
#[allow(dead_code)]
pub(crate) mod registry;
