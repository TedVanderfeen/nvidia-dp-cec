// SPDX-License-Identifier: MIT

//! The emulated Pulse-Eight dongle (design `docs/reports/serio-cec-design.md` §2.2, §2.3, §2.5,
//! §2.6; implemented in §12 step 3, ported from the prototype's `proto_serio.rs`): what the
//! in-tree `pulse8-cec` driver sees on the other end of its `serport` pty.
//!
//! It owns:
//! - **The driver's framing:** `0xff` … `0xfe` with `0xfd` escapes, both ways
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

use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use crate::holder_proto::TxStatus;
use crate::host::log;
use crate::shared::host::{Level, PhysAddr};
use crate::sys;

// The wire format, as facts of the Pulse-Eight protocol; reference: the in-tree driver,
// `drivers/media/cec/usb/pulse8/pulse8-cec.c` (Linux 7.3), its message codes at lines 55-103 and
// its framing bytes at 162-167.

/// Opens a message.
const BYTE_START: u8 = 0xff;
/// Closes a message.
const BYTE_END: u8 = 0xfe;
/// Precedes a byte of `0xfd` or more inside a message, which is then sent lowered by
/// [`ESC_SHIFT`].
const BYTE_ESC: u8 = 0xfd;
const ESC_SHIFT: u8 = 3;
/// The low six bits of a code are the message; the top bit marks a received frame's last byte.
const CODE_BITS: u8 = 0x3f;
const RX_LAST: u8 = 0x80;

/// The message codes this dongle reads or writes.
mod op {
    /// Received from the bus: a frame's first byte, then each further one.
    pub(super) const RX_FIRST: u8 = 0x05;
    pub(super) const RX_NEXT: u8 = 0x06;
    /// The answer to every command without a value of its own: `[ACCEPTED, command]`.
    pub(super) const ACCEPTED: u8 = 0x08;
    /// `[hi, lo]`: the logical addresses to acknowledge.
    pub(super) const ACK_MASK: u8 = 0x0a;
    /// A transmit: one byte per command, the last one with [`TX_LAST`].
    pub(super) const TX_BYTE: u8 = 0x0b;
    pub(super) const TX_LAST: u8 = 0x0c;
    /// The first command of a transmit: its signal free time.
    pub(super) const TX_IDLE: u8 = 0x0d;
    /// The second: 1 for a broadcast.
    pub(super) const TX_BCAST: u8 = 0x0e;
    /// A transmit's outcome, sent unasked: acknowledged, line error, not acknowledged.
    pub(super) const TX_OK: u8 = 0x10;
    pub(super) const TX_LINE: u8 = 0x11;
    pub(super) const TX_NACK: u8 = 0x12;
    /// Set-up queries, each answered with its own code and the value.
    pub(super) const VERSION: u8 = 0x15;
    pub(super) const BUILT: u8 = 0x17;
    pub(super) const AUTONOMOUS: u8 = 0x19;
    pub(super) const LA_MASK: u8 = 0x1d;
    pub(super) const PHYS_ADDR: u8 = 0x1f;
    pub(super) const DEVICE_TYPE: u8 = 0x21;
    pub(super) const CEC_VERSION: u8 = 0x23;
    pub(super) const OSD_NAME: u8 = 0x25;
    pub(super) const AUTO_POWER_ON: u8 = 0x2a;
    /// `[on]`: the driver's `adap_enable`.
    pub(super) const CONTROLLED: u8 = 0x18;
}

/// Firmware 12: 10 or later, so the driver asks for auto power-on and neither reads nor sets
/// the CEC version.
const FIRMWARE: u16 = 12;
/// 2026-06-01 00:00 UTC, the driver's "Firmware build date" line.
const BUILT: u32 = 1_780_272_000;
/// A playback device (`CEC_OP_PRIM_DEVTYPE_PLAYBACK`).
const PLAYBACK: u8 = 4;
/// CEC 1.4 (`CEC_OP_CEC_VERSION_1_4`), for a driver that asks (firmware before 10).
const CEC_1_4: u8 = 5;
/// The OSD name the driver reads at set-up, NUL-terminated.
const OSD_NAME: &[u8] = b"nvidia-dp-cec\0";

