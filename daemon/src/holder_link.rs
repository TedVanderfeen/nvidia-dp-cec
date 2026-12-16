// SPDX-License-Identifier: MIT

//! The daemon's end of the holder protocol (design `docs/reports/serio-cec-design.md` §2.4,
//! §3.3, §4; implemented in §12 step 5): [`HolderLink`] replaces `ctl_dev.rs`'s `CtlDevice`, and
//! `HolderRegistrar`, the registry's `Registrar` over it, replaces `CtlRegistrar`.
//!
//! It owns:
//! - **The hello** as role `D`: a holder with another protocol major is
//!   [`ConnectError::Mismatch`], which `run` turns into exit 3 with a log line naming
//!   `nvidia-dp-cec-holder.service`; a missing or refusing socket is exit 4; a hang-up or
//!   protocol error is exit 1 (§7.3). The codes themselves are the caller's, so that this file
//!   stays includable by the host tests.
//! - **Handles** (R5): chosen per connection, skipping 0 and handles in use; refused when all
//!   255 are in use.
//! - **The outbound buffer** (R2): bounded, flushed on `POLLOUT`; over its cap the link is
//!   broken and the daemon exits 1.
//! - **Reading every pending holder message before acting on a transmit** (R7), so that a `K`
//!   cancels it, and the `D gen` → `U gen` answer after the next RM call that returned (§3.3).

// Step 1's scaffold: goes with the last `todo!()` (§12 step 5).
#![allow(unused_variables)]

use std::io;
use std::os::fd::RawFd;
use std::path::Path;

use crate::holder_proto::{Msg, ProtoError};

/// Why [`HolderLink::connect`] failed.
#[derive(Debug)]
pub(crate) enum ConnectError {
    /// The socket is missing or refuses the connection: exit 4.
    Unavailable(io::Error),
    /// The holder speaks protocol `major.minor`, another major than ours: exit 3.
    Mismatch { major: u8, minor: u8 },
    /// The holder hung up or broke the protocol during the hello: exit 1.
    Protocol,
}

/// The daemon's connection to the holder.
pub(crate) struct HolderLink {}

impl HolderLink {
    /// Connects to the holder at `path` as role `D` and exchanges hellos.
    pub(crate) fn connect(path: &Path) -> Result<Self, ConnectError> {
        todo!("design §12 step 5")
    }

    /// The socket, for `poll()`.
    pub(crate) fn fd(&self) -> RawFd {
        todo!("design §12 step 5")
    }

    /// Output waits: poll for `POLLOUT` too.
    pub(crate) fn wants_write(&self) -> bool {
        todo!("design §12 step 5")
    }

    /// Writes what the socket takes of the waiting output.
    pub(crate) fn flush(&mut self) -> io::Result<()> {
        todo!("design §12 step 5")
    }

    /// The output passed its cap (a holder that doesn't read): the daemon exits 1.
    pub(crate) fn broken(&self) -> bool {
        todo!("design §12 step 5")
    }

    /// Sends `O key` on a free handle and returns it; None when all 255 are in use (R5).
    pub(crate) fn open(&mut self, key: &str) -> Option<u8> {
        todo!("design §12 step 5")
    }

    /// Sends `C` for `handle` and frees it.
    pub(crate) fn close(&mut self, handle: u8) {
        todo!("design §12 step 5")
    }

    /// Queues `msg` for the port behind `handle`.
    pub(crate) fn send(&mut self, handle: u8, msg: &Msg<'_>) {
        todo!("design §12 step 5")
    }

    /// Reads what the holder sent; `Ok(false)` when it hung up.
    pub(crate) fn read(&mut self) -> io::Result<bool> {
        todo!("design §12 step 5")
    }

    /// The next complete message read, with its handle.
    pub(crate) fn next_message(&mut self) -> Result<Option<(u8, Msg<'_>)>, ProtoError> {
        todo!("design §12 step 5")
    }
}
