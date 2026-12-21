// SPDX-License-Identifier: GPL-2.0-or-later
//! The port holder's state core (`daemon/src/holder.rs`; `docs/development.md`, "The holder"
//! and "Suspend and resume"), driven with a recording `PortIo`, the clock
//! in ms, encoded socket messages and Pulse-Eight command bytes: the hello, handles and `F`
//! (R4), the 1.0 s bound with `K`, the hold while a daemon is expected (Decision 5), `K` for a
//! replaced transmit, `K` before `D` at a death (R7), the kept fd's lifecycle, the seat gate
//! (R3) and the daemon gate with its generations (§3.3, Revision 1's races), a close during a
//! gate (R9), orphans, every barrier row, the status lines, no deadline at idle (R8); a
//! consumer known by its configuration (D55); the barrier's grace for a live port's death.

use std::io;
use std::iter;

use crate::holder::{
    cecd_running, cecd_version, is_cec_name, seat_active, version_line, Core, Ms, PortIo, BARRIER_CAP_MS, BARRIER_GRACE_MS,
    BARRIER_SEAT_MS, BARRIER_UNCONFIGURED_MS, GATE_CAP_MS, ORPHAN_GRACE_MS, TX_BOUND_MS,
};
use crate::holder_proto::{
    decode, BarrierOutcome, Dir, Frame, Msg, OutBuf, Role, TxStatus, SOCKET_CAP, VERSION_MAJOR, VERSION_MINOR,
};
use crate::sys;

const KEY: &str = "0000:01:00.0/0x100";
const KEY2: &str = "0000:01:00.0/0x200";
const BUILD: [u8; 8] = [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef];
/// A 2-byte frame, `<Give Device Power Status>` from 4 to 0.
const FRAME: [u8; 2] = [0x40, 0x8f];

/// Pulse-Eight result codes on the pty.
const TX_OK: u8 = 0x10;
const TX_LINE: u8 = 0x11;
/// Pulse-Eight commands: `SET_ACK_MASK`, `SET_CONTROLLED`.
const SET_ACK_MASK: u8 = 0x0a;
const SET_CONTROLLED: u8 = 0x18;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    Create(u32, String),
    Close(u32),
    Release(u32),
    OpenNode(u32, String),
    CloseNode(u32),
    SetPa(u32, u16),
}
use Call::*;

#[derive(Default)]
struct FakeIo {
    calls: Vec<Call>,
    fail_create: Option<i32>,
}

/// Port `id`'s pts is `id + 2`.
fn tag(id: u32) -> (u8, u8) {
    sys::serio_tag(id + 2).unwrap()
}

impl PortIo for FakeIo {
    fn create(&mut self, id: u32, key: &str) -> io::Result<(u32, (u8, u8))> {
        self.calls.push(Create(id, key.to_owned()));
        match self.fail_create {
            Some(e) => Err(io::Error::from_raw_os_error(e)),
            None => Ok((id + 2, tag(id))),
        }
    }

    fn close(&mut self, id: u32) {
        self.calls.push(Close(id));
    }

    fn release(&mut self, id: u32) {
        self.calls.push(Release(id));
    }

    fn open_node(&mut self, id: u32, path: &str) -> io::Result<()> {
        self.calls.push(OpenNode(id, path.to_owned()));
        Ok(())
    }

    fn close_node(&mut self, id: u32) {
        self.calls.push(CloseNode(id));
    }

    fn set_pa(&mut self, id: u32, pa: u16) {
        self.calls.push(SetPa(id, pa));
    }
}

fn encode(port: u8, m: Msg<'_>) -> Vec<u8> {
    let mut o = OutBuf::new(SOCKET_CAP);
    m.encode(port, &mut o).unwrap();
    let mut v = Vec::new();
    o.flush(&mut v).unwrap();
    v
}

/// The holder's messages in `b`, with their ports.
fn msgs(b: &[u8]) -> Vec<(u8, Msg<'_>)> {
    let mut v = Vec::new();
    let mut rest = b;
    while !rest.is_empty() {
        let len = usize::from(u16::from_le_bytes([rest[0], rest[1]]));
        let f = &rest[2..2 + len];
        v.push((f[1], decode(Frame { kind: f[0], port: f[1], payload: &f[2..] }, Dir::FromHolder).unwrap()));
        rest = &rest[2 + len..];
    }
    v
}

/// One Pulse-Eight command as the driver sends it.
fn cmd(code: u8, args: &[u8]) -> Vec<u8> {
    let mut v = vec![0xff];
    for &b in iter::once(&code).chain(args) {
        if b >= 0xfd {
            v.extend([0xfd, b - 3]);
        } else {
            v.push(b);
        }
    }
    v.push(0xfe);
    v
}

/// The driver's commands for one transmit of `frame`.
fn tx(frame: &[u8], bcast: bool) -> Vec<u8> {
    let mut v = cmd(0x0d, &[4]);
    v.extend(cmd(0x0e, &[u8::from(bcast)]));
    for (i, &b) in frame.iter().enumerate() {
        v.extend(cmd(if i + 1 == frame.len() { 0x0c } else { 0x0b }, &[b]));
    }
    v
}

