// SPDX-License-Identifier: MIT
//! Host unit tests for `shared/` and `kmod/logic/`, included with `#[path]`
//! as the kernel module includes them (`kmod/nvidia_dp_cec.rs`). The tests are
//! ports of `tests/test_aux.c`, `tests/test_cec_tunnel.c` and
//! `tests/test_edid.c`, plus the pump's timing rules, against a fake DPCD.

#![cfg_attr(not(test), allow(dead_code))]

#[path = "../../shared/mod.rs"]
mod shared;

#[path = "../../kmod/logic/mod.rs"]
mod logic;

#[cfg(test)]
mod fake;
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
mod test_scan;
#[cfg(test)]
mod test_tunnel;
#[cfg(test)]
mod test_uapi;
