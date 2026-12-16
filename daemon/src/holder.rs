// SPDX-License-Identifier: MIT

//! The port holder, `nvidia-dp-cecd hold`, and its two one-shot clients, `resume-barrier` and
//! `status` (design `docs/reports/serio-cec-design.md` §2.2–2.5, §3, §4; implemented in §12
//! step 4, ported from the prototype's `proto_holder.rs` with R2–R9 of §5).
//!
//! The holder makes no RM call and opens nothing of NVIDIA's. It owns:
//! - **Ports** (§2.2): per display key, the pty master and the `serport` slave, a reader thread
//!   (all signals blocked) in the `read()` that keeps the serio port and its `/dev/cecN`
//!   registered, a `pulse8::PaWorker`, the emulator state (`pulse8::Firmware`), and the kept
//!   `/dev/cecN` fd with its lifecycle (§2.5: one open per adapter, closed with its watch at a
//!   death and on drop).
//! - **The main thread** (§2.2): one `poll()` over the listening socket, the connections, every
//!   pty master, the readers' wake socket and one inotify fd; it answers `pulse8-cec` from
//!   cached state and never blocks (R2).
//! - **Discovery without polling** (§2.5, R6, R8): inotify on `/dev` (new `cecN`),
//!   `/run/systemd/seats` (seat0) and each port's node (consumer opens, ACL changes).
//! - **Transmits** (§2.3): the 1.5 s bound with `K seq`, the hold while a daemon is expected
//!   (Decision 5), `K` before `D` at a death (R7).
//! - **The gates after a port death** (§3.2, §3.3): the seat gate, and the daemon gate with
//!   `D gen` / `U gen` (only `U` with the port's current generation opens it); each capped at
//!   10 s and cancelled by a close (R9).
//! - **Clients** (§2.4): one daemon at a time, handles from the daemon, `F errno` when a port
//!   can't be created (R4), orphans closed 10 s after a daemon connects; the barrier's answer
//!   (§3.5) and the status text.
//!
//! A pure state core (clock, inotify events, reader deaths and messages fed in) with the I/O
//! shell around it, host-tested in `tests/host/test_holder.rs` (§10.1).

// Step 1's scaffold: goes with the last `todo!()` (§12 step 4).
#![allow(unused_variables)]

use std::path::Path;

/// `nvidia-dp-cecd hold`: serves the holder socket at `path` until SIGTERM or SIGINT; returns
/// the exit code.
pub(crate) fn main(path: &Path) -> u8 {
    todo!("design §12 step 4")
}

/// `nvidia-dp-cecd resume-barrier` (§3.5): connects to the holder as role `B`, sends `W` and
/// returns when the holder answers, after 2 s, or at once when no holder accepts the connection.
/// Always 0: the drop-in's `-` prefix aside, a barrier never fails a sleep service.
pub(crate) fn barrier() -> u8 {
    todo!("design §12 step 4")
}

/// `nvidia-dp-cecd status`: connects as role `S`, sends `Q` and prints the holder's answer, one
/// line per port. 0, or 4 when no holder answers (§7.3).
pub(crate) fn status() -> u8 {
    todo!("design §12 step 4")
}
