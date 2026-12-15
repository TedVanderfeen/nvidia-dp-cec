// SPDX-License-Identifier: MIT
//! Host unit tests for `shared/` and `kmod/logic/`, included with `#[path]`
//! as the kernel module includes them (`kmod/nvidia_dp_cec.rs`). The tests are
//! ports of `tests/test_aux.c`, `tests/test_cec_tunnel.c` and
//! `tests/test_edid.c`, plus the pump's timing rules, against a fake DPCD.
//! The fakes of the shared interfaces (design §3.1): `fake` (DPCD, `Host`),
//! `fake_rm` (`RmClient`), `fake_port` (`CecPort`), `fake_registrar`
//! (`Registrar`).

#![cfg_attr(not(test), allow(dead_code))]

// Temporary (design §9 step 2): until step 3a moves the RM display logic into shared/rm, parts
// of `shared::rm` are used only by kmod/rm, whose W=1 build is their dead-code gate (§3.1).
// Step 3a removes this `allow`.
#[allow(dead_code)]
#[path = "../../shared/mod.rs"]
mod shared;

#[path = "../../kmod/logic/mod.rs"]
mod logic;

#[cfg(test)]
mod fake;
// Temporary (design §9 step 2): the step 3 tests (test_rm_gpu, test_engine,
// test_registry) use these fakes and remove the `allow`s, also the one on
// `fake::FakeHost`.
#[cfg(test)]
#[allow(dead_code)]
mod fake_port;
#[cfg(test)]
mod fake_registrar;
#[cfg(test)]
#[allow(dead_code)]
mod fake_rm;
#[cfg(test)]
mod test_attach;
#[cfg(test)]
mod test_aux;
#[cfg(test)]
mod test_backend;
#[cfg(test)]
mod test_ctl;
#[cfg(test)]
mod test_discover;
#[cfg(test)]
mod test_edid;
#[cfg(test)]
mod test_pump;
#[cfg(test)]
mod test_registry;
#[cfg(test)]
mod test_scan;
#[cfg(test)]
mod test_tunnel;
#[cfg(test)]
mod test_uapi;
