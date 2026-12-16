// SPDX-License-Identifier: MIT

//! The daemon's end of the holder protocol (design `docs/reports/serio-cec-design.md` §2.4,
//! §3.3, §4): [`HolderLink`], the connection, and [`HolderRegistrar`], the display registry's
//! `Registrar` over it, whose adapters are the holder's ports.
//!
//! It owns:
//! - **The hello** as role `D` ([`HolderLink::connect`]): a socket that is missing or refuses the
//!   connection, or a holder that doesn't answer within [`HELLO_TIMEOUT`], is exit 4; a holder
//!   with another protocol major is exit 3, which the log line ties to
//!   `nvidia-dp-cec-holder.service`; a hang-up or protocol error is exit 1 (§7.3,
//!   [`ConnectError::exit_code`]).
//! - **Handles** (R5): chosen per connection after the last one handed out, skipping 0 and
//!   handles in use; refused when all 255 are in use. Rotating keeps a late message for a closed
//!   port from reaching a new one for as long as possible.
//! - **The outbound buffer** (R2): bounded ([`SOCKET_CAP`]), written as far as the
//!   socket takes it and flushed on `POLLOUT`; over its cap the link has failed
//!   ([`HolderLink::failure`]) and the daemon exits 1. Never a message half.
//! - **The inbound queue:** every message read is decoded into an owned [`Event`], so that the
//!   daemon can look ahead for a `K` before it acts on a transmit and between writing its TX
//!   buffer and the `SEND` write ([`HolderLink::cancelled`], R7).
//! - **The daemon gate's answer** (§3.3): for a `D gen` read, `U gen` goes out once an RM call
//!   that started after it has returned ([`HolderLink::await_rm`], [`HolderLink::answer_rm`]); a
//!   newer `D` for the same port replaces the older one, so there is one `U` per generation the
//!   holder still waits for.
//!
//! Host-tested in `tests/host/test_holder_link.rs` over a socket pair.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::discover::{self, Connector, Lookup, NAME_LEN};
use crate::drm;
use crate::exit;
use crate::holder_proto::{
    decode, Dir, InBuf, Msg, OutBuf, ProtoError, Role, TxStatus, SOCKET_CAP, VERSION_MAJOR, VERSION_MINOR,
};
use crate::host::log;
use crate::registry::Registrar;
use crate::shared::engine::{AdapterId, AdapterIo, DisplayFacts, MAX_ADAPTERS};
use crate::shared::host::{Level, PciAddr};
use crate::shared::tunnel::{TX_NACK, TX_OK};

/// How long the holder has to answer the hello.
pub(crate) const HELLO_TIMEOUT: Duration = Duration::from_secs(2);

/// `EMFILE`: every handle is in use (R5).
const EMFILE: i32 = 24;

/// Why [`HolderLink::connect`] failed.
#[derive(Debug)]
pub(crate) enum ConnectError {
    /// The socket is missing or refuses the connection.
    Unavailable(io::Error),
    /// The holder didn't answer the hello in time.
    NotAnswering,
    /// The holder speaks protocol `major.minor`, another major than ours.
    Mismatch { major: u8, minor: u8 },
    /// The holder hung up or broke the protocol during the hello.
    Protocol(io::Error),
}

impl ConnectError {
    /// `run`'s exit code (§7.3): 4 while the holder isn't there or doesn't answer, 3 for another
    /// protocol major, 1 for a hang-up or protocol error.
    pub(crate) fn exit_code(&self) -> u8 {
        match self {
            ConnectError::Unavailable(_) | ConnectError::NotAnswering => exit::TRANSIENT,
            ConnectError::Mismatch { .. } => exit::PROTOCOL,
            ConnectError::Protocol(_) => exit::FAILURE,
        }
    }
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectError::Unavailable(e) => write!(f, "{e} (is nvidia-dp-cec-holder.service running?)"),
            ConnectError::NotAnswering => {
                write!(f, "no answer to the hello within {} s", HELLO_TIMEOUT.as_secs())
            }
            ConnectError::Mismatch { major, minor } => write!(
                f,
                "it speaks protocol {major}.{minor}, this binary {VERSION_MAJOR}.{VERSION_MINOR}: \
                 restart nvidia-dp-cec-holder.service"
            ),
            ConnectError::Protocol(e) => write!(f, "hello: {e}"),
        }
    }
}

/// A CEC frame of a transmit, 1–16 bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CecFrame {
    buf: [u8; 16],
    len: u8,
}

impl CecFrame {
    fn new(frame: &[u8]) -> Self {
        let mut buf = [0; 16];
        let len = frame.len().min(16);
        buf[..len].copy_from_slice(&frame[..len]);
        CecFrame { buf, len: len as u8 }
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.buf[..usize::from(self.len)]
    }
}