/// The transmit results among the holder's answers on the pty.
fn results(pty: &[u8]) -> Vec<u8> {
    pty.split(|&b| b == 0xfe)
        .filter_map(|m| m.strip_prefix(&[0xff]))
        .filter(|m| m.len() == 1 && (0x10..=0x12).contains(&m[0]))
        .map(|m| m[0])
        .collect()
}

struct H {
    core: Core,
    io: FakeIo,
    now: Ms,
}

impl H {
    fn new(seat: bool) -> Self {
        H { core: Core::new(BUILD, seat), io: FakeIo::default(), now: 0 }
    }

    /// The clock moves to `t` and every deadline due runs.
    fn at(&mut self, t: Ms) {
        assert!(t >= self.now);
        self.now = t;
        self.core.tick(t, &mut self.io);
    }

    fn send(&mut self, c: u32, port: u8, m: Msg<'_>) {
        let b = encode(port, m);
        self.core.client_read(c, &mut &b[..], self.now, &mut self.io);
    }

    fn hangup(&mut self, c: u32) {
        self.core.client_read(c, &mut io::empty(), self.now, &mut self.io);
        assert!(!self.core.has_client(c));
    }

    /// What the holder sent to `c` since the last call.
    fn out(&mut self, c: u32) -> Vec<u8> {
        let mut v = Vec::new();
        self.core.client_flush(c, &mut v, self.now, &mut self.io);
        v
    }

    /// A client that said hello as `role`; the reply is checked and drained.
    fn client(&mut self, role: Role) -> u32 {
        let c = self.core.accept();
        self.send(c, 0, Msg::Hello { major: VERSION_MAJOR, minor: VERSION_MINOR, role });
        let b = self.out(c);
        assert_eq!(msgs(&b), [(0, Msg::HelloReply { major: VERSION_MAJOR, minor: VERSION_MINOR, build_id: BUILD })]);
        c
    }

    fn pty(&mut self, id: u32) -> Vec<u8> {
        let mut v = Vec::new();
        self.core.pty_flush(id, &mut v);
        v
    }

    fn driver(&mut self, id: u32, bytes: &[u8]) {
        self.core.pty_input(id, bytes, self.now, &mut self.io);
    }

    fn died(&mut self, id: u32) {
        self.core.port_died(id, self.now, &mut self.io);
    }

    fn node(&mut self, id: u32, name: &str) {
        self.core.node_created(name, tag(id), "serio1", self.now, &mut self.io);
    }

    /// A consumer configures port `id`'s adapter: `SET_CONTROLLED` 1.
    fn claim(&mut self, id: u32) {
        self.driver(id, &cmd(SET_CONTROLLED, &[1]));
    }

    fn seat(&mut self, active: bool) {
        self.core.seat(active, self.now, &mut self.io);
    }

    fn calls(&mut self) -> Vec<Call> {
        std::mem::take(&mut self.io.calls)
    }

    /// A daemon with `KEY` open as port 1 on handle 1; everything so far drained.
    fn with_daemon(seat: bool) -> (H, u32) {
        let mut h = H::new(seat);
        let d = h.client(Role::Daemon);
        h.send(d, 1, Msg::Open { key: KEY });
        assert_eq!(msgs(&h.out(d)), [(1, Msg::Attached { existing: false })]);
        assert_eq!(h.calls(), [Create(1, KEY.to_owned())]);
        (h, d)
    }

    /// Port 1 kept after its daemon hung up at time 0.
    fn detached(seat: bool) -> H {
        let (mut h, d) = H::with_daemon(seat);
        h.hangup(d);
        h
    }

    /// Ports 1 (`KEY`, `/dev/cec0`) and 2 (`KEY2`, `/dev/cec1`) kept after their daemon hung up
    /// at time 0, seat0 active; port 2's adapter configured by a consumer.
    fn two_detached() -> H {
        let (mut h, d) = H::with_daemon(true);
        h.send(d, 2, Msg::Open { key: KEY2 });
        h.hangup(d);
        h.node(1, "cec0");
        h.node(2, "cec1");
        h.claim(2);
        h.calls();
        h
    }

    /// A transmit of `FRAME` from the driver on port 1; its command answers drained.
    fn transmit(&mut self) {
        self.driver(1, &tx(&FRAME, false));
        let pty = self.pty(1);
        assert!(results(&pty).is_empty());
    }
}

#[test]
fn version_line_format() {
    assert_eq!(version_line("holder", 1, 0, &BUILD), "holder protocol 1.0 build 0123456789abcdef");
    assert_eq!(version_line("binary", 2, 13, &[0; 8]), "binary protocol 2.13 build 0000000000000000");
}

#[test]
fn seat_file_and_node_names() {
    assert!(seat_active("IS_SEAT0=1\nCAN_GRAPHICAL=1\nACTIVE=c2\nACTIVE_UID=1000\nSESSIONS=c2\n"));
    assert!(!seat_active("IS_SEAT0=1\nCAN_GRAPHICAL=1\nSESSIONS=c2\n"));
    assert!(!seat_active("ACTIVE=\n"));
    assert!(is_cec_name("cec0") && is_cec_name("cec12"));
    assert!(!is_cec_name("cec") && !is_cec_name("cec0x") && !is_cec_name("ttyS0") && !is_cec_name("cec-0"));
}