/// What the driver keeps of one incoming message: longer ones restart from their first byte.
const MSG_MAX: usize = 256;
/// `CEC_MAX_MSG_SIZE`: the driver transmits at most this many bytes.
const CEC_MAX_FRAME: usize = 16;

/// One message for the driver: `BYTE_START`, `code` and `args` with `BYTE_ESC` escapes, `BYTE_END`.
fn push_msg(out: &mut Vec<u8>, code: u8, args: &[u8]) {
    out.push(BYTE_START);
    for &b in std::iter::once(&code).chain(args) {
        if b >= BYTE_ESC {
            out.extend_from_slice(&[BYTE_ESC, b - ESC_SHIFT]);
        } else {
            out.push(b);
        }
    }
    out.push(BYTE_END);
}

/// The driver's commands, unescaped, from the bytes of the pty master.
pub(crate) struct Parser {
    buf: [u8; MSG_MAX],
    len: usize,
    started: bool,
    escape: bool,
}

impl Parser {
    pub(crate) fn new() -> Self {
        Parser { buf: [0; MSG_MAX], len: 0, started: false, escape: false }
    }

    /// Feeds one byte; the complete command when `b` ends one. As `pulse8_interrupt()` reads:
    /// bytes before a start byte are ignored, a start byte restarts the command, and an empty
    /// command is none.
    pub(crate) fn feed(&mut self, b: u8) -> Option<&[u8]> {
        if !self.started && b != BYTE_START {
            return None;
        }
        let b = if b == BYTE_ESC {
            self.escape = true;
            return None;
        } else if self.escape {
            self.escape = false;
            b.wrapping_add(ESC_SHIFT)
        } else if b == BYTE_END {
            self.started = false;
            let len = std::mem::take(&mut self.len);
            return (len > 0).then_some(&self.buf[..len]);
        } else if b == BYTE_START {
            self.started = true;
            self.len = 0;
            return None;
        } else {
            b
        };
        if self.len == MSG_MAX {
            self.len = 0;
        }
        self.buf[self.len] = b;
        self.len += 1;
        None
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
pub(crate) struct Firmware {
    controlled: bool,
    ack_mask: u16,
    /// The transmit being collected, from `TRANSMIT_IDLETIME` to `TRANSMIT_EOM`.
    tx: [u8; CEC_MAX_FRAME],
    tx_len: usize,
    /// `TRANSMIT_ACK_POLARITY` of the transmit being collected: a broadcast.
    tx_bcast: bool,
    /// The last sequence number given out.
    seq: u8,
    /// The transmit waiting for its result: its sequence number, broadcast or not.
    in_flight: Option<(u8, bool)>,
}

impl Firmware {
    /// The state at power-on.
    pub(crate) fn new() -> Self {
        Firmware {
            controlled: false,
            ack_mask: 0,
            tx: [0; CEC_MAX_FRAME],
            tx_len: 0,
            tx_bcast: false,
            seq: 0,
            in_flight: None,
        }
    }

    /// Back to the power-on state after a port death, keeping the sequence counter so that a
    /// late result for the old transmit can't match a new one.
    pub(crate) fn reset(&mut self) {
        *self = Firmware { seq: self.seq, ..Firmware::new() };
    }

    /// Answers one command from [`Parser::feed`]: appends the framed answer to `reply` and
    /// returns what the holder must pass on. Every command is answered: the `GET_*` of the
    /// set-up from the power-on state (firmware 12, autonomous mode off, playback device, no
    /// logical address, PA f.f.f.f), every other with `COMMAND_ACCEPTED`. A `TRANSMIT_EOM`
    /// while a transmit is in flight replaces it, whose result is then late.
    pub(crate) fn command(&mut self, cmd: &[u8], reply: &mut Vec<u8>) -> Option<Event<'_>> {
        let (&code, args) = cmd.split_first()?;
        let arg = |i: usize| args.get(i).copied().unwrap_or(0);
        let mut event = None;
        match code & CODE_BITS {
            op::VERSION => {
                let [hi, lo] = FIRMWARE.to_be_bytes();
                push_msg(reply, code, &[hi, lo]);
            }
            op::BUILT => {
                let [a, b, c, d] = BUILT.to_be_bytes();
                push_msg(reply, code, &[a, b, c, d]);
            }
            // Not autonomous: the driver applies no persistent configuration (§3.4).
            op::AUTONOMOUS | op::AUTO_POWER_ON => push_msg(reply, code, &[0]),
            op::DEVICE_TYPE => push_msg(reply, code, &[PLAYBACK]),
            op::LA_MASK => push_msg(reply, code, &[0, 0]),
            op::PHYS_ADDR => push_msg(reply, code, &[0xff, 0xff]),
            op::CEC_VERSION => push_msg(reply, code, &[CEC_1_4]),
            op::OSD_NAME => {
                push_msg(reply, code, OSD_NAME);
                event = Some(Event::SetupDone);
            }
            c => {
                push_msg(reply, op::ACCEPTED, &[code]);
                event = self.accepted(c, arg(0), arg(1));
            }
        }
        event
    }

    /// What an accepted command changes; `a`, `b` its first two argument bytes.
    fn accepted(&mut self, code: u8, a: u8, b: u8) -> Option<Event<'_>> {
        match code {
            op::CONTROLLED => {
                self.controlled = a != 0;
                Some(Event::Enable(self.controlled))
            }
            op::ACK_MASK => {
                self.ack_mask = u16::from_be_bytes([a, b]);
                Some(Event::AckMask(self.ack_mask))
            }
            // The first command of every transmit.
            op::TX_IDLE => {
                self.tx_len = 0;
                None
            }
            op::TX_BCAST => {
                self.tx_bcast = a != 0;
                None
            }
            op::TX_BYTE | op::TX_LAST => {
                if self.tx_len < CEC_MAX_FRAME {
                    self.tx[self.tx_len] = a;
                    self.tx_len += 1;
                }
                if code != op::TX_LAST {
                    return None;
                }
                self.seq = self.seq.wrapping_add(1);
                self.in_flight = Some((self.seq, self.tx_bcast));
                Some(Event::Transmit { seq: self.seq, bcast: self.tx_bcast, frame: &self.tx[..self.tx_len] })
            }
            // PING, SET_AUTO_ENABLED, SET_DEVICE_TYPE, SET_LOGICAL_ADDRESS_MASK,
            // SET_DEFAULT_LOGICAL_ADDRESS, SET_PHYSICAL_ADDRESS, SET_HDMI_VERSION, SET_OSD_NAME,
            // WRITE_EEPROM: the persistent configuration, which the driver never reads back.
            _ => None,
        }
    }

