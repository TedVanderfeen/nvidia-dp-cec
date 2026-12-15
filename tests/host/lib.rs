// SPDX-License-Identifier: MIT
//! Host unit tests for `shared/` and the helper's `discover.rs`, `registry.rs`,
//! `drm.rs`, `version.rs` and `cmd.rs`, included with `#[path]`, plus the
//! pure parts of `sys.rs` and `nvctl.rs` (the rest of those two, and `host.rs`
//! that `nvctl.rs` logs through, is compiled but not run: `allow(dead_code)`).
//! `build.rs` compiles `uapi_offsets.c` against the uapi header for
//! `test_uapi`.
//! The fakes of the shared interfaces (design §3.1): `fake` (DPCD, `Host`),
//! `fake_rm` (`RmClient`), `fake_port` (`CecPort`), `fake_registrar`
//! (`Registrar`).

#![cfg_attr(not(test), allow(dead_code))]

#[path = "../../shared/mod.rs"]
mod shared;

#[path = "../../helper/src/discover.rs"]
mod discover;
// `SYSFS_DRM` is the helper's; the tests pass their own root.
#[allow(dead_code)]
#[path = "../../helper/src/drm.rs"]
mod drm;
#[path = "../../helper/src/registry.rs"]
mod registry;

#[allow(dead_code)]
#[path = "../../helper/src/host.rs"]
mod host;
#[allow(dead_code)]
#[path = "../../helper/src/nvctl.rs"]
mod nvctl;
#[allow(dead_code)]
#[path = "../../helper/src/sys.rs"]
mod sys;

#[path = "../../helper/src/version.rs"]
mod version;

#[path = "../../helper/src/cmd.rs"]
mod cmd;

#[cfg(test)]
mod fake;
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
mod test_discover;
#[cfg(test)]
mod test_dpcd;
#[cfg(test)]
mod test_drm;
#[cfg(test)]
mod test_edid;
#[cfg(test)]
mod test_engine;
#[cfg(test)]
mod test_nvctl;
#[cfg(test)]
mod test_pump;
#[cfg(test)]
mod test_registry;
#[cfg(test)]
mod test_rm_gpu;
#[cfg(test)]
mod test_scan;
#[cfg(test)]
mod test_sys;
#[cfg(test)]
mod test_tunnel;
#[cfg(test)]
mod test_uapi;
#[cfg(test)]
mod test_version;