#[test]
fn major_mismatch_gets_the_reply_then_the_close() {
    let mut h = H::new(true);
    let c = h.core.accept();
    h.send(c, 0, Msg::Hello { major: VERSION_MAJOR + 1, minor: 0, role: Role::Status });
    h.send(c, 0, Msg::Query);
    let b = h.out(c);
    assert_eq!(msgs(&b), [(0, Msg::HelloReply { major: VERSION_MAJOR, minor: VERSION_MINOR, build_id: BUILD })]);
    assert!(!h.core.has_client(c));
}

#[test]
fn second_daemon_is_refused_and_a_message_before_the_hello_is_an_error() {
    let mut h = H::new(true);
    let d = h.client(Role::Daemon);
    let d2 = h.core.accept();
    h.send(d2, 0, Msg::Hello { major: VERSION_MAJOR, minor: VERSION_MINOR, role: Role::Daemon });
    assert!(!h.core.has_client(d2));
    assert!(h.core.has_client(d));
    let c = h.core.accept();
    h.send(c, 0, Msg::Query);
    assert!(!h.core.has_client(c));
}

#[test]
fn only_the_daemon_stops_the_holder() {
    let (mut h, d) = H::with_daemon(true);
    let s = h.client(Role::Status);
    h.send(s, 0, Msg::Stop);
    assert!(!h.core.has_client(s), "S from a status client is a protocol error");
    assert!(!h.core.stopping());
    h.send(d, 1, Msg::Close);
    h.send(d, 0, Msg::Stop);
    assert!(h.core.stopping());
}

#[test]
fn failed_create_answers_f_and_frees_the_handle() {
    let (mut h, d) = H::with_daemon(true);
    h.io.fail_create = Some(13);
    h.send(d, 2, Msg::Open { key: KEY2 });
    assert_eq!(msgs(&h.out(d)), [(2, Msg::OpenFailed { errno: 13 })]);
    // Sent before the daemon read the F: dropped, not an error.
    h.send(d, 2, Msg::PhysAddr { pa: 0x1000 });
    assert!(h.core.has_client(d));
    h.io.fail_create = None;
    h.send(d, 2, Msg::Open { key: KEY2 });
    assert_eq!(msgs(&h.out(d)), [(2, Msg::Attached { existing: false })]);
    assert_eq!(h.calls(), [Create(2, KEY2.to_owned()), Create(3, KEY2.to_owned())]);
}

#[test]
fn handle_zero_or_in_use_drops_the_daemon_and_keeps_the_ports() {
    let (mut h, d) = H::with_daemon(true);
    h.send(d, 1, Msg::Open { key: KEY2 });
    assert!(!h.core.has_client(d));
    let d = h.client(Role::Daemon);
    h.send(d, 0, Msg::Open { key: KEY2 });
    assert!(!h.core.has_client(d));
    assert_eq!(h.calls(), []);
}

#[test]
fn transmit_round_trip_and_late_result() {
    let (mut h, d) = H::with_daemon(true);
    h.transmit();
    assert_eq!(msgs(&h.out(d)), [(1, Msg::Transmit { seq: 1, bcast: false, frame: &FRAME })]);
    h.at(200);
    h.send(d, 1, Msg::TxResult { seq: 1, status: TxStatus::Ok });
    assert_eq!(results(&h.pty(1)), [TX_OK]);
    h.send(d, 1, Msg::TxResult { seq: 1, status: TxStatus::Ok });
    assert_eq!(results(&h.pty(1)), []);
    assert_eq!(h.core.next_deadline(h.now), None);
}

#[test]
fn bound_fails_the_transmit_and_cancels_it() {
    let (mut h, d) = H::with_daemon(true);
    h.at(100);
    h.transmit();
    h.out(d);
    assert_eq!(h.core.next_deadline(h.now), Some(100 + TX_BOUND_MS));
    h.at(100 + TX_BOUND_MS - 1);
    assert_eq!(results(&h.pty(1)), []);
    h.at(100 + TX_BOUND_MS);
    assert_eq!(results(&h.pty(1)), [TX_LINE]);
    assert_eq!(msgs(&h.out(d)), [(1, Msg::Cancel { seq: 1 })]);
    h.send(d, 1, Msg::TxResult { seq: 1, status: TxStatus::Ok });
    assert_eq!(results(&h.pty(1)), []);
}

#[test]
fn replaced_transmit_is_cancelled() {
    let (mut h, d) = H::with_daemon(true);
    h.transmit();
    h.transmit();
    assert_eq!(
        msgs(&h.out(d)),
        [
            (1, Msg::Transmit { seq: 1, bcast: false, frame: &FRAME }),
            (1, Msg::Cancel { seq: 1 }),
            (1, Msg::Transmit { seq: 2, bcast: false, frame: &FRAME }),
        ]
    );
    h.send(d, 1, Msg::TxResult { seq: 1, status: TxStatus::Ok });
    assert_eq!(results(&h.pty(1)), []);
    h.send(d, 1, Msg::TxResult { seq: 2, status: TxStatus::Nack });
    assert_eq!(results(&h.pty(1)), [0x12]);
}