/// A message from the holder for one port, owned (the daemon's half of [`Msg`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// `A`: attached; for an existing port `E`, `M` and `N` follow.
    Attached { existing: bool },
    /// `F`: opening the port failed (R4).
    OpenFailed { errno: i32 },
    /// `E`: `SET_CONTROLLED`.
    Enable { on: bool },
    /// `M`: `SET_ACK_MASK`, without the broadcast bit.
    AckMask { mask: u16 },
    /// `X`: a transmit. Whether it is a broadcast is the holder's business (a broadcast NACK
    /// becomes `TRANSMIT_FAILED_LINE` there).
    Transmit { seq: u8, frame: CecFrame },
    /// `K`: the holder failed transmit `seq`; don't send it.
    Cancel { seq: u8 },
    /// `D`: the port died; `gen` is its new generation.
    Died { gen: u8 },
    /// `N`: the port's current `/dev/cecN`.
    Node { path: String },
}

impl Event {
    /// The event for `msg`; None for what the holder sends other roles.
    fn from_msg(msg: Msg<'_>) -> Option<Self> {
        Some(match msg {
            Msg::Attached { existing } => Event::Attached { existing },
            Msg::OpenFailed { errno } => Event::OpenFailed { errno },
            Msg::Enable { on } => Event::Enable { on },
            Msg::AckMask { mask } => Event::AckMask { mask },
            Msg::Transmit { seq, frame, .. } => Event::Transmit { seq, frame: CecFrame::new(frame) },
            Msg::Cancel { seq } => Event::Cancel { seq },
            Msg::Died { gen } => Event::Died { gen },
            Msg::Node { path } => Event::Node { path: path.to_owned() },
            _ => return None,
        })
    }
}

/// A protocol error as an I/O error, for the log line and exit 1.
fn proto_error(e: ProtoError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("protocol error: {e:?}"))
}

/// A port whose `D gen` was read, waiting for an RM call to return.
#[derive(Clone, Copy, Debug)]
struct Awaiting {
    handle: u8,
    gen: u8,
    /// [`crate::nvctl::rm_calls`]' total when the `D` was handled.
    calls: u64,
}

/// The daemon's connection to the holder (module documentation).
pub(crate) struct HolderLink {
    sock: UnixStream,
    inbuf: InBuf,
    out: OutBuf,
    /// The output passed its cap.
    over_cap: bool,
    /// A read inside [`HolderLink::cancelled`] failed or hit EOF: reported by
    /// [`HolderLink::failure`].
    fault: Option<io::Error>,
    events: VecDeque<(u8, Event)>,
    in_use: [bool; 256],
    /// The last handle handed out.
    last: u8,
    awaiting: Vec<Awaiting>,
}

impl HolderLink {
    /// Connects to the holder at `path` as role `D` and exchanges hellos, waiting up to `timeout`
    /// for the answer ([`HELLO_TIMEOUT`]).
    pub(crate) fn connect(path: &Path, timeout: Duration) -> Result<Self, ConnectError> {
        let sock = UnixStream::connect(path).map_err(ConnectError::Unavailable)?;
        Self::handshake(sock, timeout)
    }

