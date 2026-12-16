// SPDX-License-Identifier: GPL-2.0-or-later

//! Exit codes of `nvidia-dp-cecd run` (design `docs/reports/serio-cec-design.md` §7.3); the unit
//! restarts on 1 and 4 (`RestartPreventExitStatus=2 3`). Only constants: the host tests include
//! this file, so `holder.rs` and `holder_link.rs` can use it in both crates.

/// Stopped by SIGTERM or SIGINT.
pub(crate) const STOPPED: u8 = 0;
/// Runtime failure: `poll()` error, `/dev/nvidiactl` `POLLERR`/`POLLHUP`, the holder hung up or
/// broke the protocol, an outbound buffer over its cap.
pub(crate) const FAILURE: u8 = 1;
/// Permanent, this system can't be served: not root or no `CAP_SYS_ADMIN`, bad command line,
/// unsupported NVIDIA driver, no NVIDIA GPU at all.
pub(crate) const PERMANENT: u8 = 2;
/// The holder's protocol major differs (§2.4).
pub(crate) const PROTOCOL: u8 = 3;
/// Transient, not ready yet: NVIDIA nodes still missing after the node wait, no GPU drives a
/// display yet, the holder's socket missing or refusing.
pub(crate) const TRANSIENT: u8 = 4;