#[test]
fn transmit_is_held_for_a_daemon_expected_and_replayed_with_the_state() {
    let (mut h, d) = H::with_daemon(true);
    h.driver(1, &cmd(0x18, &[1]));
    h.driver(1, &cmd(0x0a, &[0x00, 0x10]));
    assert_eq!(msgs(&h.out(d)), [(1, Msg::Enable { on: true }), (1, Msg::AckMask { mask: 0x0010 })]);
    h.pty(1);
    h.hangup(d);
    h.at(100);
    h.transmit();
    h.at(600);
    let d = h.client(Role::Daemon);
    assert_eq!(results(&h.pty(1)), []);
    h.send(d, 7, Msg::Open { key: KEY });
    assert_eq!(
        msgs(&h.out(d)),
        [
            (7, Msg::Attached { existing: true }),
            (7, Msg::Enable { on: true }),
            (7, Msg::AckMask { mask: 0x0010 }),
            (7, Msg::Transmit { seq: 1, bcast: false, frame: &FRAME }),
        ]
    );
    h.send(d, 7, Msg::TxResult { seq: 1, status: TxStatus::Ok });
    assert_eq!(results(&h.pty(1)), [TX_OK]);
    assert_eq!(h.calls(), []);
}

#[test]
fn held_transmit_fails_at_the_bound_without_k() {
    let mut h = H::detached(true);
    h.at(100);
    h.transmit();
    h.at(100 + TX_BOUND_MS - 1);
    assert_eq!(results(&h.pty(1)), []);
    h.at(100 + TX_BOUND_MS);
    assert_eq!(results(&h.pty(1)), [TX_LINE]);
    let d = h.client(Role::Daemon);
    h.send(d, 1, Msg::Open { key: KEY });
    assert_eq!(
        msgs(&h.out(d)),
        [(1, Msg::Attached { existing: true }), (1, Msg::Enable { on: false }), (1, Msg::AckMask { mask: 0 })]
    );
}

#[test]
fn transmit_fails_at_once_without_a_daemon_expected() {
    let mut h = H::detached(true);
    h.at(10_000);
    h.driver(1, &tx(&FRAME, true));
    assert_eq!(results(&h.pty(1)), [TX_LINE]);
    assert_eq!(h.core.next_deadline(h.now), None);
}

#[test]
fn disconnect_fails_the_transmit_its_daemon_had_taken() {
    let (mut h, d) = H::with_daemon(true);
    h.transmit();
    h.out(d);
    h.at(200);
    h.hangup(d);
    // It may be on the bus already: failed, never sent again.
    assert_eq!(results(&h.pty(1)), [TX_LINE]);
    assert_eq!(h.core.next_deadline(h.now), None);
    h.at(400);
    let d = h.client(Role::Daemon);
    h.send(d, 3, Msg::Open { key: KEY });
    assert_eq!(
        msgs(&h.out(d)),
        [(3, Msg::Attached { existing: true }), (3, Msg::Enable { on: false }), (3, Msg::AckMask { mask: 0 })]
    );
    h.send(d, 3, Msg::TxResult { seq: 1, status: TxStatus::Ok });
    assert_eq!(results(&h.pty(1)), []);
}

#[test]
fn transmit_after_the_disconnect_is_held_and_given_to_the_next_daemon() {
    let (mut h, d) = H::with_daemon(true);
    h.transmit();
    h.out(d);
    h.at(200);
    h.hangup(d);
    assert_eq!(results(&h.pty(1)), [TX_LINE]);
    h.at(300);
    h.transmit();
    h.at(400);
    let d = h.client(Role::Daemon);
    h.send(d, 3, Msg::Open { key: KEY });
    let b = h.out(d);
    assert_eq!(msgs(&b).last(), Some(&(3, Msg::Transmit { seq: 2, bcast: false, frame: &FRAME })));
    h.send(d, 3, Msg::TxResult { seq: 2, status: TxStatus::Ok });
    assert_eq!(results(&h.pty(1)), [TX_OK]);
}

