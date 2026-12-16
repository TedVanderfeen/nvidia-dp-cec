// SPDX-License-Identifier: MIT

//! The holder protocol, both ends (design `docs/reports/serio-cec-design.md` §2.4; implemented in
//! §12 step 3): the holder (`holder.rs`) and the daemon's `HolderLink` (`holder_link.rs`) speak
//! it over one `SOCK_STREAM` connection per client on [`SOCKET_PATH`].
//!
//! It owns:
//! - **Framing:** `[len: u16 LE][kind: u8][port: u8][payload]`, `len` = 2 + payload length, at
//!   most [`MAX_LEN`] ([`Frame`]). Reads take whatever is there and parse complete frames; a
//!   partial frame stays buffered ([`InBuf`]).
//! - **The hello:** the first message on a connection, client → holder, `H` with
//!   `[major][minor][role]` ([`Role`]); the holder answers `H` with its `[major][minor]` and its
//!   8-byte build id (Decision 4). A different major closes the connection.
//! - **Every kind** of §2.4's table as one [`Msg`]; `H`, `W` and `Q` exist in both directions,
//!   so decoding takes the [`Dir`].
//! - **Protocol errors** ([`ProtoError`]): a `len` over [`MAX_LEN`] (or under 2), an unknown kind
//!   before the hello, or a malformed payload. The receiver logs it once and drops the
//!   connection. After the hello an unknown kind is skipped, so a newer minor can add kinds.
//! - **Bounded outbound buffers** (R2, [`OutBuf`]): every writer, both socket ends and each pty
//!   master, appends whole messages and writes only what the fd takes; the rest goes on
//!   `POLLOUT`. Nothing sleeps or retries in a loop. Caps [`SOCKET_CAP`] and [`PTY_CAP`]; what
//!   happens at a cap is the writer's (a socket peer is dropped, a pty drops the bytes).
//!
//! Only `std`; host-tested in `tests/host/test_holder_proto.rs` (§10.1: every kind, partial
//! reads at every byte boundary, oversize, unknown kinds, short payloads, hello role and major
//! mismatch, writers that take 0, 1 or k bytes, the cap).

// Step 1's scaffold: goes with the last `todo!()` (§12 step 3).
#![allow(unused_variables)]

use std::io::{self, Read, Write};

/// The holder's socket (directory 0700, socket 0600, root only).
pub(crate) const SOCKET_PATH: &str = "/run/nvidia-dp-cec/holder.sock";

/// Protocol version in the hello. A different major ends the connection; the daemon then exits 3
/// (§7.3).
pub(crate) const VERSION_MAJOR: u8 = 1;
pub(crate) const VERSION_MINOR: u8 = 0;

/// Largest `len`: kind, port and up to 254 payload bytes.
pub(crate) const MAX_LEN: usize = 256;

/// Outbound cap of a socket connection: a peer that doesn't read for that long is wedged.
pub(crate) const SOCKET_CAP: usize = 64 * 1024;
/// Outbound cap of a pty master: `serport` consumes everything while the port is active.
pub(crate) const PTY_CAP: usize = 4 * 1024;

/// The client's role in its hello.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// `D`: the daemon, one at a time; a second is refused.
    Daemon,
    /// `B`: the resume barrier (§3.5).
    Barrier,
    /// `S`: `nvidia-dp-cecd status`.
    Status,
}

/// Which way a message goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dir {
    /// Client (daemon, barrier, status) → holder.
    ToHolder,
    /// Holder → client.
    FromHolder,
}

/// A transmit's result on the wire (`T seq status`): the engine's OK, NACK or ERROR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TxStatus {
    Ok,
    Nack,
    Error,
}

/// Why the holder answered the barrier when it did: the rows of §3.5's table (the "holder isn't
/// running" row never reaches the wire).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BarrierOutcome {
    /// No port died since the last barrier.
    NoDeath,
    /// seat0 had no active session before the freeze.
    NoSeat,
    /// No other process had the old node open before the freeze.
    NoConsumer,
    /// seat0 not active when `W` arrived nor within 250 ms.
    SeatLate,
    /// Every port that had a consumer has its new node, opened by another process, plus 20 ms.
    Opened,
    /// A new node exists but nobody opened it within 300 ms.
    NotOpened,
    /// The hard cap, 1.5 s after `W`.
    Cap,
}

/// One frame as read: `kind`, `port` and the payload, borrowed from the [`InBuf`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Frame<'a> {
    pub(crate) kind: u8,
    pub(crate) port: u8,
    pub(crate) payload: &'a [u8],
}