    /// The result of transmit `seq`, from the daemon or the holder's own bound: appends the
    /// framed `TRANSMIT_*` code to `out` and ends the transmit. False, with nothing appended,
    /// when `seq` isn't the transmit in flight (a late result). A broadcast NACK and every
    /// error are `TRANSMIT_FAILED_LINE`: the driver drops `TRANSMIT_FAILED_ACK` for a broadcast,
    /// and `CEC_TX_STATUS_ERROR` is what it makes of a line failure.
    pub(crate) fn tx_result(&mut self, seq: u8, status: TxStatus, out: &mut Vec<u8>) -> bool {
        let Some((_, bcast)) = self.in_flight.filter(|&(s, _)| s == seq) else {
            return false;
        };
        self.in_flight = None;
        let code = match status {
            TxStatus::Ok => op::TX_OK,
            TxStatus::Nack if !bcast => op::TX_NACK,
            TxStatus::Nack | TxStatus::Error => op::TX_LINE,
        };
        push_msg(out, code, &[]);
        true
    }

    /// The transmit waiting for its result.
    pub(crate) fn tx_in_flight(&self) -> Option<u8> {
        self.in_flight.map(|(seq, _)| seq)
    }

    /// The cached `SET_CONTROLLED`.
    pub(crate) fn controlled(&self) -> bool {
        self.controlled
    }

    /// The cached `SET_ACK_MASK`.
    pub(crate) fn ack_mask(&self) -> u16 {
        self.ack_mask
    }
}