#[test]
fn death_cancels_before_d_closes_the_kept_fd_and_reapplies_the_pa() {
    let (mut h, d) = H::with_daemon(true);
    h.send(d, 1, Msg::PhysAddr { pa: 0x2000 });
    assert_eq!(h.calls(), []);
    h.node(1, "cec0");
    assert_eq!(h.calls(), [OpenNode(1, "/dev/cec0".to_owned()), SetPa(1, 0x2000)]);
    h.transmit();
    assert_eq!(
        msgs(&h.out(d)),
        [(1, Msg::Node { path: "/dev/cec0" }), (1, Msg::Transmit { seq: 1, bcast: false, frame: &FRAME })]
    );
    h.at(50);
    h.died(1);
    assert_eq!(msgs(&h.out(d)), [(1, Msg::Cancel { seq: 1 }), (1, Msg::Died { gen: 1 })]);
    // The daemon gate holds the reader; the old adapter's result never comes.
    assert_eq!(h.calls(), [CloseNode(1)]);
    assert_eq!(results(&h.pty(1)), []);
    h.send(d, 1, Msg::Up { gen: 1 });
    assert_eq!(h.calls(), [Release(1)]);
    h.node(1, "cec0");
    assert_eq!(h.calls(), [OpenNode(1, "/dev/cec0".to_owned()), SetPa(1, 0x2000)]);
    assert_eq!(msgs(&h.out(d)), [(1, Msg::Node { path: "/dev/cec0" })]);
    h.send(d, 1, Msg::Close);
    assert_eq!(h.calls(), [CloseNode(1), Close(1)]);
}

#[test]
fn node_is_matched_by_its_serio_tag() {
    let (mut h, _d) = H::with_daemon(true);
    h.core.node_created("cec4", tag(9), "serio9", 0, &mut h.io);
    assert_eq!(h.calls(), []);
    h.node(1, "cec3");
    assert_eq!(h.calls(), [OpenNode(1, "/dev/cec3".to_owned())]);
    h.node(1, "cec5");
    assert_eq!(h.calls(), []);
}

#[test]
fn seat_gate_only_when_seat0_was_active_before_the_freeze() {
    // Active at the death: nothing to wait for.
    let mut h = H::detached(true);
    h.died(1);
    assert_eq!(h.calls(), [Release(1)]);

    // Lost 5 s before the death: waits for the session to come back.
    let mut h = H::detached(true);
    h.at(1000);
    h.seat(false);
    h.at(6000);
    h.died(1);
    assert_eq!(h.calls(), []);
    h.at(7000);
    h.seat(true);
    assert_eq!(h.calls(), [Release(1)]);

    // Lost more than 30 s before: no wait.
    let mut h = H::detached(true);
    h.at(1000);
    h.seat(false);
    h.at(1001 + 30_000);
    h.died(1);
    assert_eq!(h.calls(), [Release(1)]);

    // Never active: no wait.
    let mut h = H::detached(false);
    h.died(1);
    assert_eq!(h.calls(), [Release(1)]);
}

#[test]
fn seat_gate_cap() {
    let mut h = H::detached(true);
    h.at(1000);
    h.seat(false);
    h.at(2000);
    h.died(1);
    assert_eq!(h.core.next_deadline(h.now), Some(2000 + GATE_CAP_MS));
    h.at(2000 + GATE_CAP_MS - 1);
    assert_eq!(h.calls(), []);
    h.at(2000 + GATE_CAP_MS);
    assert_eq!(h.calls(), [Release(1)]);
    h.seat(true);
    assert_eq!(h.calls(), []);
}

#[test]
fn daemon_gate_opens_only_on_the_current_generation() {
    let (mut h, d) = H::with_daemon(true);
    h.died(1);
    assert_eq!(msgs(&h.out(d)), [(1, Msg::Died { gen: 1 })]);
    h.send(d, 1, Msg::Up { gen: 0 });
    assert_eq!(h.calls(), []);
    // The fast resume: U right after D.
    h.send(d, 1, Msg::Up { gen: 1 });
    assert_eq!(h.calls(), [Release(1)]);
    // A death without a resume (a signal) is answered the same way.
    h.at(5000);
    h.died(1);
    assert_eq!(msgs(&h.out(d)), [(1, Msg::Died { gen: 2 })]);
    h.send(d, 1, Msg::Up { gen: 1 });
    assert_eq!(h.calls(), []);
    h.at(5003);
    h.send(d, 1, Msg::Up { gen: 2 });
    assert_eq!(h.calls(), [Release(1)]);
    h.send(d, 1, Msg::Up { gen: 2 });
    assert_eq!(h.calls(), []);
}

#[test]
fn daemon_gate_opens_when_the_daemon_leaves_and_at_its_cap() {
    let (mut h, d) = H::with_daemon(true);
    h.died(1);
    h.hangup(d);
    assert_eq!(h.calls(), [Release(1)]);

    let (mut h, _d) = H::with_daemon(true);
    h.at(100);
    h.died(1);
    h.at(100 + GATE_CAP_MS - 1);
    assert_eq!(h.calls(), []);
    h.at(100 + GATE_CAP_MS);
    assert_eq!(h.calls(), [Release(1)]);
}

#[test]
fn both_gates_must_open() {
    let (mut h, d) = H::with_daemon(true);
    h.seat(false);
    h.at(2000);
    h.died(1);
    h.send(d, 1, Msg::Up { gen: 1 });
    assert_eq!(h.calls(), []);
    h.seat(true);
    assert_eq!(h.calls(), [Release(1)]);
}

