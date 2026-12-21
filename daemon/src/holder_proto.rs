// SPDX-License-Identifier: GPL-2.0-or-later

//! The holder protocol, both ends (`docs/development.md`, "The holder protocol"): the holder
//! (`holder.rs`) and the daemon's `HolderLink` (`holder_link.rs`) speak it over one
//! `SOCK_STREAM` connection per client on [`SOCKET_PATH`].
//!
//! It owns:
//! - **Framing:** `[len: u16 LE][kind: u8][port: u8][payload]`, `len` = 2 + payload length, at
//!   most [`MAX_LEN`] ([`Frame`]). Reads take whatever is there and parse complete frames; a
//!   partial frame stays buffered ([`InBuf`]). The blocking clients (the daemon's hello,
//!   `resume-barrier`, `status`) read a frame with one deadline over every read
//!   ([`read_frame_until`]).
//! - **The hello:** the first message on a connection, client → holder, `H` with
//!   `[major][minor][role]` ([`Role`]); the holder answers `H` with its `[major][minor]` and its
//!   8-byte build id (Decision 4). A different major closes the connection.
//! - **Every kind** of §2.4's table as one [`Msg`]; `H`, `W` and `Q` exist in both directions,
//!   so decoding takes the [`Dir`].
//! - **Payloads:** integers little-endian like `len` (`P` pa, `M` mask, `F` errno as i32, `W`'s
//!   waited ms); flags 0 or 1; `T`'s status 0 OK, 1 ERROR, 2 NACK (the engine's values); `W`'s
//!   outcome the row index of [`BarrierOutcome`]; `R` and `X` frames 1–16 bytes; keys, paths and
//!   status text UTF-8, the first two non-empty. The holder answers `Q` with one `Q` per port,
//!   one line each, and an empty `Q` after the last. The hello's layout is the same in every
//!   major, so a mismatch is always seen as one; a newer minor may append bytes to it.
//! - **Protocol errors** ([`ProtoError`]): a `len` over [`MAX_LEN`] (or under 2), an unknown kind
//!   before the hello, or a malformed payload. The receiver logs it once and drops the
//!   connection. After the hello an unknown kind is skipped, so a newer minor can add kinds.
//! - **Bounded outbound buffers** (R2, [`OutBuf`]): every writer, both socket ends and each pty
//!   master, appends whole messages and writes only what the fd takes; the rest goes on
//!   `POLLOUT`. Nothing sleeps or retries in a loop. Caps [`SOCKET_CAP`] and [`PTY_CAP`]; what
//!   happens at a cap is the writer's (a socket peer is dropped, a pty drops the bytes).
//!
//! Only `std`; a message is framed on the stack and copied once into its [`OutBuf`].
//! Host-tested in `tests/host/test_holder_proto.rs` (§10.1: every kind, partial reads at every
//! byte boundary, oversize, unknown kinds, short payloads, hello role and major mismatch,
//! writers that take 0, 1 or k bytes, the cap).

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Instant;

/// The holder's socket (directory 0700, socket 0600, root only).
pub(crate) const SOCKET_PATH: &str = "/run/nvidia-dp-cec/holder.sock";