    /// The hello on the connected `sock`, then the link, non-blocking.
    pub(crate) fn handshake(mut sock: UnixStream, timeout: Duration) -> Result<Self, ConnectError> {
        let proto = ConnectError::Protocol;
        let deadline = Instant::now() + timeout;
        sock.set_write_timeout(Some(timeout)).map_err(proto)?;
        let mut out = OutBuf::new(SOCKET_CAP);
        // Seven bytes into an empty buffer always fit.
        let _ = Msg::Hello { major: VERSION_MAJOR, minor: VERSION_MINOR, role: Role::Daemon }.encode(0, &mut out);
        out.flush(&mut sock).map_err(proto)?;
        if !out.is_empty() {
            return Err(ConnectError::NotAnswering);
        }
        let mut inbuf = InBuf::new();
        let (major, minor) = loop {
            // Each read ends at the one deadline: a holder sending a byte at a time can't stretch it.
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(ConnectError::NotAnswering);
            }
            sock.set_read_timeout(Some(left)).map_err(proto)?;
            if !inbuf.fill(&mut sock).map_err(proto)? {
                return Err(proto(io::Error::new(io::ErrorKind::UnexpectedEof, "the holder hung up")));
            }
            if let Some(frame) = inbuf.next_frame().map_err(|e| proto(proto_error(e)))? {
                match decode(frame, Dir::FromHolder) {
                    Ok(Msg::HelloReply { major, minor, .. }) => break (major, minor),
                    Ok(_) | Err(ProtoError::UnknownKind(_)) => {
                        return Err(proto(io::Error::new(io::ErrorKind::InvalidData, "no hello first")));
                    }
                    Err(e) => return Err(proto(proto_error(e))),
                }
            }
        };
        if major != VERSION_MAJOR {
            return Err(ConnectError::Mismatch { major, minor });
        }
        sock.set_read_timeout(None).map_err(proto)?;
        sock.set_write_timeout(None).map_err(proto)?;
        sock.set_nonblocking(true).map_err(proto)?;
        let mut link = HolderLink {
            sock,
            inbuf,
            out,
            over_cap: false,
            fault: None,
            events: VecDeque::new(),
            in_use: [false; 256],
            last: 0,
            awaiting: Vec::with_capacity(MAX_ADAPTERS),
        };
        // Whatever followed the hello in the same read.
        link.decode_all().map_err(proto)?;
        Ok(link)
    }

    /// The socket, for `poll()`.
    pub(crate) fn fd(&self) -> RawFd {
        self.sock.as_raw_fd()
    }

    /// Output waits: poll for `POLLOUT` too.
    pub(crate) fn wants_write(&self) -> bool {
        !self.out.is_empty()
    }

    /// Writes what the socket takes of the waiting output.
    pub(crate) fn flush(&mut self) -> io::Result<()> {
        self.out.flush(&mut self.sock)
    }

    /// Why the link can't go on, once: the output passed its cap (a holder that doesn't read), or
    /// a read in [`HolderLink::cancelled`] found a hang-up or a protocol error. The daemon then
    /// exits 1.
    pub(crate) fn failure(&mut self) -> Option<io::Error> {
        if self.over_cap {
            return Some(io::Error::other(format!("the holder doesn't read: output over {SOCKET_CAP} bytes")));
        }
        self.fault.take()
    }

    /// Sends `O key` on a free handle and returns it; None when all 255 are in use (R5).
    pub(crate) fn open(&mut self, key: &str) -> Option<u8> {
        let h = (1..=255u16).map(|i| self.last.wrapping_add(i as u8)).find(|&h| h != 0 && !self.in_use[usize::from(h)])?;
        self.in_use[usize::from(h)] = true;
        self.last = h;
        self.send(h, &Msg::Open { key });
        Some(h)
    }

    /// Sends `C` for `handle` and frees it.
    pub(crate) fn close(&mut self, handle: u8) {
        self.send(handle, &Msg::Close);
        self.forget(handle);
    }

    /// Frees `handle` without telling the holder (it answered `F`: it has no port there).
    pub(crate) fn forget(&mut self, handle: u8) {
        self.in_use[usize::from(handle)] = false;
        self.awaiting.retain(|a| a.handle != handle);
    }

    /// Queues `msg` for the port behind `handle`; over the cap nothing more is queued and the link
    /// has failed.
    pub(crate) fn send(&mut self, handle: u8, msg: &Msg<'_>) {
        if !self.over_cap && msg.encode(handle, &mut self.out).is_err() {
            self.over_cap = true;
        }
    }

    /// Reads what the holder sent (one `read()`) into the queue; `Ok(false)` when it hung up.
    pub(crate) fn read(&mut self) -> io::Result<bool> {
        let open = self.inbuf.fill(&mut self.sock)?;
        self.decode_all()?;
        Ok(open)
    }

    /// Every complete frame read so far into the queue. After the hello an unknown kind is
    /// skipped (a newer minor's); a message for another role is dropped.
    fn decode_all(&mut self) -> io::Result<()> {
        let Self { inbuf, events, .. } = self;
        loop {
            let Some(frame) = inbuf.next_frame().map_err(proto_error)? else {
                return Ok(());
            };
            let port = frame.port;
            match decode(frame, Dir::FromHolder) {
                Ok(msg) => {
                    if let Some(ev) = Event::from_msg(msg) {
                        events.push_back((port, ev));
                    }
                }
                Err(ProtoError::UnknownKind(_)) => {}
                Err(e) => return Err(proto_error(e)),
            }
        }
    }

    /// The next message read, with its handle.
    pub(crate) fn next_event(&mut self) -> Option<(u8, Event)> {
        self.events.pop_front()
    }

    /// Reads everything the holder has sent by now, then whether a `K seq` for `handle` is among
    /// the messages not yet taken (R7). A failed read is kept for [`HolderLink::failure`].
    pub(crate) fn cancelled(&mut self, handle: u8, seq: u8) -> bool {
        if self.fault.is_none() {
            loop {
                let before = self.events.len();
                match self.read() {
                    Ok(true) if self.events.len() > before => {}
                    Ok(true) => break,
                    Ok(false) => {
                        self.fault = Some(io::Error::new(io::ErrorKind::UnexpectedEof, "the holder hung up"));
                        break;
                    }
                    Err(e) => {
                        self.fault = Some(e);
                        break;
                    }
                }
            }
        }
        self.events.iter().any(|(h, e)| *h == handle && *e == Event::Cancel { seq })
    }

    /// The `D gen` of `handle` was handled with `calls` RM calls returned so far: its `U gen`
    /// goes once more have returned ([`HolderLink::answer_rm`]). Replaces an older generation's.
    pub(crate) fn await_rm(&mut self, handle: u8, gen: u8, calls: u64) {
        let a = Awaiting { handle, gen, calls };
        match self.awaiting.iter_mut().find(|w| w.handle == handle) {
            Some(w) => *w = a,
            None => self.awaiting.push(a),
        }
    }

    /// `calls` RM calls have returned so far: sends `U gen` for every port whose `D` was handled
    /// before the last of them started (§3.3).
    pub(crate) fn answer_rm(&mut self, calls: u64) {
        let mut i = 0;
        while i < self.awaiting.len() {
            let a = self.awaiting[i];
            if calls > a.calls {
                self.awaiting.swap_remove(i);
                self.send(a.handle, &Msg::Up { gen: a.gen });
            } else {
                i += 1;
            }
        }
    }
}

