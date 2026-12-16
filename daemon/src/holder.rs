// SPDX-License-Identifier: MIT

//! The port holder, `nvidia-dp-cecd hold`, and its two one-shot clients, `resume-barrier` and
//! `status` (design `docs/reports/serio-cec-design.md` §2.2–2.5, §3, §4; implemented in §12
//! step 4, ported from the prototype's `proto_holder.rs` with R2–R9 of §5).
//!
//! The holder makes no RM call and opens nothing of NVIDIA's. It owns:
//! - **Ports** (§2.2): per display key, the pty master and the `serport` slave, a reader thread
//!   (all signals blocked) in the `read()` that keeps the serio port and its `/dev/cecN`
//!   registered, a `pulse8::PaWorker`, the emulator state (`pulse8::Firmware`), and the kept
//!   `/dev/cecN` fd with its lifecycle (§2.5: one open per adapter, before its inotify watch;
//!   closed with the watch at a death and when the port goes).
//! - **The main thread** (§2.2): one `poll()` over the listening socket, the connections, every
//!   pty master, the readers' wake socket and one inotify fd; it answers `pulse8-cec` from
//!   cached state and never blocks (R2: bounded outbound buffers, flushed on `POLLOUT`).
//! - **Discovery without polling** (§2.5, R6, R8): inotify on `/dev` (new `cecN`, matched to its
//!   port through the serio tag in sysfs), `/run/systemd/seats` (seat0's `ACTIVE=`) and each
//!   port's node (other processes' opens and closes, ACL changes). No timer at idle.
//! - **Transmits** (§2.3): the 1.5 s bound with `K seq`; the hold while a daemon is expected
//!   (Decision 5: one was connected within the last 10 s) for transmits no daemon took yet; a
//!   transmit a daemon took fails when it disconnects (never sent twice, AGENTS.md rule 8); `K`
//!   for a transmit a new one replaces; `K` before `D` at a death (R7).
//! - **The gates after a port death** (§3.2, §3.3): the reader waits on a condition before its
//!   next `read()` until the seat gate (only when seat0 was active before the freeze) and the
//!   daemon gate (`D gen` answered by `U gen` with the port's current generation) are open;
//!   each capped at 10 s; a close ends the reader instead (R9).
//! - **Clients** (§2.4): one daemon at a time, handles from the daemon, `F errno` when a port
//!   can't be created (R4), orphans closed 10 s after a daemon connects; the barrier's answer
//!   (§3.5, [`BarrierOutcome`]) and the status lines.
//! - **Consumers the node watch missed**: another process can open a new `/dev/cecN` between its
//!   creation and the holder's watch. `pulse8-cec` enables the adapter and sets a non-zero ack
//!   mask only for a consumer that configured it (logical addresses or monitor-all; the holder's
//!   own PA ioctl claims nothing), so an adapter configured since the port's last death counts
//!   as an open node at the next death and as the new node's first open for the barrier. Sticky
//!   until the death: the dying adapter unconfigures and disables itself through the pty
//!   (`cec_devnode_unregister`) before its reader returns.
//! - **A truthful physical address**: while the daemon's last PA for a port is f.f.f.f (its
//!   display is gone), a valid PA another process sets on the node (cecd writes one from DRM's
//!   cached EDID for an adapter without connector info) is set back to f.f.f.f, so that the
//!   daemon's next valid PA is a change and starts a claim on a live link. A valid PA from
//!   elsewhere while the daemon's is valid is left alone. A watcher thread per kept fd (all
//!   signals blocked) polls it for `POLLPRI` alone (the adapter's state events, not its
//!   messages), drains them to `EAGAIN` (the open's initial state first) and passes each state
//!   change to the main thread over the wake socket; it ends when the adapter goes
//!   (`POLLERR`/`POLLHUP`, `ENODEV`). Not the main thread: `cec_poll()` takes the adapter's lock,
//!   which the CEC core holds while `pulse8-cec` waits for answers only the main thread gives.
//! - **Suspends** (§3.5): the shell compares `CLOCK_BOOTTIME − CLOCK_MONOTONIC` after every
//!   `poll()` ([`sys::slept_ms`]); after a suspend the barrier also waits, within its cap, for the
//!   death of every port that was live at it, since a reader's wake datagram can come after the
//!   barrier's `W`. Without a suspend seen, a death makes it wait [`BARRIER_GRACE_MS`] for the
//!   other live ports' deaths.
//!
//! Structure: [`Core`] is the pure state machine, fed the clock (`CLOCK_MONOTONIC` ms, which
//! stops during suspend), socket bytes, pty bytes, reader deaths, inotify events and seat0's
//! state; it acts on threads and fds only through [`PortIo`]. The I/O shell (`Shell`, `serve`)
//! implements [`PortIo`] and runs the `poll()` loop. Host-tested in `tests/host/test_holder.rs`
//! (§10.1) against a recording [`PortIo`].
//!
//! The holder's build id (Decision 4, [`BUILD_ID`]) is `daemon/build.rs`'s hash of the holder's
//! source files; `status` prints it next to the running holder's so that the installer restarts
//! the holder only when it changed.

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::exit;
use crate::holder_proto::{
    decode, BarrierOutcome, Dir, Frame, InBuf, Msg, OutBuf, ProtoError, Role, TxStatus, MAX_LEN, PTY_CAP, SOCKET_CAP,
    SOCKET_PATH, VERSION_MAJOR, VERSION_MINOR,
};
use crate::host::log;
use crate::pulse8::{self, rx_frames, Event, Firmware, PaWorker, Parser};
use crate::shared::host::{Level, PhysAddr};
use crate::sys::{self, Inotify, PollFd, Pty, Watch};

/// This holder's build id, from `daemon/build.rs` (Decision 4).
pub(crate) const BUILD_ID: [u8; 8] = hex_id(env!("HOLDER_BUILD_ID"));

/// Milliseconds of `CLOCK_MONOTONIC` (an `Instant`): it stops while the system is suspended.
pub(crate) type Ms = u64;

/// A transmit the daemon hasn't answered this long after `TRANSMIT_EOM` fails (§2.3).
pub(crate) const TX_BOUND_MS: Ms = 1500;
/// A daemon is expected this long after the last one disconnected: transmits are held meanwhile
/// (Decision 5).
pub(crate) const DAEMON_EXPECTED_MS: Ms = 10_000;
/// A port a newly connected daemon doesn't re-open within this is closed (§2.2).
pub(crate) const ORPHAN_GRACE_MS: Ms = 10_000;
/// Each gate opens at the latest this long after the death (§3.2, §3.3).
pub(crate) const GATE_CAP_MS: Ms = 10_000;
/// seat0 counts as active before the freeze when it lost its session at most this long before
/// the death (§3.2).
pub(crate) const SEAT_WINDOW_MS: Ms = 30_000;
/// A consumer's last close at most this long before the death counts as an open node: at thaw a
/// consumer can close its dead fd before the holder has processed the death.
pub(crate) const CLOSE_WINDOW_MS: Ms = 1000;
/// The barrier's rules (§3.5): seat0 inactive this long after `W`; settle time after another
/// process opened the new node; a new node nobody opened for this long; the hard cap.
pub(crate) const BARRIER_SEAT_MS: Ms = 250;
pub(crate) const BARRIER_SETTLE_MS: Ms = 20;
pub(crate) const BARRIER_UNOPENED_MS: Ms = 300;
pub(crate) const BARRIER_CAP_MS: Ms = 1500;
/// Without a suspend seen, the barrier waits this long after `W` for the deaths of the live
/// ports when another port died: an undetected sleep (shorter than [`sys::RESUME_GAP_MS`], or a
/// freeze without one).
pub(crate) const BARRIER_GRACE_MS: Ms = 100;
/// How long the one-shot clients wait for the holder (§3.5: the barrier's own 2 s cap).
const CLIENT_WAIT: Duration = Duration::from_secs(2);

/// `CEC_PHYS_ADDR_INVALID`.
const PA_INVALID: u16 = 0xffff;
/// `EIO`, for a failure without an errno.
const EIO: i32 = 5;

const DEV: &str = "/dev";
const SEATS: &str = "/run/systemd/seats";
const SEAT0: &str = "seat0";
const SYS_CEC: &str = "/sys/bus/cec/devices";

/// The 8 bytes of a 16-digit lowercase hex build id; a compile error for anything else.
const fn hex_id(s: &str) -> [u8; 8] {
    const fn nibble(c: u8) -> u8 {
        match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            _ => panic!("HOLDER_BUILD_ID: not lowercase hex"),
        }
    }
    let b = s.as_bytes();
    assert!(b.len() == 16, "HOLDER_BUILD_ID: not 16 hex digits");
    let mut id = [0; 8];
    let mut i = 0;
    while i < 8 {
        id[i] = nibble(b[2 * i]) << 4 | nibble(b[2 * i + 1]);
        i += 1;
    }
    id
}