/// Every message of §2.4. Per-port messages carry the daemon's handle in the frame's `port`;
/// the others send 0 there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Msg<'a> {
    /// `H`, client → holder, first on every connection.
    Hello { major: u8, minor: u8, role: Role },
    /// `H`, holder → client: the holder's version and build id.
    HelloReply { major: u8, minor: u8, build_id: [u8; 8] },
    /// `O`, D → H: open the port for this display key (`PCI/display-id`), creating it if new.
    Open { key: &'a str },
    /// `C`, D → H: the display is gone (the registry's unregister).
    Close,
    /// `R`, D → H: a frame received from the bus.
    Rx { frame: &'a [u8] },
    /// `T`, D → H: the result of transmit `seq`.
    TxResult { seq: u8, status: TxStatus },
    /// `P`, D → H: the physical address; `0xffff` is invalid.
    PhysAddr { pa: u16 },
    /// `U`, D → H: an RM call returned after the daemon read `D gen` (§3.3).
    Up { gen: u8 },
    /// `A`, H → D: the port is attached; for an existing one `E`, `M` and `N` follow.
    Attached { existing: bool },
    /// `F`, H → D: opening the port failed (R4).
    OpenFailed { errno: i32 },
    /// `E`, H → D: `SET_CONTROLLED`, the driver's `adap_enable`.
    Enable { on: bool },
    /// `M`, H → D: `SET_ACK_MASK`; the daemon adds the broadcast bit (F11).
    AckMask { mask: u16 },
    /// `X`, H → D: a transmit.
    Transmit { seq: u8, bcast: bool, frame: &'a [u8] },
    /// `K`, H → D: the holder failed transmit `seq`; don't send it.
    Cancel { seq: u8 },
    /// `D`, H → D: the port died; `gen` is its new generation (wrapping).
    Died { gen: u8 },
    /// `N`, H → D: the port's current `/dev/cecN`.
    Node { path: &'a str },
    /// `W`, B → H: answer when ready (§3.5).
    Wait,
    /// `W`, H → B: the barrier's answer.
    WaitDone { outcome: BarrierOutcome, waited_ms: u16 },
    /// `Q`, S → H: status query.
    Query,
    /// `Q`, H → S: one line per port: key, pts, node, state, consumer opens.
    Status { text: &'a str },
}

/// Why a frame or message was refused; the receiver logs it once and drops the connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProtoError {
    /// `len` under 2 or over [`MAX_LEN`].
    BadLen(u16),
    /// A kind this direction doesn't have.
    UnknownKind(u8),
    /// A known kind whose payload has the wrong length or content.
    BadPayload(u8),
}

/// An [`OutBuf`] would pass its cap; nothing was appended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Full;

impl Msg<'_> {
    /// Appends this message, framed for `port`, to `out` whole, or nothing when that would pass
    /// the cap.
    pub(crate) fn encode(&self, port: u8, out: &mut OutBuf) -> Result<(), Full> {
        todo!("design §12 step 3")
    }
}

/// The message in `frame`, read in direction `dir`.
pub(crate) fn decode(frame: Frame<'_>, dir: Dir) -> Result<Msg<'_>, ProtoError> {
    todo!("design §12 step 3")
}

/// The received bytes of one connection, cut into frames.
pub(crate) struct InBuf {}

impl InBuf {
    pub(crate) fn new() -> Self {
        todo!("design §12 step 3")
    }

    /// Reads what the non-blocking `r` has; `Ok(false)` at EOF.
    pub(crate) fn fill(&mut self, r: &mut impl Read) -> io::Result<bool> {
        todo!("design §12 step 3")
    }

    /// The next complete frame; None while only a partial frame (or nothing) is buffered.
    pub(crate) fn next_frame(&mut self) -> Result<Option<Frame<'_>>, ProtoError> {
        todo!("design §12 step 3")
    }
}

/// Bytes waiting for their fd, bounded by a cap.
pub(crate) struct OutBuf {}

impl OutBuf {
    pub(crate) fn new(cap: usize) -> Self {
        todo!("design §12 step 3")
    }

    /// Appends `bytes` whole, or nothing when that would pass the cap.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<(), Full> {
        todo!("design §12 step 3")
    }

    /// Writes what the non-blocking `w` takes; the rest waits for the next `POLLOUT`.
    pub(crate) fn flush(&mut self, w: &mut impl Write) -> io::Result<()> {
        todo!("design §12 step 3")
    }

    /// Nothing waits: no `POLLOUT` needed.
    pub(crate) fn is_empty(&self) -> bool {
        todo!("design §12 step 3")
    }
}
