// SPDX-License-Identifier: GPL-2.0-or-later
//! Host unit tests of the daemon's files, included with `#[path]` at the
//! module paths the daemon has: the engine, `pump.rs`, `scan.rs`, `attach.rs`,
//! AUX, tunnelling, EDID and `rm/`, `discover.rs`, `registry.rs`, `drm.rs`,
//! `version.rs` and `cmd.rs`, plus the pure parts of `sys.rs`, `nvctl.rs` and
//! `host.rs` (the rest of those three is compiled but not run:
//! `allow(dead_code)`),
//! and of the holder's files (design `docs/reports/serio-cec-design.md` §10.1):
//! `holder_proto.rs`, `pulse8.rs`, `holder.rs`'s state core and
//! `holder_link.rs` (over a socket pair; its connect is compiled but not run).
//! `build.rs` sets the build id that `holder.rs` reads.
//! The fakes of the daemon's interfaces (design §3.1): `fake` (DPCD, `Host`),
//! `fake_rm` (`RmClient`), `fake_port` (`CecPort`), `fake_registrar`
//! (`Registrar`).

#![cfg_attr(not(test), allow(dead_code))]

#[path = "../../daemon/src/attach.rs"]
mod attach;
#[path = "../../daemon/src/aux.rs"]
mod aux;
#[path = "../../daemon/src/dpcd.rs"]
mod dpcd;
#[path = "../../daemon/src/edid.rs"]
mod edid;
#[path = "../../daemon/src/engine.rs"]
mod engine;
#[path = "../../daemon/src/pump.rs"]
mod pump;
#[path = "../../daemon/src/rm/mod.rs"]
mod rm;
#[path = "../../daemon/src/scan.rs"]
mod scan;
#[path = "../../daemon/src/tunnel.rs"]
mod tunnel;

#[path = "../../daemon/src/discover.rs"]
mod discover;
// `SYSFS_DRM` is the daemon's; the tests pass their own root.
#[allow(dead_code)]
#[path = "../../daemon/src/drm.rs"]
mod drm;
#[path = "../../daemon/src/registry.rs"]
mod registry;

#[allow(dead_code)]
#[path = "../../daemon/src/host.rs"]
mod host;
#[allow(dead_code)]
#[path = "../../daemon/src/nvctl.rs"]
mod nvctl;
#[allow(dead_code)]
#[path = "../../daemon/src/sys.rs"]
mod sys;

#[path = "../../daemon/src/version.rs"]
mod version;

#[path = "../../daemon/src/cmd.rs"]
mod cmd;

#[allow(dead_code)]
#[path = "../../daemon/src/exit.rs"]
mod exit;

#[allow(dead_code)]
#[path = "../../daemon/src/holder.rs"]
mod holder;
#[allow(dead_code)]
#[path = "../../daemon/src/holder_link.rs"]
mod holder_link;
#[allow(dead_code)]
#[path = "../../daemon/src/holder_proto.rs"]
mod holder_proto;
#[allow(dead_code)]
#[path = "../../daemon/src/pulse8.rs"]
mod pulse8;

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
mod test_holder;
#[cfg(test)]
mod test_holder_link;
#[cfg(test)]
mod test_holder_proto;
#[cfg(test)]
mod test_nvctl;
#[cfg(test)]
mod test_pump;
#[cfg(test)]
mod test_pulse8;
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
mod test_version;