/// `status`'s version lines (agreed with `packaging/lib/restart.sh`):
/// `<who> protocol <major>.<minor> build <16 lowercase hex>`.
pub(crate) fn version_line(who: &str, major: u8, minor: u8, build_id: &[u8; 8]) -> String {
    let mut s = format!("{who} protocol {major}.{minor} build ");
    for b in build_id {
        // Writing to a String can't fail.
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Whether logind's seat file (`/run/systemd/seats/seat0`) names an active session.
pub(crate) fn seat_active(text: &str) -> bool {
    text.lines().any(|l| l.strip_prefix("ACTIVE=").is_some_and(|v| !v.is_empty()))
}

/// A `/dev` entry that is a CEC node: `cec` and a number.
pub(crate) fn is_cec_name(name: &str) -> bool {
    name.strip_prefix("cec").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The barrier's log text for each outcome.
pub(crate) fn outcome_text(o: BarrierOutcome) -> &'static str {
    match o {
        BarrierOutcome::NoDeath => "no port died since the last barrier",
        BarrierOutcome::NoSeat => "seat0 had no active session before the freeze",
        BarrierOutcome::NoConsumer => "no other process had a node open before the freeze",
        BarrierOutcome::SeatLate => "seat0 not active within 250 ms",
        BarrierOutcome::Opened => "every new node was opened by its consumer",
        BarrierOutcome::NotOpened => "a new node was not opened within 300 ms",
        BarrierOutcome::Cap => "hard cap of 1.5 s",
    }
}

// ---------------------------------------------------------------------------------------------
// The state core.

/// What the core does to a port's threads and fds; the shell's, or the tests' recording.
pub(crate) trait PortIo {
    /// Creates port `id` for `key`: the pty with `serport` as a Pulse-Eight port, its reader
    /// thread in `read()` and its PA worker. Returns the pts number and the serio tag.
    fn create(&mut self, id: u32, key: &str) -> io::Result<(u32, (u8, u8))>;
    /// Ends port `id`: the reader ends, the master is closed (which removes the serio port and
    /// its `/dev/cecN`), the PA worker goes.
    fn close(&mut self, id: u32);
    /// Opens the gate of port `id`'s reader: it calls `read()` again, registering a new serio
    /// port.
    fn release(&mut self, id: u32);
    /// Opens the node at `path` once for port `id`, keeps the fd and only then watches it.
    fn open_node(&mut self, id: u32, path: &str) -> io::Result<()>;
    /// Removes port `id`'s node watch, has the PA worker forget the kept fd, and closes it.
    fn close_node(&mut self, id: u32);
    /// Has port `id`'s PA worker set `pa` on the kept fd.
    fn set_pa(&mut self, id: u32, pa: u16);
}

/// A gate after a death: what still holds the reader back.
#[derive(Clone, Copy, Debug)]
struct Gate {
    died_at: Ms,
    /// Waiting for seat0's active session.
    seat: bool,
    /// Waiting for `U gen`.
    daemon: bool,
}

/// The transmit in flight.
#[derive(Clone, Copy, Debug)]
struct Tx {
    seq: u8,
    bcast: bool,
    frame: [u8; 16],
    len: usize,
    /// `TRANSMIT_EOM`: the bound runs from here.
    eom: Ms,
    /// With the daemon (`X` sent); else held for a daemon expected to attach.
    sent: bool,
}

/// The port's current `/dev/cecN`.
#[derive(Debug)]
struct Node {
    path: String,
    serio: String,
    /// The holder has it open (and watched).
    kept: bool,
    /// Matched to the port at this time.
    at: Ms,
    /// Another process first opened it at this time.
    opened: Option<Ms>,
}

/// A death the next barrier looks at.
#[derive(Clone, Copy, Debug)]
struct Death {
    /// seat0 was active before the freeze (§3.2's rule).
    seat: bool,
    /// Another process had the old node open.
    consumer: bool,
}

struct Port {
    id: u32,
    key: String,
    pts: u32,
    tag: (u8, u8),
    /// The connected daemon's handle.
    handle: Option<u8>,
    parser: Parser,
    fw: Firmware,
    out: OutBuf,
    out_full_logged: bool,
    gen: u8,
    gate: Option<Gate>,
    node: Option<Node>,
    /// The daemon's last physical address, applied to every new node.
    pa: u16,
    /// Other processes' opens of the node, and when the last one closed.
    consumers: u32,
    last_close: Option<Ms>,
    tx: Option<Tx>,
    /// A connected daemon hasn't re-opened it: closed then.
    orphan_at: Option<Ms>,
    death: Option<Death>,
    /// Live at the last suspend the holder saw, and its death hasn't come yet.
    due: bool,
    /// A consumer configured the current adapter (module documentation): `pulse8-cec` sent
    /// `SET_CONTROLLED` 1 or a non-zero `SET_ACK_MASK` since the port's last death.
    claimed: bool,
}

impl Port {
    fn to_pty(&mut self, bytes: &[u8]) {
        if self.out.push(bytes).is_err() && !self.out_full_logged {
            self.out_full_logged = true;
            log(Level::Warn, format_args!("{}: pty output over {PTY_CAP} bytes: dropping it", self.key));
        }
    }

    fn status_line(&self) -> String {
        let (node, serio) = self.node.as_ref().map_or(("-", "-"), |n| (n.path.as_str(), n.serio.as_str()));
        let state = match self.gate {
            None => "live",
            Some(Gate { seat: true, daemon: true, .. }) => "waiting-for-seat0-and-daemon",
            Some(Gate { seat: true, .. }) => "waiting-for-seat0",
            Some(Gate { daemon: true, .. }) => "waiting-for-daemon",
            Some(_) => "re-registering",
        };
        let mut line = format!(
            "{} node {node} adapter {serio} pts {} pa {} daemon {} state {state} opens {}",
            self.key,
            self.pts,
            PhysAddr(self.pa),
            if self.handle.is_some() { "attached" } else { "detached" },
            self.consumers,
        );
        let mut max = MAX_LEN - 2;
        while line.len() > max {
            while !line.is_char_boundary(max) {
                max -= 1;
            }
            line.truncate(max);
        }
        line
    }
}

struct Client {
    id: u32,
    role: Option<Role>,
    inbuf: InBuf,
    out: OutBuf,
    /// Closed once its output is flushed.
    close_after_flush: bool,
    /// To be dropped: hung up, a protocol error, output over the cap, or flushed and done.
    gone: bool,
    /// A barrier's `W` arrived at this time.
    wait: Option<Ms>,
}

impl Client {
    fn push(&mut self, port: u8, msg: &Msg<'_>) {
        if self.gone {
            return;
        }
        if msg.encode(port, &mut self.out).is_err() {
            log(Level::Warn, format_args!("client {}: output over {SOCKET_CAP} bytes: dropping it", self.id));
            self.gone = true;
        }
    }
}

/// Sends `msg` on `handle` to the daemon if it is connected and the port attached.
fn to_daemon(clients: &mut [Client], daemon: Option<u32>, handle: Option<u8>, msg: &Msg<'_>) {
    if let (Some(cid), Some(h)) = (daemon, handle) {
        if let Some(c) = clients.iter_mut().find(|c| c.id == cid) {
            c.push(h, msg);
        }
    }
}

/// What a barrier does now.
enum Verdict {
    Answer(BarrierOutcome),
    WaitUntil(Ms),
}

/// The holder's state (module documentation).
pub(crate) struct Core {
    build_id: [u8; 8],
    ports: Vec<Port>,
    next_port: u32,
    clients: Vec<Client>,
    next_client: u32,
    /// The daemon's client id.
    daemon: Option<u32>,
    /// When the last daemon disconnected.
    daemon_left: Option<Ms>,
    seat_active: bool,
    /// When seat0 last lost its active session.
    seat_lost: Option<Ms>,
    /// A suspend was seen since the last barrier's answer.
    resumed: bool,
    scratch: Vec<u8>,
}

impl Core {
    pub(crate) fn new(build_id: [u8; 8], seat_active: bool) -> Self {
        Core {
            build_id,
            ports: Vec::new(),
            next_port: 0,
            clients: Vec::new(),
            next_client: 0,
            daemon: None,
            daemon_left: None,
            seat_active,
            seat_lost: None,
            resumed: false,
            scratch: Vec::new(),
        }
    }

    fn port_index(&self, id: u32) -> Option<usize> {
        self.ports.iter().position(|p| p.id == id)
    }

    fn client_index(&self, cid: u32) -> Option<usize> {
        self.clients.iter().position(|c| c.id == cid)
    }

    /// A new connection; returns its id.
    pub(crate) fn accept(&mut self) -> u32 {
        self.next_client += 1;
        let id = self.next_client;
        self.clients.push(Client {
            id,
            role: None,
            inbuf: InBuf::new(),
            out: OutBuf::new(SOCKET_CAP),
            close_after_flush: false,
            gone: false,
            wait: None,
        });
        id
    }

    /// The connection is still wanted; the shell closes the socket otherwise.
    pub(crate) fn has_client(&self, cid: u32) -> bool {
        self.client_index(cid).is_some()
    }

    pub(crate) fn client_wants_write(&self, cid: u32) -> bool {
        self.client_index(cid).is_some_and(|ci| !self.clients[ci].out.is_empty())
    }

    /// Reads what connection `cid` sent and handles every complete message.
    pub(crate) fn client_read(&mut self, cid: u32, r: &mut impl Read, now: Ms, io: &mut impl PortIo) {
        if let Some(ci) = self.client_index(cid) {
            match self.clients[ci].inbuf.fill(r) {
                Ok(true) => {}
                Ok(false) => self.clients[ci].gone = true,
                Err(e) => {
                    log(Level::Debug, format_args!("client {cid}: {e}"));
                    self.clients[ci].gone = true;
                }
            }
            let mut payload = [0; MAX_LEN];
            while !self.clients[ci].gone && !self.clients[ci].close_after_flush {
                let (kind, port, len) = match self.clients[ci].inbuf.next_frame() {
                    Ok(None) => break,
                    Ok(Some(f)) => {
                        payload[..f.payload.len()].copy_from_slice(f.payload);
                        (f.kind, f.port, f.payload.len())
                    }
                    Err(e) => {
                        self.protocol_error(ci, format_args!("{e:?}"));
                        break;
                    }
                };
                self.message(ci, Frame { kind, port, payload: &payload[..len] }, now, io);
            }
        }
        self.settle(now, io);
    }

    /// Writes what connection `cid`'s socket takes.
    pub(crate) fn client_flush(&mut self, cid: u32, w: &mut impl Write, now: Ms, io: &mut impl PortIo) {
        if let Some(ci) = self.client_index(cid) {
            let c = &mut self.clients[ci];
            match c.out.flush(w) {
                Ok(()) if c.close_after_flush && c.out.is_empty() => c.gone = true,
                Ok(()) => {}
                Err(e) => {
                    log(Level::Debug, format_args!("client {cid}: {e}"));
                    c.gone = true;
                }
            }
        }
        self.reap(now, io);
    }

    fn protocol_error(&mut self, ci: usize, what: fmt::Arguments<'_>) {
        let c = &mut self.clients[ci];
        log(Level::Warn, format_args!("client {}: protocol error ({what}): dropping it", c.id));
        c.gone = true;
    }

    fn message(&mut self, ci: usize, f: Frame<'_>, now: Ms, io: &mut impl PortIo) {
        let role = self.clients[ci].role;
        let msg = match decode(f, Dir::ToHolder) {
            Ok(m) => m,
            // A newer minor's kind.
            Err(ProtoError::UnknownKind(k)) if role.is_some() => {
                log(Level::Debug, format_args!("client {}: unknown kind {k:#04x} skipped", self.clients[ci].id));
                return;
            }
            Err(e) => return self.protocol_error(ci, format_args!("{e:?}")),
        };
        match (role, msg) {
            (None, Msg::Hello { major, minor, role }) => self.hello(ci, major, minor, role, now),
            (None, _) => self.protocol_error(ci, format_args!("no hello first")),
            (Some(Role::Daemon), Msg::Open { key }) => self.open(ci, f.port, key, io),
            (
                Some(Role::Daemon),
                Msg::Close | Msg::Rx { .. } | Msg::TxResult { .. } | Msg::PhysAddr { .. } | Msg::Up { .. },
            ) => self.port_message(f.port, msg, now, io),
            (Some(Role::Barrier), Msg::Wait) if self.clients[ci].wait.is_none() => self.clients[ci].wait = Some(now),
            (Some(Role::Status), Msg::Query) => self.query(ci),
            (Some(role), m) => self.protocol_error(ci, format_args!("{m:?} from role {role:?}")),
        }
    }

    fn hello(&mut self, ci: usize, major: u8, minor: u8, role: Role, now: Ms) {
        let id = self.clients[ci].id;
        if major == VERSION_MAJOR && role == Role::Daemon && self.daemon.is_some() {
            log(Level::Warn, format_args!("client {id}: a second daemon: refusing it"));
            self.clients[ci].gone = true;
            return;
        }
        let c = &mut self.clients[ci];
        c.role = Some(role);
        c.push(0, &Msg::HelloReply { major: VERSION_MAJOR, minor: VERSION_MINOR, build_id: self.build_id });
        if major != VERSION_MAJOR {
            log(
                Level::Warn,
                format_args!(
                    "client {id} ({role:?}) speaks protocol {major}.{minor}, this holder {VERSION_MAJOR}.{VERSION_MINOR}: closing"
                ),
            );
            c.close_after_flush = true;
            return;
        }
        if role == Role::Daemon {
            self.daemon = Some(id);
            self.daemon_left = None;
            for p in &mut self.ports {
                p.orphan_at = Some(now + ORPHAN_GRACE_MS);
            }
            log(Level::Info, format_args!("the daemon connected; {} port(s) to re-open", self.ports.len()));
        }
    }

    /// `O key` on `handle`.
    fn open(&mut self, ci: usize, handle: u8, key: &str, io: &mut impl PortIo) {
        if handle == 0 {
            return self.protocol_error(ci, format_args!("open on handle 0"));
        }
        if self.ports.iter().any(|p| p.handle == Some(handle)) {
            return self.protocol_error(ci, format_args!("handle {handle} is in use"));
        }
        let daemon = self.daemon;
        if let Some(i) = self.ports.iter().position(|p| p.key == key) {
            if self.ports[i].handle.is_some() {
                return self.protocol_error(ci, format_args!("{key} is open already"));
            }
            let p = &mut self.ports[i];
            let cl = &mut self.clients;
            p.handle = Some(handle);
            p.orphan_at = None;
            to_daemon(cl, daemon, p.handle, &Msg::Attached { existing: true });
            to_daemon(cl, daemon, p.handle, &Msg::Enable { on: p.fw.controlled() });
            to_daemon(cl, daemon, p.handle, &Msg::AckMask { mask: p.fw.ack_mask() });
            if let Some(n) = &p.node {
                to_daemon(cl, daemon, p.handle, &Msg::Node { path: &n.path });
            }
            if p.gate.is_some_and(|g| g.daemon) {
                to_daemon(cl, daemon, p.handle, &Msg::Died { gen: p.gen });
            }
            if let Some(t) = p.tx.as_mut().filter(|t| !t.sent) {
                to_daemon(
                    cl,
                    daemon,
                    p.handle,
                    &Msg::Transmit { seq: t.seq, bcast: t.bcast, frame: &t.frame[..t.len] },
                );
                t.sent = true;
                log(Level::Debug, format_args!("{key}: held transmit {} given to the daemon", t.seq));
            }
            log(Level::Info, format_args!("{key}: re-opened by the daemon (handle {handle})"));
            return;
        }
        self.next_port += 1;
        let id = self.next_port;
        match io.create(id, key) {
            Ok((pts, tag)) => {
                log(Level::Info, format_args!("{key}: Pulse-Eight emulation on /dev/pts/{pts} (handle {handle})"));
                self.ports.push(Port {
                    id,
                    key: key.to_owned(),
                    pts,
                    tag,
                    handle: Some(handle),
                    parser: Parser::new(),
                    fw: Firmware::new(),
                    out: OutBuf::new(PTY_CAP),
                    out_full_logged: false,
                    gen: 0,
                    gate: None,
                    node: None,
                    pa: PA_INVALID,
                    consumers: 0,
                    last_close: None,
                    tx: None,
                    orphan_at: None,
                    death: None,
                    due: false,
                    claimed: false,
                });
                to_daemon(&mut self.clients, daemon, Some(handle), &Msg::Attached { existing: false });
            }
            Err(e) => {
                log(Level::Warn, format_args!("{key}: creating the port: {e}"));
                let errno = e.raw_os_error().unwrap_or(EIO);
                to_daemon(&mut self.clients, daemon, Some(handle), &Msg::OpenFailed { errno });
            }
        }
    }

    /// `C`, `R`, `T`, `P` or `U` for the port behind `handle`.
    fn port_message(&mut self, handle: u8, msg: Msg<'_>, now: Ms, io: &mut impl PortIo) {
        let Some(i) = self.ports.iter().position(|p| p.handle == Some(handle)) else {
            // Sent before the daemon read our `F` for that handle.
            log(Level::Debug, format_args!("{msg:?} for handle {handle} without a port: dropped"));
            return;
        };
        let p = &mut self.ports[i];
        match msg {
            Msg::Close => self.remove_port(i, io, "closed by the daemon"),
            Msg::Rx { frame } if p.gate.is_none() => {
                self.scratch.clear();
                rx_frames(frame, &mut self.scratch);
                p.to_pty(&self.scratch);
            }
            Msg::Rx { .. } => log(Level::Debug, format_args!("{}: frame while re-registering: dropped", p.key)),
            Msg::TxResult { seq, status } => match p.tx {
                Some(t) if t.seq == seq && t.sent => {
                    self.scratch.clear();
                    p.fw.tx_result(seq, status, &mut self.scratch);
                    p.to_pty(&self.scratch);
                    p.tx = None;
                    log(
                        Level::Debug,
                        format_args!("{}: transmit {seq}: {status:?} after {} ms", p.key, now.saturating_sub(t.eom)),
                    );
                }
                _ => log(Level::Debug, format_args!("{}: late result of transmit {seq} dropped", p.key)),
            },
            Msg::PhysAddr { pa } => {
                p.pa = pa;
                if p.node.as_ref().is_some_and(|n| n.kept) {
                    io.set_pa(p.id, pa);
                } else {
                    log(Level::Info, format_args!("{}: physical address {} kept for its node", p.key, PhysAddr(pa)));
                }
            }
            Msg::Up { gen } => match &mut p.gate {
                Some(g) if g.daemon && gen == p.gen => {
                    g.daemon = false;
                    self.maybe_release(i, now, io);
                }
                _ => log(Level::Debug, format_args!("{}: U {gen} ignored (generation {})", p.key, p.gen)),
            },
            // message() passes only the kinds above.
            _ => {}
        }
    }

    fn query(&mut self, ci: usize) {
        let c = &mut self.clients[ci];
        for p in &self.ports {
            c.push(0, &Msg::Status { text: &p.status_line() });
        }
        c.push(0, &Msg::Status { text: "" });
    }

    fn remove_port(&mut self, i: usize, io: &mut impl PortIo, why: &str) {
        let p = self.ports.remove(i);
        if p.node.as_ref().is_some_and(|n| n.kept) {
            io.close_node(p.id);
        }
        io.close(p.id);
        log(Level::Info, format_args!("{}: {why}: its /dev/cecN goes", p.key));
    }

    /// Bytes from port `id`'s pty master: the driver's commands.
    pub(crate) fn pty_input(&mut self, id: u32, bytes: &[u8], now: Ms, io: &mut impl PortIo) {
        let Some(i) = self.port_index(id) else {
            return;
        };
        for &b in bytes {
            let p = &mut self.ports[i];
            let Some(cmd) = p.parser.feed(b) else {
                continue;
            };
            self.scratch.clear();
            let event = match p.fw.command(cmd, &mut self.scratch) {
                Some(Event::Enable(on)) => Some(Msg::Enable { on }),
                Some(Event::AckMask(mask)) => Some(Msg::AckMask { mask }),
                Some(Event::Transmit { seq, bcast, frame }) => {
                    let mut t = Tx { seq, bcast, frame: [0; 16], len: frame.len(), eom: now, sent: false };
                    t.frame[..frame.len()].copy_from_slice(frame);
                    p.to_pty(&self.scratch);
                    self.transmit(i, t, now);
                    continue;
                }
                Some(Event::SetupDone) => {
                    log(Level::Debug, format_args!("{}: set-up answered", p.key));
                    None
                }
                None => None,
            };
            p.to_pty(&self.scratch);
            // A consumer configured the adapter; its open may have come before the node watch.
            if matches!(event, Some(Msg::Enable { on: true } | Msg::AckMask { mask: 1.. })) {
                p.claimed = true;
                if let Some(n) = p.node.as_mut().filter(|n| n.opened.is_none()) {
                    n.opened = Some(now);
                    log(Level::Debug, format_args!("{}: {} configured by a consumer", p.key, n.path));
                }
            }
            if let Some(m) = event {
                to_daemon(&mut self.clients, self.daemon, p.handle, &m);
            }
        }
        self.settle(now, io);
    }

    fn daemon_expected(&self, now: Ms) -> bool {
        self.daemon.is_some() || self.daemon_left.is_some_and(|t| now.saturating_sub(t) < DAEMON_EXPECTED_MS)
    }

    /// A transmit at `TRANSMIT_EOM`: to the daemon, held for one, or failed at once (§2.3).
    fn transmit(&mut self, i: usize, t: Tx, now: Ms) {
        let expected = self.daemon_expected(now);
        let daemon = self.daemon;
        let p = &mut self.ports[i];
        if let Some(old) = p.tx.take() {
            if old.sent {
                to_daemon(&mut self.clients, daemon, p.handle, &Msg::Cancel { seq: old.seq });
            }
            log(Level::Debug, format_args!("{}: transmit {} replaced by {}", p.key, old.seq, t.seq));
        }
        if daemon.is_some() && p.handle.is_some() {
            to_daemon(
                &mut self.clients,
                daemon,
                p.handle,
                &Msg::Transmit { seq: t.seq, bcast: t.bcast, frame: &t.frame[..t.len] },
            );
            p.tx = Some(Tx { sent: true, ..t });
        } else if expected {
            log(Level::Debug, format_args!("{}: transmit {} held for the daemon", p.key, t.seq));
            p.tx = Some(t);
        } else {
            self.scratch.clear();
            p.fw.tx_result(t.seq, TxStatus::Error, &mut self.scratch);
            p.to_pty(&self.scratch);
            log(Level::Debug, format_args!("{}: transmit {} failed: no daemon", p.key, t.seq));
        }
    }

    /// Writes what port `id`'s master takes.
    pub(crate) fn pty_flush(&mut self, id: u32, w: &mut impl Write) {
        if let Some(i) = self.port_index(id) {
            let p = &mut self.ports[i];
            if let Err(e) = p.out.flush(w) {
                log(Level::Debug, format_args!("{}: pty write: {e}: output dropped", p.key));
                p.out = OutBuf::new(PTY_CAP);
            }
        }
    }

    pub(crate) fn pty_wants_write(&self, id: u32) -> bool {
        self.port_index(id).is_some_and(|i| !self.ports[i].out.is_empty())
    }

    /// Port `id`'s reader returned from `read()`: the serio port and its adapter are gone (the
    /// freezer, a signal, a ptrace attach). The reader waits until [`PortIo::release`].
    pub(crate) fn port_died(&mut self, id: u32, now: Ms, io: &mut impl PortIo) {
        let Some(i) = self.port_index(id) else {
            return;
        };
        let seat = self.seat_active || self.seat_lost.is_some_and(|t| now.saturating_sub(t) <= SEAT_WINDOW_MS);
        let seat_gate = seat && !self.seat_active;
        let daemon_gate = self.daemon.is_some();
        let daemon = self.daemon;
        let p = &mut self.ports[i];
        // A configured adapter: a consumer the node watch may have missed.
        let consumer =
            p.consumers > 0 || p.last_close.is_some_and(|t| now.saturating_sub(t) <= CLOSE_WINDOW_MS) || p.claimed;
        // The kept fd first: it would keep the old adapter's minor (§2.5).
        if p.node.take().is_some_and(|n| n.kept) {
            io.close_node(id);
        }
        p.consumers = 0;
        p.last_close = None;
        p.claimed = false;
        // R7: the daemon must not send it late.
        if let Some(t) = p.tx.take() {
            if t.sent {
                to_daemon(&mut self.clients, daemon, p.handle, &Msg::Cancel { seq: t.seq });
            }
        }
        p.fw.reset();
        p.parser = Parser::new();
        p.out = OutBuf::new(PTY_CAP);
        p.out_full_logged = false;
        p.gen = p.gen.wrapping_add(1);
        to_daemon(&mut self.clients, daemon, p.handle, &Msg::Died { gen: p.gen });
        p.death = Some(Death { seat, consumer });
        p.due = false;
        log(
            Level::Info,
            format_args!(
                "{}: the serio port died (generation {}){}{}",
                p.key,
                p.gen,
                if seat_gate { "; waiting for seat0's active session" } else { "" },
                if daemon_gate { "; waiting for the daemon" } else { "" },
            ),
        );
        if seat_gate || daemon_gate {
            p.gate = Some(Gate { died_at: now, seat: seat_gate, daemon: daemon_gate });
        } else {
            io.release(id);
        }
        self.settle(now, io);
    }

    /// Releases port `i`'s reader when both gates are open.
    fn maybe_release(&mut self, i: usize, now: Ms, io: &mut impl PortIo) {
        let p = &mut self.ports[i];
        if let Some(g) = p.gate.filter(|g| !g.seat && !g.daemon) {
            p.gate = None;
            io.release(p.id);
            log(
                Level::Info,
                format_args!("{}: registering again, {} ms after the death", p.key, now.saturating_sub(g.died_at)),
            );
        }
    }

    /// `/dev/<name>` appeared; `tag` and `serio` are its serio port's (sysfs).
    pub(crate) fn node_created(&mut self, name: &str, tag: (u8, u8), serio: &str, now: Ms, io: &mut impl PortIo) {
        let Some(i) = self.ports.iter().position(|p| p.tag == tag && p.node.is_none() && p.gate.is_none()) else {
            log(Level::Debug, format_args!("/dev/{name} ({serio}) is no port of ours without a node"));
            return;
        };
        let p = &mut self.ports[i];
        let path = format!("{DEV}/{name}");
        let kept = match io.open_node(p.id, &path) {
            Ok(()) => true,
            Err(e) => {
                log(Level::Warn, format_args!("{}: opening {path}: {e}: no physical address for it", p.key));
                false
            }
        };
        if kept && p.pa != PA_INVALID {
            io.set_pa(p.id, p.pa);
        }
        to_daemon(&mut self.clients, self.daemon, p.handle, &Msg::Node { path: &path });
        log(Level::Info, format_args!("{}: {path} on {serio} (pts {})", p.key, p.pts));
        // Configured before its creation reached us: opened by a consumer already.
        let opened = p.claimed.then_some(now);
        p.node = Some(Node { path, serio: serio.to_owned(), kept, at: now, opened });
        self.settle(now, io);
    }

    /// The system slept `slept` ms (the shell saw `CLOCK_BOOTTIME − CLOCK_MONOTONIC` grow): every
    /// port live now, with no death since the last barrier, is to die at it; the barrier waits
    /// for those deaths (§3.5). Called before any event that came after the thaw.
    pub(crate) fn resumed(&mut self, slept: Ms, now: Ms, io: &mut impl PortIo) {
        self.resumed = true;
        let mut due = 0;
        for p in &mut self.ports {
            p.due = p.gate.is_none() && p.death.is_none();
            due += u32::from(p.due);
        }
        log(Level::Info, format_args!("the system slept {slept} ms; {due} port(s) to die and register again"));
        self.settle(now, io);
    }

    /// Port `id`'s kept fd reported the adapter's state (`CEC_EVENT_STATE_CHANGE`) with physical
    /// address `pa`: a valid one set by another process while the daemon's is f.f.f.f is set back
    /// (module documentation).
    pub(crate) fn node_state(&mut self, id: u32, pa: u16, io: &mut impl PortIo) {
        let Some(i) = self.port_index(id) else {
            return;
        };
        let p = &self.ports[i];
        if p.pa == PA_INVALID && pa != PA_INVALID {
            log(
                Level::Info,
                format_args!(
                    "{}: physical address {} set from elsewhere while the display is gone; back to f.f.f.f",
                    p.key,
                    PhysAddr(pa)
                ),
            );
            io.set_pa(id, PA_INVALID);
        }
    }

    /// inotify `mask` on port `id`'s node: another process opened or closed it, or its
    /// attributes (the ACL) changed.
    pub(crate) fn node_event(&mut self, id: u32, mask: u32, now: Ms, io: &mut impl PortIo) {
        let Some(i) = self.port_index(id) else {
            return;
        };
        let p = &mut self.ports[i];
        let Some(n) = p.node.as_mut() else {
            return;
        };
        if mask & sys::IN_OPEN != 0 {
            p.consumers += 1;
            n.opened.get_or_insert(now);
        }
        if mask & (sys::IN_CLOSE_WRITE | sys::IN_CLOSE_NOWRITE) != 0 {
            p.consumers = p.consumers.saturating_sub(1);
            if p.consumers == 0 {
                p.last_close = Some(now);
            }
        }
        if mask & sys::IN_ATTRIB != 0 {
            log(Level::Debug, format_args!("{}: {} changed its attributes (ACL)", p.key, n.path));
        }
        log(Level::Debug, format_args!("{}: {} opened by {} other process(es)", p.key, n.path, p.consumers));
        self.settle(now, io);
    }

    /// seat0's state from its file (§3.2).
    pub(crate) fn seat(&mut self, active: bool, now: Ms, io: &mut impl PortIo) {
        if active == self.seat_active {
            return;
        }
        self.seat_active = active;
        log(
            Level::Info,
            format_args!("seat0 {}", if active { "has an active session" } else { "lost its active session" }),
        );
        if active {
            for i in 0..self.ports.len() {
                if let Some(g) = &mut self.ports[i].gate {
                    g.seat = false;
                    self.maybe_release(i, now, io);
                }
            }
        } else {
            self.seat_lost = Some(now);
        }
        self.settle(now, io);
    }

    /// Every deadline due at `now`: transmit bounds, orphans, gate caps, barriers.
    pub(crate) fn tick(&mut self, now: Ms, io: &mut impl PortIo) {
        let daemon = self.daemon;
        for p in &mut self.ports {
            let Some(t) = p.tx.filter(|t| now >= t.eom + TX_BOUND_MS) else {
                continue;
            };
            p.tx = None;
            self.scratch.clear();
            p.fw.tx_result(t.seq, TxStatus::Error, &mut self.scratch);
            p.to_pty(&self.scratch);
            if t.sent {
                to_daemon(&mut self.clients, daemon, p.handle, &Msg::Cancel { seq: t.seq });
            }
            log(
                Level::Warn,
                format_args!(
                    "{}: transmit {} {} for {TX_BOUND_MS} ms: failed",
                    p.key,
                    t.seq,
                    if t.sent { "unanswered by the daemon" } else { "held without a daemon" }
                ),
            );
        }
        while let Some(i) = self.ports.iter().position(|p| p.handle.is_none() && p.orphan_at.is_some_and(|t| now >= t))
        {
            self.remove_port(i, io, "not re-opened by the daemon");
        }
        for p in &mut self.ports {
            if let Some(g) = p.gate.filter(|g| now >= g.died_at + GATE_CAP_MS) {
                p.gate = None;
                io.release(p.id);
                log(
                    Level::Warn,
                    format_args!(
                        "{}: registering again after {GATE_CAP_MS} ms{}{}",
                        p.key,
                        if g.seat { " without seat0's active session (its consumers may get EACCES)" } else { "" },
                        if g.daemon { " without the daemon's answer" } else { "" },
                    ),
                );
            }
        }
        self.settle(now, io);
    }

    /// The next deadline after `now`, for `poll()`'s timeout; None: none.
    pub(crate) fn next_deadline(&self, now: Ms) -> Option<Ms> {
        let ports = self.ports.iter().flat_map(|p| {
            let tx = p.tx.map(|t| t.eom + TX_BOUND_MS);
            let orphan = p.orphan_at.filter(|_| p.handle.is_none());
            let gate = p.gate.map(|g| g.died_at + GATE_CAP_MS);
            [tx, orphan, gate]
        });
        let barriers = self.clients.iter().filter_map(|c| c.wait).map(|w| match self.verdict(w, now) {
            Verdict::Answer(_) => Some(now),
            Verdict::WaitUntil(t) => Some(t),
        });
        ports.chain(barriers).flatten().min()
    }

    /// The barrier rules of §3.5 for a `W` that arrived at `w`.
    fn verdict(&self, w: Ms, now: Ms) -> Verdict {
        let cap = w + BARRIER_CAP_MS;
        let deaths = || self.ports.iter().filter_map(|p| p.death.map(|d| (p, d)));
        // Deaths still to come: after a suspend, every port live at it (up to the cap); without
        // one seen, the other live ports when one died (a short grace).
        let pending = if self.resumed {
            self.ports.iter().any(|p| p.due).then_some(cap)
        } else if deaths().next().is_some() {
            self.ports.iter().any(|p| p.death.is_none() && p.gate.is_none()).then_some(w + BARRIER_GRACE_MS)
        } else {
            None
        };
        match pending {
            Some(t) if now < t => return Verdict::WaitUntil(t),
            Some(t) if t == cap => return Verdict::Answer(BarrierOutcome::Cap),
            _ => {}
        }
        if deaths().next().is_none() {
            return Verdict::Answer(BarrierOutcome::NoDeath);
        }
        if !deaths().any(|(_, d)| d.seat) {
            return Verdict::Answer(BarrierOutcome::NoSeat);
        }
        let mut relevant = deaths().filter(|(_, d)| d.seat && d.consumer).map(|(p, _)| p).peekable();
        if relevant.peek().is_none() {
            return Verdict::Answer(BarrierOutcome::NoConsumer);
        }
        if now >= cap {
            return Verdict::Answer(BarrierOutcome::Cap);
        }
        let mut next = cap;
        if !self.seat_active {
            let late = self.seat_lost.map_or(w, |t| t.max(w)) + BARRIER_SEAT_MS;
            if now >= late {
                return Verdict::Answer(BarrierOutcome::SeatLate);
            }
            next = next.min(late);
        }
        let (mut done, mut unopened) = (true, false);
        for p in relevant {
            match &p.node {
                Some(Node { opened: Some(t), .. }) if now < t + BARRIER_SETTLE_MS => {
                    done = false;
                    next = next.min(t + BARRIER_SETTLE_MS);
                }
                Some(Node { opened: Some(_), .. }) => {}
                Some(n) if now >= n.at + BARRIER_UNOPENED_MS => unopened = true,
                Some(n) => {
                    done = false;
                    next = next.min(n.at + BARRIER_UNOPENED_MS);
                }
                None => done = false,
            }
        }
        match (done, unopened) {
            (true, false) => Verdict::Answer(BarrierOutcome::Opened),
            (true, true) => Verdict::Answer(BarrierOutcome::NotOpened),
            (false, _) => Verdict::WaitUntil(next),
        }
    }

    /// Answers the barriers that are due, then drops the clients that are gone.
    fn settle(&mut self, now: Ms, io: &mut impl PortIo) {
        let mut answered = false;
        for ci in 0..self.clients.len() {
            let Some(w) = self.clients[ci].wait else {
                continue;
            };
            if let Verdict::Answer(outcome) = self.verdict(w, now) {
                let waited = now.saturating_sub(w);
                let c = &mut self.clients[ci];
                c.wait = None;
                c.push(0, &Msg::WaitDone { outcome, waited_ms: u16::try_from(waited).unwrap_or(u16::MAX) });
                c.close_after_flush = true;
                log(
                    Level::Info,
                    format_args!("resume barrier: {} (answered after {waited} ms)", outcome_text(outcome)),
                );
                answered = true;
            }
        }
        if answered {
            self.resumed = false;
            for p in &mut self.ports {
                p.death = None;
                p.due = false;
            }
        }
        self.reap(now, io);
    }

    fn reap(&mut self, now: Ms, io: &mut impl PortIo) {
        while let Some(ci) = self.clients.iter().position(|c| c.gone) {
            let c = self.clients.remove(ci);
            if self.daemon == Some(c.id) {
                self.daemon_gone(now, io);
            }
        }
    }

    /// The daemon hung up (or was dropped): its handles go, its gates open, ports stay. A
    /// transmit it had taken fails at once: it may be on the bus already, and sending it again
    /// would be a retry of ours (AGENTS.md rule 8); the CEC core decides. A transmit still held
    /// (never sent) stays held for the next daemon (Decision 5).
    fn daemon_gone(&mut self, now: Ms, io: &mut impl PortIo) {
        self.daemon = None;
        self.daemon_left = Some(now);
        for i in 0..self.ports.len() {
            let p = &mut self.ports[i];
            p.handle = None;
            p.orphan_at = None;
            if let Some(t) = p.tx.filter(|t| t.sent) {
                p.tx = None;
                self.scratch.clear();
                p.fw.tx_result(t.seq, TxStatus::Error, &mut self.scratch);
                p.to_pty(&self.scratch);
                log(Level::Debug, format_args!("{}: transmit {} failed: its daemon disconnected", p.key, t.seq));
            }
            if let Some(g) = &mut p.gate {
                g.daemon = false;
                self.maybe_release(i, now, io);
            }
        }
        log(Level::Info, format_args!("the daemon disconnected; keeping {} port(s)", self.ports.len()));
    }

    /// Closes every port (the holder stops).
    pub(crate) fn shutdown(&mut self, io: &mut impl PortIo) {
        while !self.ports.is_empty() {
            self.remove_port(0, io, "the holder stops");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The I/O shell.

/// A reader's gate: open, or the port is closing.
struct ReaderGate {
    open: bool,
    closing: bool,
}

type ReaderCtl = (Mutex<ReaderGate>, Condvar);

fn lock(ctl: &ReaderCtl) -> MutexGuard<'_, ReaderGate> {
    ctl.0.lock().unwrap_or_else(|e| e.into_inner())
}

/// A port's kept `/dev/cecN`.
struct KeptNode {
    file: Arc<File>,
    watch: Watch,
    /// Tags its watcher's datagrams: one from an earlier node of the port is dropped.
    serial: u32,
}

/// One port's threads and fds.
struct PortRes {
    master: File,
    ctl: Arc<ReaderCtl>,
    pa: PaWorker,
    node: Option<KeptNode>,
}

impl Drop for PortRes {
    /// `closing` before the master closes: the hang-up ends the reader's `read()`, and the reader
    /// then ends instead of reporting a death. The PA worker isn't waited for: its ioctl may wait
    /// for this thread's answers.
    fn drop(&mut self) {
        lock(&self.ctl).closing = true;
        self.ctl.1.notify_one();
    }
}

/// The reader thread of port `id`: `read()` on the slave while its gate is open; each return is
/// a death, reported to the main thread as a datagram with the id, after which the gate is closed.
fn reader(slave: File, ctl: Arc<ReaderCtl>, wake: UnixDatagram, id: u32) {
    let mut buf = [0; 16];
    loop {
        {
            let mut g = lock(&ctl);
            while !g.open && !g.closing {
                g = ctl.1.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            // R9: checked after every wait, right before the read.
            if g.closing {
                return;
            }
        }
        let r = (&slave).read(&mut buf);
        {
            let mut g = lock(&ctl);
            if g.closing {
                return;
            }
            g.open = false;
        }
        if let Err(e) = r {
            log(Level::Warn, format_args!("port {id}: serport read: {e}"));
        }
        if wake.send(&id.to_ne_bytes()).is_err() {
            return;
        }
    }
}

/// The watcher of port `id`'s kept fd (module documentation): each state change as a datagram
/// ([`state_datagram`]) until the adapter goes. Holds `node` until then: a few µs after the death
/// closed the port's reference, as its poll returns `POLLHUP` at the unregistration.
fn node_watcher(node: Arc<File>, wake: UnixDatagram, id: u32, serial: u32) {
    let mut fds = [PollFd::new_pri(node.as_raw_fd())];
    loop {
        loop {
            match sys::cec_dqevent(&node) {
                Ok(Some(ev)) if ev.event == sys::CEC_EVENT_STATE_CHANGE => {
                    if wake.send(&state_datagram(id, serial, ev.phys_addr)).is_err() {
                        return;
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                // ENODEV: the adapter has gone.
                Err(_) => return,
            }
        }
        match sys::poll_fds(&mut fds, None) {
            Ok(_) if fds[0].hangup() => return,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                log(Level::Warn, format_args!("port {id}: poll of its node: {e}: not watched any more"));
                return;
            }
        }
    }
}

/// A node watcher's datagram on the wake socket: the port id, the node's serial and the physical
/// address of a state change; a reader's is the port id alone.
fn state_datagram(id: u32, serial: u32, pa: u16) -> [u8; 10] {
    let mut d = [0; 10];
    d[..4].copy_from_slice(&id.to_ne_bytes());
    d[4..8].copy_from_slice(&serial.to_ne_bytes());
    d[8..].copy_from_slice(&pa.to_ne_bytes());
    d
}

struct Shell {
    ports: HashMap<u32, PortRes>,
    inotify: Inotify,
    node_watches: HashMap<Watch, u32>,
    /// The readers' and node watchers' end of the wake socket.
    wake: UnixDatagram,
    /// The last [`KeptNode::serial`].
    serial: u32,
}

impl PortIo for Shell {
    fn create(&mut self, id: u32, key: &str) -> io::Result<(u32, (u8, u8))> {
        let pty = Pty::open()?;
        let tag = pty.attach_pulse8()?;
        let Pty { master, slave, index } = pty;
        let pa = PaWorker::new(key.to_owned())?;
        let ctl = Arc::new((Mutex::new(ReaderGate { open: true, closing: false }), Condvar::new()));
        let (c, wake) = (Arc::clone(&ctl), self.wake.try_clone()?);
        sys::spawn_signals_blocked(format!("port {index}"), move || reader(slave, c, wake, id))?;
        self.ports.insert(id, PortRes { master, ctl, pa, node: None });
        Ok((index, tag))
    }

    fn close(&mut self, id: u32) {
        self.close_node(id);
        self.ports.remove(&id);
    }

    fn release(&mut self, id: u32) {
        if let Some(res) = self.ports.get(&id) {
            lock(&res.ctl).open = true;
            res.ctl.1.notify_one();
        }
    }

    fn open_node(&mut self, id: u32, path: &str) -> io::Result<()> {
        let res = self.ports.get_mut(&id).ok_or(io::ErrorKind::NotFound)?;
        let node = sys::open_cec(Path::new(path))?;
        let mask = sys::IN_OPEN | sys::IN_CLOSE_WRITE | sys::IN_CLOSE_NOWRITE | sys::IN_ATTRIB;
        let w = self.inotify.add_watch(Path::new(path), mask)?;
        self.node_watches.insert(w, id);
        self.serial = self.serial.wrapping_add(1);
        let (file, serial) = (Arc::new(node), self.serial);
        let watched = self.wake.try_clone().and_then(|wake| {
            let f = Arc::clone(&file);
            sys::spawn_signals_blocked(format!("node {id}"), move || node_watcher(f, wake, id, serial))
        });
        if let Err(e) = watched {
            log(Level::Warn, format_args!("port {id}: watching {path}: {e}: its PA is not kept truthful"));
        }
        res.node = Some(KeptNode { file, watch: w, serial });
        Ok(())
    }

    fn close_node(&mut self, id: u32) {
        let Some(res) = self.ports.get_mut(&id) else {
            return;
        };
        if let Some(KeptNode { file, watch, .. }) = res.node.take() {
            // Before the close, so that the holder's own close isn't an event.
            if let Err(e) = self.inotify.rm_watch(watch) {
                log(Level::Debug, format_args!("port {id}: inotify_rm_watch: {e}"));
            }
            self.node_watches.remove(&watch);
            res.pa.forget();
            drop(file);
        }
    }

    fn set_pa(&mut self, id: u32, pa: u16) {
        if let Some(PortRes { pa: worker, node: Some(node), .. }) = self.ports.get(&id) {
            worker.set(Arc::clone(&node.file), pa);
        }
    }
}

fn read_seat0() -> bool {
    fs::read_to_string(Path::new(SEATS).join(SEAT0)).is_ok_and(|s| seat_active(&s))
}

/// The serio tag and the serio port's name of `/sys/bus/cec/devices/<name>`.
fn node_info(name: &str) -> Option<((u8, u8), String)> {
    let tag = pulse8::node_serio_tag(Path::new(SYS_CEC), name)?;
    let dev = fs::canonicalize(Path::new(SYS_CEC).join(name)).ok()?;
    let serio = dev.parent()?.file_name()?.to_string_lossy().into_owned();
    Some((tag, serio))
}

fn node_seen(core: &mut Core, shell: &mut Shell, name: &str, now: Ms) {
    if let Some((tag, serio)) = node_info(name) {
        core.node_created(name, tag, &serio, now, shell);
    }
}

/// The holder's socket: its directory 0700 if missing, a stale socket replaced, the socket
/// 0600 and non-blocking.
fn listen(path: &Path) -> io::Result<UnixListener> {
    if let Some(dir) = path.parent() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let l = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    l.set_nonblocking(true)?;
    Ok(l)
}

fn ms(t0: Instant) -> Ms {
    u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// `nvidia-dp-cecd hold`: serves the holder socket at `path` until SIGTERM or SIGINT; returns
/// the exit code.
pub(crate) fn main(path: &Path) -> u8 {
    if !sys::is_root() {
        log(Level::Err, format_args!("hold must run as root (CAP_SYS_ADMIN for serport)"));
        return exit::PERMANENT;
    }
    if let Err(e) = sys::on_terminate() {
        log(Level::Err, format_args!("sigaction: {e}"));
        return exit::FAILURE;
    }
    let setup = || -> io::Result<(UnixListener, Shell, UnixDatagram, Watch)> {
        let listener = listen(path).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
        let inotify = Inotify::new()?;
        let dev = inotify.add_watch(Path::new(DEV), sys::IN_CREATE | sys::IN_ONLYDIR)?;
        let (wake_main, wake) = UnixDatagram::pair()?;
        wake_main.set_nonblocking(true)?;
        let shell = Shell { ports: HashMap::new(), inotify, node_watches: HashMap::new(), wake, serial: 0 };
        Ok((listener, shell, wake_main, dev))
    };
    let (listener, mut shell, wake, dev) = match setup() {
        Ok(s) => s,
        Err(e) => {
            log(Level::Err, format_args!("hold: {e}"));
            return exit::FAILURE;
        }
    };
    let seats = sys::IN_MOVED_TO | sys::IN_CLOSE_WRITE | sys::IN_DELETE | sys::IN_ONLYDIR;
    let seats = match shell.inotify.add_watch(Path::new(SEATS), seats) {
        Ok(w) => Some(w),
        Err(e) => {
            log(Level::Info, format_args!("{SEATS}: {e}: no logind seats, so no seat gate"));
            None
        }
    };
    let t0 = Instant::now();
    let mut core = Core::new(BUILD_ID, read_seat0());
    if let Err(e) = sys::sd_notify("READY=1") {
        log(Level::Warn, format_args!("sd_notify: {e}"));
    }
    log(
        Level::Info,
        format_args!("{} on {}", version_line("holder", VERSION_MAJOR, VERSION_MINOR, &BUILD_ID), path.display()),
    );
    let code = serve(&mut core, &mut shell, &listener, &wake, dev, seats, t0);
    // Best effort: systemd also sees the exit.
    let _ = sys::sd_notify("STOPPING=1");
    core.shutdown(&mut shell);
    if let Err(e) = fs::remove_file(path) {
        log(Level::Debug, format_args!("{}: {e}", path.display()));
    }
    code
}

/// The main loop (§2.2).
fn serve(
    core: &mut Core,
    shell: &mut Shell,
    listener: &UnixListener,
    wake: &UnixDatagram,
    dev: Watch,
    seats: Option<Watch>,
    t0: Instant,
) -> u8 {
    let mut conns: Vec<(u32, UnixStream)> = Vec::new();
    let mut fds: Vec<PollFd> = Vec::new();
    let mut port_ids: Vec<u32> = Vec::new();
    let mut buf = [0; 512];
    let mut boot_offset = sys::boot_offset_ms();
    while !sys::terminated() {
        let now = ms(t0);
        fds.clear();
        port_ids.clear();
        fds.push(PollFd::new(listener.as_raw_fd(), false));
        fds.push(PollFd::new(wake.as_raw_fd(), false));
        fds.push(PollFd::new(shell.inotify.fd(), false));
        fds.extend(conns.iter().map(|(id, s)| PollFd::new(s.as_raw_fd(), core.client_wants_write(*id))));
        for (&id, res) in &shell.ports {
            port_ids.push(id);
            fds.push(PollFd::new(res.master.as_raw_fd(), core.pty_wants_write(id)));
        }
        let timeout = core.next_deadline(now).map(|t| Duration::from_millis(t.saturating_sub(now)));
        match sys::poll_fds(&mut fds, timeout) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                log(Level::Err, format_args!("poll: {e}"));
                return exit::FAILURE;
            }
        }
        let now = ms(t0);
        // A suspend first: the barrier must know of it before any event after the thaw.
        let offset = sys::boot_offset_ms();
        if let Some(slept) = sys::slept_ms(boot_offset, offset) {
            core.resumed(slept, now, shell);
        }
        boot_offset = offset;
        // Deaths and node states next, in their order: a port's new set-up commands come after
        // its death.
        if fds[1].readable() {
            let mut b = [0; 16];
            while let Ok(n) = wake.recv(&mut b) {
                let id = u32::from_ne_bytes([b[0], b[1], b[2], b[3]]);
                match n {
                    4 => core.port_died(id, now, shell),
                    10 => {
                        let serial = u32::from_ne_bytes([b[4], b[5], b[6], b[7]]);
                        let current = shell.ports.get(&id).and_then(|r| r.node.as_ref()).map(|n| n.serial);
                        if current == Some(serial) {
                            core.node_state(id, u16::from_ne_bytes([b[8], b[9]]), shell);
                        }
                    }
                    _ => {}
                }
            }
        }
        if fds[2].readable() {
            handle_inotify(core, shell, dev, seats, now);
        }
        let first_port = 3 + conns.len();
        for (k, &id) in port_ids.iter().enumerate() {
            if !fds[first_port + k].readable() {
                continue;
            }
            loop {
                let r = match shell.ports.get(&id) {
                    Some(res) => (&res.master).read(&mut buf),
                    None => break,
                };
                match r {
                    Ok(0) => break,
                    Ok(n) => core.pty_input(id, &buf[..n], now, shell),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    // EAGAIN.
                    Err(_) => break,
                }
            }
        }
        for (k, (id, s)) in conns.iter().enumerate() {
            let f = &fds[3 + k];
            if f.readable() || f.hangup() {
                core.client_read(*id, &mut &*s, now, shell);
            }
        }
        if fds[0].readable() {
            loop {
                match listener.accept() {
                    Ok((s, _)) => match s.set_nonblocking(true) {
                        Ok(()) => conns.push((core.accept(), s)),
                        Err(e) => log(Level::Warn, format_args!("accept: {e}")),
                    },
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        log(Level::Warn, format_args!("accept: {e}"));
                        break;
                    }
                }
            }
        }
        core.tick(now, shell);
        for (id, s) in &conns {
            if core.client_wants_write(*id) {
                core.client_flush(*id, &mut &*s, now, shell);
            }
        }
        for (&id, res) in &shell.ports {
            if core.pty_wants_write(id) {
                core.pty_flush(id, &mut &res.master);
            }
        }
        conns.retain(|(id, _)| core.has_client(*id));
    }
    log(Level::Info, format_args!("stopping: closing every port removes its /dev/cecN"));
    exit::STOPPED
}

/// The inotify events that are queued.
fn handle_inotify(core: &mut Core, shell: &mut Shell, dev: Watch, seats: Option<Watch>, now: Ms) {
    let events: Vec<(Watch, u32, String)> = match shell.inotify.read() {
        Ok(ev) => ev.map(|e| (e.watch, e.mask, e.name.to_string_lossy().into_owned())).collect(),
        Err(e) => {
            log(Level::Warn, format_args!("inotify: {e}"));
            return;
        }
    };
    for (w, mask, name) in events {
        if mask & sys::IN_Q_OVERFLOW != 0 {
            log(Level::Warn, format_args!("inotify queue overflow: looking for new nodes and seat0 again"));
            if let Ok(dir) = fs::read_dir(SYS_CEC) {
                for e in dir.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if is_cec_name(&name) && Path::new(DEV).join(&name).exists() {
                        node_seen(core, shell, &name, now);
                    }
                }
            }
            core.seat(read_seat0(), now, shell);
        } else if w == dev {
            if mask & sys::IN_CREATE != 0 && is_cec_name(&name) {
                node_seen(core, shell, &name, now);
            } else if mask & sys::IN_IGNORED != 0 {
                log(Level::Warn, format_args!("{DEV}: watch removed: no new nodes are seen"));
            }
        } else if Some(w) == seats {
            if name == SEAT0 {
                core.seat(read_seat0(), now, shell);
            }
        } else if let Some(&id) = shell.node_watches.get(&w) {
            core.node_event(id, mask, now, shell);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The one-shot clients.

/// Why a one-shot client got no usable answer.
enum Fail {
    /// No holder answered (or it hung up): `status` exits 4.
    NoAnswer(String),
    /// The holder broke the protocol: `status` exits 1.
    Protocol(String),
}

/// A blocking client connection whose every read ends at one deadline.
struct OneShot {
    sock: UnixStream,
    inbuf: InBuf,
    deadline: Instant,
}

impl OneShot {
    /// Connects to [`SOCKET_PATH`] and sends the hello for `role` and `then`.
    fn connect(role: Role, then: &[Msg<'_>], deadline: Instant) -> io::Result<Self> {
        let sock = UnixStream::connect(SOCKET_PATH)?;
        let mut c = OneShot { sock, inbuf: InBuf::new(), deadline };
        let mut msgs = vec![Msg::Hello { major: VERSION_MAJOR, minor: VERSION_MINOR, role }];
        msgs.extend_from_slice(then);
        c.send(&msgs)?;
        Ok(c)
    }

    fn send(&mut self, msgs: &[Msg<'_>]) -> io::Result<()> {
        let mut out = OutBuf::new(SOCKET_CAP);
        for m in msgs {
            m.encode(0, &mut out).map_err(|_| io::Error::other("message over the cap"))?;
        }
        let left = self.deadline.saturating_duration_since(Instant::now());
        self.sock.set_write_timeout(Some(left.max(Duration::from_millis(1))))?;
        out.flush(&mut &self.sock)?;
        if out.is_empty() {
            Ok(())
        } else {
            Err(io::ErrorKind::TimedOut.into())
        }
    }

    /// The next message, which `f` turns into the answer; None from `f`: an unexpected message.
    fn next<R>(&mut self, f: impl FnOnce(Msg<'_>) -> Option<R>) -> Result<R, Fail> {
        loop {
            match self.inbuf.next_frame() {
                Ok(Some(frame)) => match decode(frame, Dir::FromHolder) {
                    Ok(m) => return f(m).ok_or_else(|| Fail::Protocol(format!("unexpected {m:?}"))),
                    Err(ProtoError::UnknownKind(_)) => continue,
                    Err(e) => return Err(Fail::Protocol(format!("{e:?}"))),
                },
                Ok(None) => {}
                Err(e) => return Err(Fail::Protocol(format!("{e:?}"))),
            }
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Fail::NoAnswer(format!("no answer within {} s", CLIENT_WAIT.as_secs())));
            }
            self.sock.set_read_timeout(Some(left)).map_err(|e| Fail::NoAnswer(e.to_string()))?;
            match self.inbuf.fill(&mut &self.sock) {
                Ok(true) => {}
                Ok(false) => return Err(Fail::NoAnswer("the holder hung up".to_owned())),
                Err(e) => return Err(Fail::NoAnswer(e.to_string())),
            }
        }
    }

    /// The holder's hello reply: major, minor, build id.
    fn hello_reply(&mut self) -> Result<(u8, u8, [u8; 8]), Fail> {
        self.next(|m| match m {
            Msg::HelloReply { major, minor, build_id } => Some((major, minor, build_id)),
            _ => None,
        })
    }
}

/// `nvidia-dp-cecd resume-barrier` (§3.5): connects to the holder as role `B`, sends `W` and
/// returns when the holder answers, after 2 s, or at once when no holder accepts the connection.
/// Always 0: the drop-in's `-` prefix aside, a barrier never fails a sleep service.
pub(crate) fn barrier() -> u8 {
    let t = Instant::now();
    let mut c = match OneShot::connect(Role::Barrier, &[Msg::Wait], t + CLIENT_WAIT) {
        Ok(c) => c,
        Err(e) => {
            log(Level::Info, format_args!("resume barrier: no holder at {SOCKET_PATH} ({e}): not waiting"));
            return 0;
        }
    };
    let answer = c.hello_reply().and_then(|(major, minor, _)| {
        if major != VERSION_MAJOR {
            return Err(Fail::Protocol(format!("the holder speaks protocol {major}.{minor}")));
        }
        c.next(|m| match m {
            Msg::WaitDone { outcome, waited_ms } => Some((outcome, waited_ms)),
            _ => None,
        })
    });
    match answer {
        Ok((outcome, waited)) => log(
            Level::Info,
            format_args!(
                "resume barrier: {} (the holder waited {waited} ms, {} ms in all)",
                outcome_text(outcome),
                t.elapsed().as_millis()
            ),
        ),
        Err(Fail::NoAnswer(e) | Fail::Protocol(e)) => {
            log(Level::Warn, format_args!("resume barrier: {e}: not waiting longer"))
        }
    }
    0
}

/// `nvidia-dp-cecd status`: connects as role `S`, prints the running holder's and this binary's
/// version lines, then sends `Q` and prints the holder's answer, one line per port. 0; 4 when no
/// holder answers (§7.3); 3 after the version lines when the majors differ; 1 when the holder
/// breaks the protocol or stdout fails.
pub(crate) fn status() -> u8 {
    let fail = |f: Fail| match f {
        Fail::NoAnswer(e) => {
            log(Level::Err, format_args!("status: {e}"));
            exit::TRANSIENT
        }
        Fail::Protocol(e) => {
            log(Level::Err, format_args!("status: protocol error: {e}"));
            exit::FAILURE
        }
    };
    let mut c = match OneShot::connect(Role::Status, &[], Instant::now() + CLIENT_WAIT) {
        Ok(c) => c,
        Err(e) => return fail(Fail::NoAnswer(format!("no holder at {SOCKET_PATH}: {e}"))),
    };
    let (major, minor, build_id) = match c.hello_reply() {
        Ok(r) => r,
        Err(f) => return fail(f),
    };
    let mut out = io::stdout().lock();
    let mut print = |line: &str| {
        writeln!(out, "{line}").map_err(|e| {
            log(Level::Err, format_args!("stdout: {e}"));
            exit::FAILURE
        })
    };
    let printed = print(&version_line("holder", major, minor, &build_id))
        .and_then(|()| print(&version_line("binary", VERSION_MAJOR, VERSION_MINOR, &BUILD_ID)));
    if let Err(code) = printed {
        return code;
    }
    if major != VERSION_MAJOR {
        log(
            Level::Err,
            format_args!(
                "the running holder speaks protocol {major}.{minor}, this binary {VERSION_MAJOR}.{VERSION_MINOR}: restart nvidia-dp-cec-holder.service"
            ),
        );
        return exit::PROTOCOL;
    }
    if let Err(e) = c.send(&[Msg::Query]) {
        return fail(Fail::NoAnswer(e.to_string()));
    }
    loop {
        match c.next(|m| match m {
            Msg::Status { text } => Some(text.to_owned()),
            _ => None,
        }) {
            Ok(line) if line.is_empty() => break,
            Ok(line) => {
                if let Err(code) = print(&line) {
                    return code;
                }
            }
            Err(f) => return fail(f),
        }
    }
    0
}
