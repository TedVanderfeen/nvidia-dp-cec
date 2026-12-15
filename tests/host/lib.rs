// SPDX-License-Identifier: MIT
//! Host unit tests for `shared/` and `kmod/logic/`, included with `#[path]`
//! as the kernel module includes them (`kmod/nvidia_dp_cec.rs`). The tests are
//! ports of `tests/test_aux.c`, `tests/test_cec_tunnel.c` and
//! `tests/test_edid.c`, plus the pump's timing rules, against a fake DPCD.
//! The fakes of the shared interfaces (design §3.1): `fake` (DPCD, `Host`),
//! `fake_rm` (`RmClient`), `fake_port` (`CecPort`), `fake_registrar`
//! (`Registrar`).

#![cfg_attr(not(test), allow(dead_code))]

#[path = "../../shared/mod.rs"]
mod shared;

#[path = "../../kmod/logic/mod.rs"]
mod logic;

#[path = "../../helper/src/version.rs"]
mod version;

#[path = "../../helper/src/cmd.rs"]
mod cmd;

#[cfg(test)]
mod fake;
// Temporary (design §9 step 2): the step 3 tests (test_rm_gpu, test_engine,
// test_registry) use these fakes and remove the `allow`s, also the one on
// `fake::FakeHost`.
#[cfg(test)]
mod fake_port;
#[cfg(test)]
mod fake_registrar;
#[cfg(test)]
mod fake_rm;
#[cfg(test)]
mod test_attach;
#[cfg(test)]
mod test_aux;
#[cfg(test)]
mod test_cmd;
#[cfg(test)]
mod test_ctl;
#[cfg(test)]
mod test_discover;
#[cfg(test)]
mod test_edid;
#[cfg(test)]
mod test_engine;
#[cfg(test)]
mod test_gpu_access;
#[cfg(test)]
mod test_pump;
#[cfg(test)]
mod test_registry;
#[cfg(test)]
mod test_rm_gpu;
#[cfg(test)]
mod test_scan;
#[cfg(test)]
mod test_tunnel;
#[cfg(test)]
mod test_uapi;
#[cfg(test)]
mod test_version;