#[test]
fn death_of_a_port_not_yet_reopened_sends_d_at_the_open() {
    let mut h = H::detached(true);
    let d = h.client(Role::Daemon);
    h.died(1);
    assert_eq!(h.calls(), []);
    assert_eq!(h.out(d), []);
    h.send(d, 4, Msg::Open { key: KEY });
    assert_eq!(
        msgs(&h.out(d)),
        [
            (4, Msg::Attached { existing: true }),
            (4, Msg::Enable { on: false }),
            (4, Msg::AckMask { mask: 0 }),
            (4, Msg::Died { gen: 1 }),
        ]
    );
    h.send(d, 4, Msg::Up { gen: 1 });
    assert_eq!(h.calls(), [Release(1)]);
}

#[test]
fn close_during_a_gate_ends_the_port() {
    let (mut h, d) = H::with_daemon(true);
    h.died(1);
    h.send(d, 1, Msg::Close);
    assert_eq!(h.calls(), [Close(1)]);
    h.send(d, 1, Msg::Up { gen: 1 });
    h.at(GATE_CAP_MS);
    assert_eq!(h.calls(), []);
    assert!(h.core.has_client(d));
}

#[test]
fn orphan_is_closed_after_the_grace_only_with_a_daemon() {
    let (mut h, d) = H::with_daemon(true);
    h.send(d, 2, Msg::Open { key: KEY2 });
    h.hangup(d);
    h.calls();
    // No daemon: ports stay.
    h.at(100_000);
    assert_eq!(h.calls(), []);
    let d = h.client(Role::Daemon);
    h.at(105_000);
    h.send(d, 1, Msg::Open { key: KEY });
    h.at(100_000 + ORPHAN_GRACE_MS - 1);
    assert_eq!(h.calls(), []);
    h.at(100_000 + ORPHAN_GRACE_MS);
    assert_eq!(h.calls(), [Close(2)]);
    h.at(200_000);
    assert_eq!(h.calls(), []);
}

#[test]
fn status_lines() {
    let (mut h, d) = H::with_daemon(true);
    h.send(d, 1, Msg::PhysAddr { pa: 0x2000 });
    h.node(1, "cec0");
    h.claim(1);
    h.send(d, 2, Msg::Open { key: KEY2 });
    let s = h.client(Role::Status);
    h.send(s, 0, Msg::Query);
    let line1 = format!("{KEY} node /dev/cec0 adapter serio1 pts 3 pa 2.0.0.0 daemon attached state live claimed");
    let line2 = format!("{KEY2} node - adapter - pts 4 pa f.f.f.f daemon attached state live idle");
    assert_eq!(
        msgs(&h.out(s)),
        [(0, Msg::Status { text: &line1 }), (0, Msg::Status { text: &line2 }), (0, Msg::Status { text: "" })]
    );
    h.died(1);
    h.hangup(d);
    h.at(1000);
    h.seat(false);
    h.died(2);
    h.send(s, 0, Msg::Query);
    let line1 = format!("{KEY} node - adapter - pts 3 pa 2.0.0.0 daemon detached state live idle");
    let line2 = format!("{KEY2} node - adapter - pts 4 pa f.f.f.f daemon detached state waiting-for-seat0 idle");
    assert_eq!(
        msgs(&h.out(s)),
        [(0, Msg::Status { text: &line1 }), (0, Msg::Status { text: &line2 }), (0, Msg::Status { text: "" })]
    );
}

/// The barrier client `b`'s answer, and that the holder closes it after it.
fn answer(h: &mut H, b: u32) -> Option<(BarrierOutcome, u16)> {
    let out = h.out(b);
    let m = msgs(&out);
    match m.as_slice() {
        [] => None,
        [(0, Msg::WaitDone { outcome, waited_ms })] => {
            assert!(!h.core.has_client(b));
            Some((*outcome, *waited_ms))
        }
        other => panic!("unexpected {other:?}"),
    }
}

fn barrier(h: &mut H) -> u32 {
    let b = h.client(Role::Barrier);
    h.send(b, 0, Msg::Wait);
    b
}

/// Port 1 without a daemon, its adapter configured by a consumer, died at 1000 with seat0 active.
fn died_with_consumer() -> H {
    let mut h = H::detached(true);
    h.node(1, "cec0");
    h.claim(1);
    h.at(1000);
    h.died(1);
    assert_eq!(h.calls(), [OpenNode(1, "/dev/cec0".to_owned()), CloseNode(1), Release(1)]);
    h
}