/// Protocol version in the hello. A different major ends the connection; the daemon then exits 3
/// (§7.3).
pub(crate) const VERSION_MAJOR: u8 = 1;
pub(crate) const VERSION_MINOR: u8 = 1;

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
    /// No consumer had configured the old adapter before the freeze.
    NoConsumer,
    /// seat0 not active when `W` arrived nor within 250 ms.
    SeatLate,
    /// Every port that had a consumer has its new adapter configured by a consumer.
    Configured,
    /// A new node exists but no consumer configured it within 300 ms.
    NotConfigured,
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
    /// `C`, D → H: the display is gone (the adapter table's unregister).
    Close,
    /// `R`, D → H: a frame received from the bus.
    Rx { frame: &'a [u8] },
    /// `T`, D → H: the result of transmit `seq`.
    TxResult { seq: u8, status: TxStatus },
    /// `P`, D → H: the physical address; `0xffff` is invalid.
    PhysAddr { pa: u16 },
    /// `U`, D → H: an RM call returned after the daemon read `D gen` (§3.3).
    Up { gen: u8 },
    /// `S`, D → H, since 1.1: the daemon has nothing to do on this system (the NVIDIA driver
    /// provides CEC on every GPU) and exits; the holder stops too. A 1.0 holder skips it.
    Stop,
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

/// The largest frame on the wire: `len` and [`MAX_LEN`] bytes.
const MAX_FRAME: usize = 2 + MAX_LEN;
/// A CEC frame's length on the bus (`CEC_MAX_MSG_SIZE`): `R` and `X` carry 1 to 16 bytes.
const CEC_MAX_FRAME: usize = 16;

/// What [`InBuf`] keeps: room for one read of [`READ_CHUNK`] after a partial frame.
const IN_CAP: usize = MAX_FRAME + READ_CHUNK;
/// One `read()` of [`InBuf::fill`].
const READ_CHUNK: usize = 4096;

const ROLE_DAEMON: u8 = b'D';
const ROLE_BARRIER: u8 = b'B';
const ROLE_STATUS: u8 = b'S';

impl Role {
    fn byte(self) -> u8 {
        match self {
            Role::Daemon => ROLE_DAEMON,
            Role::Barrier => ROLE_BARRIER,
            Role::Status => ROLE_STATUS,
        }
    }

    fn from_byte(b: u8) -> Option<Self> {
        match b {
            ROLE_DAEMON => Some(Role::Daemon),
            ROLE_BARRIER => Some(Role::Barrier),
            ROLE_STATUS => Some(Role::Status),
            _ => None,
        }
    }
}

impl TxStatus {
    /// The engine's `tunnel::TX_*` values: OK 0, ERROR 1, NACK 2.
    fn byte(self) -> u8 {
        match self {
            TxStatus::Ok => 0,
            TxStatus::Error => 1,
            TxStatus::Nack => 2,
        }
    }

    fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(TxStatus::Ok),
            1 => Some(TxStatus::Error),
            2 => Some(TxStatus::Nack),
            _ => None,
        }
    }
}

impl BarrierOutcome {
    const ALL: [BarrierOutcome; 7] = [
        BarrierOutcome::NoDeath,
        BarrierOutcome::NoSeat,
        BarrierOutcome::NoConsumer,
        BarrierOutcome::SeatLate,
        BarrierOutcome::Configured,
        BarrierOutcome::NotConfigured,
        BarrierOutcome::Cap,
    ];

    /// The row's index in §3.5's table order, as above.
    fn byte(self) -> u8 {
        self as u8
    }

    fn from_byte(b: u8) -> Option<Self> {
        Self::ALL.get(usize::from(b)).copied()
    }
}

/// A frame under construction on the stack, appended to an [`OutBuf`] whole.
struct FrameOut {
    buf: [u8; MAX_FRAME],
    len: usize,
}

impl FrameOut {
    fn new(kind: u8, port: u8) -> Self {
        let mut buf = [0; MAX_FRAME];
        buf[2] = kind;
        buf[3] = port;
        FrameOut { buf, len: 4 }
    }

    fn put(&mut self, bytes: &[u8]) -> &mut Self {
        debug_assert!(self.len + bytes.len() <= MAX_FRAME, "holder message over {MAX_LEN} bytes");
        let end = (self.len + bytes.len()).min(MAX_FRAME);
        self.buf[self.len..end].copy_from_slice(&bytes[..end - self.len]);
        self.len = end;
        self
    }

    fn push_to(&mut self, out: &mut OutBuf) -> Result<(), Full> {
        let len = (self.len - 2) as u16;
        self.buf[..2].copy_from_slice(&len.to_le_bytes());
        out.push(&self.buf[..self.len])
    }
}

