// SPDX-License-Identifier: MIT

//! The emulated Pulse-Eight dongle (design `docs/reports/serio-cec-design.md` §2.2, §2.3, §2.5,
//! §2.6; implemented in §12 step 3, ported from the prototype's `proto_serio.rs`): what the
//! in-tree `pulse8-cec` driver sees on the other end of its `serport` pty.
//!
//! It owns:
//! - **The driver's framing:** `MSGSTART` … `MSGEND` with `MSGESC` escapes, both ways
//!   ([`Parser`] for commands, [`rx_frames`] for received bus frames).
//! - **The firmware** ([`Firmware`]): answers every command from its own state, firmware
//!   version 12, autonomous mode off (so the driver reads no persistent configuration and the
//!   adapter starts at f.f.f.f, §3.4); caches `SET_CONTROLLED` and `SET_ACK_MASK` for the replay
//!   after `A existing`; collects `TRANSMIT_IDLETIME`, `TRANSMIT_ACK_POLARITY` and one command
//!   per byte into one frame on `TRANSMIT_EOM`, with its sequence number.
//! - **Exactly one result per transmit** (§2.3): `pulse8_interrupt()` WARNs on a second, so a
//!   result for any `seq` but the one in flight is dropped. OK → `TRANSMIT_SUCCEEDED`, NACK →
//!   `TRANSMIT_FAILED_ACK`, but a broadcast NACK and every error → `TRANSMIT_FAILED_LINE`
//!   (the driver drops `FAILED_ACK` for broadcasts).
//! - **Matching a new `/dev/cecN` to its port** through sysfs ([`node_serio_tag`]): the `cecN`
//!   device's parent is the serio port whose `id/id` and `id/extra` carry the pts tag that the
//!   holder set with `SPIOCSTYPE`.
//! - **The PA worker** ([`PaWorker`]): `CEC_ADAP_S_PHYS_ADDR` blocks until the driver's
//!   commands are answered, so it runs on a thread of its own (all signals blocked), never on
//!   the thread that answers the pty; serialized, latest value wins; always on the port's kept
//!   fd, never by opening the path, and that fd is dropped at a port death (§2.5).
//!
//! Pure apart from [`PaWorker`] and [`node_serio_tag`]; host-tested in
//! `tests/host/test_pulse8.rs` against the command sequences of the prototype's Round 2/3 logs
//! (§10.1).

// Step 1's scaffold: goes with the last `todo!()` (§12 step 3).
#![allow(unused_variables)]

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Arc;

use crate::holder_proto::TxStatus;

/// The driver's commands, unescaped, from the bytes of the pty master.
pub(crate) struct Parser {}

impl Parser {
    pub(crate) fn new() -> Self {
        todo!("design §12 step 3")
    }

    /// Feeds one byte; the complete command when `b` ends one.
    pub(crate) fn feed(&mut self, b: u8) -> Option<&[u8]> {
        todo!("design §12 step 3")
    }
}

/// What a command means for the holder beyond its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event<'a> {
    /// `SET_CONTROLLED`, the driver's `adap_enable`: `E` to the daemon.
    Enable(bool),
    /// `SET_ACK_MASK`: `M` to the daemon.
    AckMask(u16),
    /// `TRANSMIT_EOM`: a complete frame, `X seq bcast frame` to the daemon.
    Transmit { seq: u8, bcast: bool, frame: &'a [u8] },
    /// `GET_OSD_NAME`, the driver's last set-up command, was answered: its `/dev/cecN` follows.
    SetupDone,
}

/// The dongle's state.
pub(crate) struct Firmware {}

impl Firmware {
    /// The state at power-on.
    pub(crate) fn new() -> Self {
        todo!("design §12 step 3")
    }

    /// Back to the power-on state after a port death, keeping the sequence counter so that a
    /// late result for the old transmit can't match a new one.
    pub(crate) fn reset(&mut self) {
        todo!("design §12 step 3")
    }

    /// Answers one command from [`Parser::feed`]: appends the framed answer to `reply` and
    /// returns what the holder must pass on.
    pub(crate) fn command(&mut self, cmd: &[u8], reply: &mut Vec<u8>) -> Option<Event<'_>> {
        todo!("design §12 step 3")
    }

    /// The result of transmit `seq`, from the daemon or the holder's own bound: appends the
    /// framed `TRANSMIT_*` code to `out` and ends the transmit. False, with nothing appended,
    /// when `seq` isn't the transmit in flight (a late result).
    pub(crate) fn tx_result(&mut self, seq: u8, status: TxStatus, out: &mut Vec<u8>) -> bool {
        todo!("design §12 step 3")
    }

    /// The transmit waiting for its result.
    pub(crate) fn tx_in_flight(&self) -> Option<u8> {
        todo!("design §12 step 3")
    }

    /// The cached `SET_CONTROLLED`.
    pub(crate) fn controlled(&self) -> bool {
        todo!("design §12 step 3")
    }

    /// The cached `SET_ACK_MASK`.
    pub(crate) fn ack_mask(&self) -> u16 {
        todo!("design §12 step 3")
    }
}

/// Appends a frame received from the bus for the driver: `FRAME_START`, then `FRAME_DATA`,
/// `FRAME_EOM` on the last byte.
pub(crate) fn rx_frames(frame: &[u8], out: &mut Vec<u8>) {
    todo!("design §12 step 3")
}

/// The pts tag (`id/id`, `id/extra`) of the serio port below `<sys_cec>/<name>`, where
/// `sys_cec` is `/sys/bus/cec/devices` (the tests pass their own root). None when `name` isn't
/// on a `serport` port.
pub(crate) fn node_serio_tag(sys_cec: &Path, name: &str) -> Option<(u8, u8)> {
    todo!("design §12 step 3")
}

/// `CEC_ADAP_S_PHYS_ADDR` on a thread of its own.
pub(crate) struct PaWorker {}

impl PaWorker {
    /// Starts the thread, all signals blocked; `tag` names the port in its log lines.
    pub(crate) fn new(tag: String) -> io::Result<Self> {
        todo!("design §12 step 3")
    }

    /// Sets `pa` on the adapter behind `node`, the port's kept fd, replacing a request not yet
    /// started.
    pub(crate) fn set(&self, node: Arc<File>, pa: u16) {
        todo!("design §12 step 3")
    }

    /// Drops the worker's reference to the kept fd at a port death: a pending request goes, and
    /// an ioctl in flight returns `ENODEV` on the old adapter and drops it then.
    pub(crate) fn forget(&self) {
        todo!("design §12 step 3")
    }
}
