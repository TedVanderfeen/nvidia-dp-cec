// SPDX-License-Identifier: MIT
//! Host unit tests for `shared/` and the helper's `discover.rs`, `registry.rs`,
//! `version.rs` and `cmd.rs`, included with `#[path]`.
//! The fakes of the shared interfaces (design §3.1): `fake` (DPCD, `Host`),
//! `fake_rm` (`RmClient`), `fake_port` (`CecPort`), `fake_registrar`
//! (`Registrar`).

#![cfg_attr(not(test), allow(dead_code))]

#[path = "../../shared/mod.rs"]
mod shared;

#[path = "../../helper/src/discover.rs"]
mod discover;
#[path = "../../helper/src/registry.rs"]
mod registry;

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
mod test_edid;
#[cfg(test)]
mod test_engine;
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