impl Msg<'_> {
    /// The frame's kind byte.
    fn kind(&self) -> u8 {
        match self {
            Msg::Hello { .. } | Msg::HelloReply { .. } => b'H',
            Msg::Open { .. } => b'O',
            Msg::Close => b'C',
            Msg::Stop => b'S',
            Msg::Rx { .. } => b'R',
            Msg::TxResult { .. } => b'T',
            Msg::PhysAddr { .. } => b'P',
            Msg::Up { .. } => b'U',
            Msg::Attached { .. } => b'A',
            Msg::OpenFailed { .. } => b'F',
            Msg::Enable { .. } => b'E',
            Msg::AckMask { .. } => b'M',
            Msg::Transmit { .. } => b'X',
            Msg::Cancel { .. } => b'K',
            Msg::Died { .. } => b'D',
            Msg::Node { .. } => b'N',
            Msg::Wait | Msg::WaitDone { .. } => b'W',
            Msg::Query | Msg::Status { .. } => b'Q',
        }
    }

    /// Appends this message, framed for `port`, to `out` whole, or nothing when that would pass
    /// the cap. A payload over 254 bytes is the caller's bug (keys, paths and status lines are
    /// far shorter, frames at most 16 bytes).
    pub(crate) fn encode(&self, port: u8, out: &mut OutBuf) -> Result<(), Full> {
        let mut f = FrameOut::new(self.kind(), port);
        match *self {
            Msg::Hello { major, minor, role } => f.put(&[major, minor, role.byte()]),
            Msg::HelloReply { major, minor, build_id } => f.put(&[major, minor]).put(&build_id),
            Msg::Open { key } => f.put(key.as_bytes()),
            Msg::Node { path } => f.put(path.as_bytes()),
            Msg::Status { text } => f.put(text.as_bytes()),
            Msg::Close | Msg::Stop | Msg::Wait | Msg::Query => &mut f,
            Msg::Rx { frame } => f.put(frame),
            Msg::TxResult { seq, status } => f.put(&[seq, status.byte()]),
            Msg::PhysAddr { pa } => f.put(&pa.to_le_bytes()),
            Msg::AckMask { mask } => f.put(&mask.to_le_bytes()),
            Msg::Up { gen } | Msg::Died { gen } => f.put(&[gen]),
            Msg::Cancel { seq } => f.put(&[seq]),
            Msg::Attached { existing } => f.put(&[u8::from(existing)]),
            Msg::Enable { on } => f.put(&[u8::from(on)]),
            Msg::OpenFailed { errno } => f.put(&errno.to_le_bytes()),
            Msg::Transmit { seq, bcast, frame } => f.put(&[seq, u8::from(bcast)]).put(frame),
            Msg::WaitDone { outcome, waited_ms } => f.put(&[outcome.byte()]).put(&waited_ms.to_le_bytes()),
        };
        f.push_to(out)
    }
}