#[test]
fn the_barrier_looks_for_a_process_named_cecd() {
    let proc = std::env::temp_dir().join(format!("nvdpcec-test-proc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&proc);
    let task = |pid: &str, comm: &[u8]| {
        std::fs::create_dir_all(proc.join(pid)).unwrap();
        std::fs::write(proc.join(pid).join("comm"), comm).unwrap();
    };
    assert!(!cecd_running(&proc), "no /proc");
    task("1", b"systemd\n");
    task("40", b"cecd-helper\n");
    task("self", b"cecd\n");
    std::fs::create_dir_all(proc.join("41")).unwrap();
    assert!(!cecd_running(&proc), "only other names, a non-pid entry and a gone task");
    task("5017", b"cecd\n");
    assert!(cecd_running(&proc));
    std::fs::remove_dir_all(&proc).unwrap();
}

#[test]
fn the_barrier_reads_the_cecd_package_version_from_pacmans_database() {
    let root = std::env::temp_dir().join(format!("nvdpcec-test-pacman-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (conf, local) = (root.join("pacman.conf"), root.join("holo/pacmandb/local"));
    let pkg = |name: &str| std::fs::create_dir_all(local.join(name)).unwrap();
    assert_eq!(cecd_version(&conf), None, "no pacman");
    std::fs::create_dir_all(&local).unwrap();
    // SteamOS's: DBPath with a trailing slash, after a commented one
    std::fs::write(&conf, format!("[options]\n#DBPath = /var/lib/pacman/\nDBPath = {}/holo/pacmandb/\n", root.display()))
        .unwrap();
    assert_eq!(cecd_version(&conf), None, "no cecd package");
    pkg("cecd-audio-control-1.2-1");
    pkg("cecd-git-r12.abc-1");
    assert_eq!(cecd_version(&conf), None, "other packages");
    pkg("cecd-0.3.0-2");
    assert_eq!(cecd_version(&conf), Some((0, 3, 0)));
    std::fs::remove_dir(local.join("cecd-0.3.0-2")).unwrap();
    pkg("cecd-1:0.4-1");
    assert_eq!(cecd_version(&conf), Some((0, 4, 0)), "an epoch, no patch level");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn barrier_without_a_seat_or_consumer_answers_at_once() {
    let mut h = H::detached(false);
    h.node(1, "cec0");
    h.claim(1);
    h.died(1);
    let b = barrier(&mut h);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::NoSeat, 0)));

    let mut h = H::detached(true);
    h.node(1, "cec0");
    h.died(1);
    let b = barrier(&mut h);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::NoConsumer, 0)));
}

#[test]
fn barrier_answers_when_the_new_node_is_configured() {
    let mut h = died_with_consumer();
    let b = barrier(&mut h);
    assert_eq!(answer(&mut h, b), None);
    h.at(1010);
    h.node(1, "cec0");
    h.at(1030);
    h.claim(1);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::Configured, 30)));
    // The deaths are answered: the next barrier waits only the grace for the live port.
    let b = barrier(&mut h);
    h.at(1030 + BARRIER_GRACE_MS);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::NoDeath, 100)));

    // Configured before the node reached the holder.
    let mut h = died_with_consumer();
    let b = barrier(&mut h);
    h.at(1010);
    h.driver(1, &cmd(SET_ACK_MASK, &[0x00, 0x10]));
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::Configured, 10)));
}

#[test]
fn barrier_answers_at_once_when_the_node_was_configured_before_w() {
    let mut h = died_with_consumer();
    h.node(1, "cec0");
    h.at(1005);
    h.claim(1);
    h.at(1100);
    let b = barrier(&mut h);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::Configured, 0)));
}

#[test]
fn barrier_gives_up_on_a_node_nobody_configures() {
    let mut h = died_with_consumer();
    let b = barrier(&mut h);
    h.at(1010);
    h.node(1, "cec0");
    h.at(1010 + BARRIER_UNCONFIGURED_MS - 1);
    assert_eq!(answer(&mut h, b), None);
    h.at(1010 + BARRIER_UNCONFIGURED_MS);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::NotConfigured, 310)));
}

#[test]
fn barrier_cap_when_no_node_comes() {
    let mut h = died_with_consumer();
    let b = barrier(&mut h);
    h.at(1000 + BARRIER_CAP_MS - 1);
    assert_eq!(answer(&mut h, b), None);
    h.at(1000 + BARRIER_CAP_MS);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::Cap, 1500)));
}

#[test]
fn barrier_answers_when_seat0_stays_inactive() {
    let mut h = H::detached(true);
    h.node(1, "cec0");
    h.claim(1);
    h.at(1000);
    h.seat(false);
    h.at(3000);
    h.died(1);
    let b = barrier(&mut h);
    h.at(3000 + BARRIER_SEAT_MS - 1);
    assert_eq!(answer(&mut h, b), None);
    h.at(3000 + BARRIER_SEAT_MS);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::SeatLate, 250)));
    // The seat gate still holds the reader.
    assert_eq!(h.calls(), [OpenNode(1, "/dev/cec0".to_owned()), CloseNode(1)]);
}

#[test]
fn a_configured_adapter_is_a_consumer_at_the_death() {
    // A consumer claimed a logical address: SET_CONTROLLED 1, then the ack mask.
    for setup in [cmd(SET_CONTROLLED, &[1]), cmd(SET_ACK_MASK, &[0x00, 0x10])] {
        let mut h = H::detached(true);
        h.node(1, "cec0");
        h.driver(1, &setup);
        h.at(1000);
        h.died(1);
        let b = barrier(&mut h);
        assert_eq!(answer(&mut h, b), None);
        h.at(1000 + BARRIER_CAP_MS);
        assert_eq!(answer(&mut h, b), Some((BarrierOutcome::Cap, 1500)));
    }

    // The dying adapter unconfigures and disables itself before its reader returns: still a
    // consumer. The claim ends with the death.
    let mut h = H::detached(true);
    h.node(1, "cec0");
    h.driver(1, &cmd(SET_CONTROLLED, &[1]));
    h.driver(1, &cmd(SET_ACK_MASK, &[0x00, 0x10]));
    h.at(1000);
    h.driver(1, &cmd(SET_ACK_MASK, &[0, 0]));
    h.driver(1, &cmd(SET_CONTROLLED, &[0]));
    h.died(1);
    let b = barrier(&mut h);
    h.at(1000 + BARRIER_CAP_MS);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::Cap, 1500)));
    h.node(1, "cec0");
    h.died(1);
    let b = barrier(&mut h);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::NoConsumer, 0)));
}