/// One registered adapter: the registry's [`AdapterId`] (the engine's), the holder's handle of its
/// port, the display and its tunnelling state.
pub(crate) struct HAdapter {
    pub(crate) aid: AdapterId,
    pub(crate) handle: u8,
    /// Engine GPU index (`Session::gpus()`).
    pub(crate) gpu: usize,
    pub(crate) display_id: u32,
    /// Its name in the logs.
    pub(crate) name: [u8; NAME_LEN],
    pub(crate) io: RefCell<AdapterIo>,
    /// The holder's sequence number of the transmit on the bus, whose result goes back as `T`;
    /// None when no result is owed (none sent, or the holder cancelled it).
    pub(crate) tx_seq: Cell<Option<u8>>,
}

/// An adapter the registry unregistered, whose tunnelling still has to end
/// (`engine::adapter_release`, which needs the RM session: `DaemonPort` drains them).
pub(crate) struct Released {
    pub(crate) gpu: usize,
    pub(crate) display_id: u32,
    pub(crate) io: AdapterIo,
    /// The display is still there: leave the hardware idle.
    pub(crate) idle: bool,
}

/// The display registry's [`Registrar`] over the holder's ports.
pub(crate) struct HolderRegistrar {
    /// In a cell, so that a transmit can look for a `K` while its adapter is borrowed.
    pub(crate) link: RefCell<HolderLink>,
    /// Adapters unregistered since the last drain.
    pub(crate) released: Vec<Released>,
}

impl HolderRegistrar {
    pub(crate) fn new(link: HolderLink) -> Self {
        HolderRegistrar { link: RefCell::new(link), released: Vec::with_capacity(MAX_ADAPTERS) }
    }
}

impl Registrar for HolderRegistrar {
    type Adapter = HAdapter;

    fn find_connector(&self, pci: PciAddr, edid: &[u8]) -> Result<Connector, Lookup> {
        drm::find_connector(Path::new(drm::SYSFS_DRM), pci, edid)
    }

    /// Opens the holder's port for the display's key ([`discover::adapter_key`]); its `A` or `F`
    /// comes later.
    fn register(&mut self, aid: AdapterId, gpu: usize, d: &DisplayFacts, name: &[u8; NAME_LEN]) -> Result<HAdapter, i32> {
        let handle = self.link.get_mut().open(&discover::adapter_key(d)).ok_or(-EMFILE)?;
        Ok(HAdapter {
            aid,
            handle,
            gpu,
            display_id: d.display_id,
            name: *name,
            io: RefCell::default(),
            tx_seq: Cell::new(None),
        })
    }

    fn unregister(&mut self, a: HAdapter, idle: bool) {
        self.link.get_mut().close(a.handle);
        self.released.push(Released { gpu: a.gpu, display_id: a.display_id, io: a.io.into_inner(), idle });
    }

    fn open_failed(&mut self, a: HAdapter) {
        self.link.get_mut().forget(a.handle);
    }

    fn set_phys_addr(&mut self, a: &HAdapter, pa: u16) {
        self.link.get_mut().send(a.handle, &Msg::PhysAddr { pa });
    }

    fn received(&mut self, a: &HAdapter, msg: &[u8]) {
        self.link.get_mut().send(a.handle, &Msg::Rx { frame: msg });
    }

    /// `T seq status` for the transmit the holder still waits for; nothing when it cancelled it.
    fn tx_done(&mut self, a: &HAdapter, status: u32) {
        let Some(seq) = a.tx_seq.take() else {
            return;
        };
        let status = match status {
            TX_OK => TxStatus::Ok,
            TX_NACK => TxStatus::Nack,
            _ => TxStatus::Error,
        };
        self.link.get_mut().send(a.handle, &Msg::TxResult { seq, status });
    }

    fn log(&self, level: Level, msg: fmt::Arguments<'_>) {
        log(level, msg);
    }
}