/// The message in `frame`, read in direction `dir`. A kind this direction doesn't have is
/// [`ProtoError::UnknownKind`] for the caller to skip after the hello or refuse before it.
pub(crate) fn decode(frame: Frame<'_>, dir: Dir) -> Result<Msg<'_>, ProtoError> {
    let kind = frame.kind;
    let p = frame.payload;
    let bad = ProtoError::BadPayload(kind);
    let fixed = |n: usize| if p.len() == n { Ok(p) } else { Err(bad) };
    let flag = |b: u8| match b {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(bad),
    };
    let text = |nonempty: bool| match std::str::from_utf8(p) {
        Ok(s) if !nonempty || !s.is_empty() => Ok(s),
        _ => Err(bad),
    };
    let cec_frame = |f: &[u8]| if (1..=CEC_MAX_FRAME).contains(&f.len()) { Ok(()) } else { Err(bad) };
    let le16 = |p: &[u8]| u16::from_le_bytes([p[0], p[1]]);
    let msg = match (dir, kind) {
        // The hello's leading bytes are the same in every major, so that a mismatch is seen as
        // one; a newer minor may append bytes.
        (Dir::ToHolder, b'H') if p.len() >= 3 => {
            Msg::Hello { major: p[0], minor: p[1], role: Role::from_byte(p[2]).ok_or(bad)? }
        }
        (Dir::FromHolder, b'H') if p.len() >= 10 => {
            let mut build_id = [0; 8];
            build_id.copy_from_slice(&p[2..10]);
            Msg::HelloReply { major: p[0], minor: p[1], build_id }
        }
        (_, b'H') => return Err(bad),
        (Dir::ToHolder, b'O') => Msg::Open { key: text(true)? },
        (Dir::ToHolder, b'C') => {
            fixed(0)?;
            Msg::Close
        }
        (Dir::ToHolder, b'R') => {
            cec_frame(p)?;
            Msg::Rx { frame: p }
        }
        (Dir::ToHolder, b'T') => {
            let p = fixed(2)?;
            Msg::TxResult { seq: p[0], status: TxStatus::from_byte(p[1]).ok_or(bad)? }
        }
        (Dir::ToHolder, b'P') => Msg::PhysAddr { pa: le16(fixed(2)?) },
        (Dir::ToHolder, b'U') => Msg::Up { gen: fixed(1)?[0] },
        (Dir::ToHolder, b'S') => {
            fixed(0)?;
            Msg::Stop
        }
        (Dir::ToHolder, b'W') => {
            fixed(0)?;
            Msg::Wait
        }
        (Dir::ToHolder, b'Q') => {
            fixed(0)?;
            Msg::Query
        }
        (Dir::FromHolder, b'A') => Msg::Attached { existing: flag(fixed(1)?[0])? },
        (Dir::FromHolder, b'F') => {
            let p = fixed(4)?;
            Msg::OpenFailed { errno: i32::from_le_bytes([p[0], p[1], p[2], p[3]]) }
        }
        (Dir::FromHolder, b'E') => Msg::Enable { on: flag(fixed(1)?[0])? },
        (Dir::FromHolder, b'M') => Msg::AckMask { mask: le16(fixed(2)?) },
        (Dir::FromHolder, b'X') if p.len() >= 2 => {
            cec_frame(&p[2..])?;
            Msg::Transmit { seq: p[0], bcast: flag(p[1])?, frame: &p[2..] }
        }
        (Dir::FromHolder, b'X') => return Err(bad),
        (Dir::FromHolder, b'K') => Msg::Cancel { seq: fixed(1)?[0] },
        (Dir::FromHolder, b'D') => Msg::Died { gen: fixed(1)?[0] },
        (Dir::FromHolder, b'N') => Msg::Node { path: text(true)? },
        (Dir::FromHolder, b'W') => {
            let p = fixed(3)?;
            Msg::WaitDone { outcome: BarrierOutcome::from_byte(p[0]).ok_or(bad)?, waited_ms: le16(&p[1..]) }
        }
        (Dir::FromHolder, b'Q') => Msg::Status { text: text(false)? },
        _ => return Err(ProtoError::UnknownKind(kind)),
    };
    Ok(msg)
}

/// The received bytes of one connection, cut into frames: at most one partial frame and one
/// read's worth, so its memory is fixed.
pub(crate) struct InBuf {
    buf: Box<[u8; IN_CAP]>,
    /// The next frame starts here.
    start: usize,
    /// Bytes received end here.
    end: usize,
}

impl InBuf {
    pub(crate) fn new() -> Self {
        InBuf { buf: Box::new([0; IN_CAP]), start: 0, end: 0 }
    }

    /// Reads what the non-blocking `r` has, one `read()`; `Ok(false)` at EOF. The caller takes
    /// every complete frame with [`InBuf::next_frame`] before the next call; a still-readable fd
    /// is read again on the next `poll()`.
    pub(crate) fn fill(&mut self, r: &mut impl Read) -> io::Result<bool> {
        if self.start > 0 {
            self.buf.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
        }
        loop {
            match r.read(&mut self.buf[self.end..]) {
                Ok(0) => return Ok(false),
                Ok(k) => {
                    self.end += k;
                    return Ok(true);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(true),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// The next complete frame; None while only a partial frame (or nothing) is buffered. A bad
    /// `len` is an error as soon as its two bytes are in.
    pub(crate) fn next_frame(&mut self) -> Result<Option<Frame<'_>>, ProtoError> {
        Ok(self.complete()?.map(|total| self.take(total)))
    }

    /// The size of the complete frame at the front, `len` included; None while there is none.
    fn complete(&self) -> Result<Option<usize>, ProtoError> {
        let have = &self.buf[self.start..self.end];
        if have.len() < 2 {
            return Ok(None);
        }
        let len = u16::from_le_bytes([have[0], have[1]]);
        if !(2..=MAX_LEN as u16).contains(&len) {
            return Err(ProtoError::BadLen(len));
        }
        let total = 2 + usize::from(len);
        Ok((have.len() >= total).then_some(total))
    }

    /// Takes the frame of `total` bytes at the front ([`InBuf::complete`]).
    fn take(&mut self, total: usize) -> Frame<'_> {
        let at = self.start;
        self.start += total;
        let f = &self.buf[at..at + total];
        Frame { kind: f[2], port: f[3], payload: &f[4..] }
    }
}

/// Why [`read_frame_until`] returned no frame.
#[derive(Debug)]
pub(crate) enum ReadError {
    /// The peer hung up.
    Eof,
    /// No complete frame by the deadline.
    TimedOut,
    Io(io::Error),
    Proto(ProtoError),
}

/// The next frame on the blocking `sock`, read into `inbuf`: every read ends at `deadline`
/// (`SO_RCVTIMEO` set to what is left before each), so a peer sending a byte at a time can't
/// stretch the wait.
pub(crate) fn read_frame_until<'a>(
    sock: &UnixStream,
    inbuf: &'a mut InBuf,
    deadline: Instant,
) -> Result<Frame<'a>, ReadError> {
    loop {
        if let Some(total) = inbuf.complete().map_err(ReadError::Proto)? {
            return Ok(inbuf.take(total));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ReadError::TimedOut);
        }
        sock.set_read_timeout(Some(left)).map_err(ReadError::Io)?;
        // The timeout's expiry reads as `Ok(true)` with nothing new: the deadline check ends it.
        if !inbuf.fill(&mut &*sock).map_err(ReadError::Io)? {
            return Err(ReadError::Eof);
        }
    }
}

/// Bytes waiting for their fd, bounded by a cap.
pub(crate) struct OutBuf {
    buf: Vec<u8>,
    cap: usize,
}

impl OutBuf {
    pub(crate) fn new(cap: usize) -> Self {
        OutBuf { buf: Vec::new(), cap }
    }

    /// Appends `bytes` whole, or nothing when that would pass the cap.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<(), Full> {
        if self.buf.len() + bytes.len() > self.cap {
            return Err(Full);
        }
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    /// Writes what the non-blocking `w` takes; the rest waits for the next `POLLOUT`.
    pub(crate) fn flush(&mut self, w: &mut impl Write) -> io::Result<()> {
        let mut done = 0;
        let res = loop {
            if done == self.buf.len() {
                break Ok(());
            }
            match w.write(&self.buf[done..]) {
                Ok(0) => break Err(io::ErrorKind::WriteZero.into()),
                Ok(k) => done += k,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => break Err(e),
            }
        };
        self.buf.drain(..done);
        res
    }

    /// Nothing waits: no `POLLOUT` needed.
    pub(crate) fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}