#[test]
fn barrier_waits_the_grace_for_a_death_that_comes_after_w() {
    let mut h = H::detached(true);
    h.node(1, "cec0");
    h.claim(1);
    h.at(1000);
    // The reader's wake datagram is still on its way.
    let b = barrier(&mut h);
    assert_eq!(answer(&mut h, b), None);
    assert_eq!(h.core.next_deadline(h.now), Some(1000 + BARRIER_GRACE_MS));
    h.at(1005);
    h.died(1);
    assert_eq!(answer(&mut h, b), None);
    h.at(1010);
    h.node(1, "cec0");
    h.at(1030);
    h.claim(1);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::Configured, 30)));
}

#[test]
fn barrier_waits_the_grace_for_every_live_port_s_death() {
    // Port 1 (no consumer) died before W, port 2 (a consumer) after it.
    let mut h = H::two_detached();
    h.at(1000);
    h.died(1);
    let b = barrier(&mut h);
    assert_eq!(answer(&mut h, b), None);
    h.at(1050);
    h.died(2);
    assert_eq!(answer(&mut h, b), None);
    h.node(2, "cec1");
    h.claim(2);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::Configured, 50)));

    // A port that doesn't die within the grace: the rules for the deaths so far.
    let mut h = H::two_detached();
    h.at(1000);
    h.died(1);
    let b = barrier(&mut h);
    h.at(1000 + BARRIER_GRACE_MS - 1);
    assert_eq!(answer(&mut h, b), None);
    h.at(1000 + BARRIER_GRACE_MS);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::NoConsumer, 100)));

    // A port held by its gate has no serio port to lose: not waited for.
    let (mut h, d) = H::with_daemon(true);
    h.send(d, 2, Msg::Open { key: KEY2 });
    // Port 1's daemon gate stays closed: no U.
    h.died(1);
    let b = barrier(&mut h);
    h.at(BARRIER_GRACE_MS);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::NoConsumer, 100)));
    h.at(1000);
    let b = barrier(&mut h);
    assert_eq!(answer(&mut h, b), None);
    h.died(2);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::NoConsumer, 0)));
}

#[test]
fn barrier_without_a_death_answers_after_the_grace_or_at_once_without_a_live_port() {
    let mut h = H::two_detached();
    h.at(1000);
    let b = barrier(&mut h);
    h.at(1000 + BARRIER_GRACE_MS - 1);
    assert_eq!(answer(&mut h, b), None);
    h.at(1000 + BARRIER_GRACE_MS);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::NoDeath, 100)));

    let mut h = H::new(true);
    let b = barrier(&mut h);
    assert_eq!(answer(&mut h, b), Some((BarrierOutcome::NoDeath, 0)));
}

#[test]
fn a_valid_pa_from_elsewhere_goes_back_to_invalid_only_while_the_daemon_s_is_invalid() {
    let (mut h, d) = H::with_daemon(true);
    h.send(d, 1, Msg::PhysAddr { pa: 0x2000 });
    h.node(1, "cec0");
    assert_eq!(h.calls(), [OpenNode(1, "/dev/cec0".to_owned()), SetPa(1, 0x2000)]);
    // The daemon's PA is valid: another process's PA (or the holder's own) is left alone.
    h.core.node_state(1, 0x2000, &mut h.io);
    h.core.node_state(1, 0x1000, &mut h.io);
    assert_eq!(h.calls(), []);
    // The display goes; cecd writes the PA from DRM's cached EDID 7 ms later.
    h.send(d, 1, Msg::PhysAddr { pa: 0xffff });
    h.core.node_state(1, 0xffff, &mut h.io);
    assert_eq!(h.calls(), [SetPa(1, 0xffff)]);
    h.core.node_state(1, 0x2000, &mut h.io);
    assert_eq!(h.calls(), [SetPa(1, 0xffff)]);
    // The holder's own f.f.f.f comes back as an event: nothing.
    h.core.node_state(1, 0xffff, &mut h.io);
    assert_eq!(h.calls(), []);
    // The display is back: the daemon's PA is applied, and stays.
    h.send(d, 1, Msg::PhysAddr { pa: 0x2000 });
    h.core.node_state(1, 0x2000, &mut h.io);
    assert_eq!(h.calls(), [SetPa(1, 0x2000)]);
}

#[test]
fn idle_holder_has_no_deadline() {
    let (mut h, _d) = H::with_daemon(true);
    h.node(1, "cec0");
    h.at(60_000);
    assert_eq!(h.core.next_deadline(h.now), None);
}