/// Appends a frame received from the bus for the driver: `FRAME_START`, then `FRAME_DATA`,
/// `FRAME_EOM` on the last byte.
pub(crate) fn rx_frames(frame: &[u8], out: &mut Vec<u8>) {
    for (i, &b) in frame.iter().enumerate() {
        let mut code = if i == 0 { op::RX_FIRST } else { op::RX_NEXT };
        if i + 1 == frame.len() {
            code |= RX_LAST;
        }
        push_msg(out, code, &[b]);
    }
}

/// The pts tag (`id/id`, `id/extra`) of the serio port below `<sys_cec>/<name>`, where
/// `sys_cec` is `/sys/bus/cec/devices` (the tests pass their own root). None when `name` isn't
/// on a `serport` port.
pub(crate) fn node_serio_tag(sys_cec: &Path, name: &str) -> Option<(u8, u8)> {
    let dev = fs::canonicalize(sys_cec.join(name)).ok()?;
    let serio = dev.parent()?;
    if fs::read_to_string(serio.join("description")).ok()?.trim_end() != "Serial port" {
        return None;
    }
    let byte = |f: &str| {
        let v = fs::read_to_string(serio.join("id").join(f)).ok()?;
        u8::from_str_radix(v.trim_end(), 16).ok()
    };
    Some((byte("id")?, byte("extra")?))
}

/// The PA worker's queue: the request not yet started, and whether the worker should end.
struct PaQueue {
    next: Option<(Arc<File>, u16)>,
    stop: bool,
}

/// `CEC_ADAP_S_PHYS_ADDR` on a thread of its own. Dropping it ends the thread after the ioctl
/// in flight, without waiting: that ioctl may wait for answers from the dropping thread.
pub(crate) struct PaWorker {
    queue: Arc<(Mutex<PaQueue>, Condvar)>,
}

impl PaWorker {
    /// Starts the thread, all signals blocked; `tag` names the port in its log lines.
    pub(crate) fn new(tag: String) -> io::Result<Self> {
        let queue = Arc::new((Mutex::new(PaQueue { next: None, stop: false }), Condvar::new()));
        let q = Arc::clone(&queue);
        sys::spawn_signals_blocked(format!("pa {tag}"), move || {
            while let Some((node, pa)) = Self::next(&q) {
                let t = Instant::now();
                match sys::cec_set_phys_addr(&node, pa) {
                    Ok(()) => log(
                        Level::Info,
                        format_args!("{tag}: physical address {} ({} ms)", PhysAddr(pa), t.elapsed().as_millis()),
                    ),
                    Err(e) => log(Level::Warn, format_args!("{tag}: CEC_ADAP_S_PHYS_ADDR {}: {e}", PhysAddr(pa))),
                }
            }
        })?;
        Ok(PaWorker { queue })
    }

    /// The next request, waiting for one; None when the worker should end.
    fn next(q: &(Mutex<PaQueue>, Condvar)) -> Option<(Arc<File>, u16)> {
        let (m, cv) = q;
        let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if g.stop {
                return None;
            }
            if let Some(r) = g.next.take() {
                return Some(r);
            }
            g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn with_queue(&self, f: impl FnOnce(&mut PaQueue)) {
        let (m, cv) = &*self.queue;
        f(&mut m.lock().unwrap_or_else(|e| e.into_inner()));
        cv.notify_one();
    }

    /// Sets `pa` on the adapter behind `node`, the port's kept fd, replacing a request not yet
    /// started.
    pub(crate) fn set(&self, node: Arc<File>, pa: u16) {
        self.with_queue(|q| q.next = Some((node, pa)));
    }

    /// Drops the worker's reference to the kept fd at a port death: a pending request goes, and
    /// an ioctl in flight returns `ENODEV` on the old adapter and drops it then.
    pub(crate) fn forget(&self) {
        self.with_queue(|q| q.next = None);
    }
}

impl Drop for PaWorker {
    fn drop(&mut self) {
        self.with_queue(|q| {
            q.next = None;
            q.stop = true;
        });
    }
}
