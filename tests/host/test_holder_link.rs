// SPDX-License-Identifier: GPL-2.0-or-later
//! The daemon's end of the holder protocol (`daemon/src/holder_link.rs`, design §10.1 "Daemon
//! side") over a socket pair whose other end plays the holder: the hello and its exit codes
//! (§7.3), handles (R5), a `K` before or while a transmit is taken (R7), `U gen` only after an RM
//! call returned after the `D` (§3.3), the output cap (R2), and the registrar's transmit results.

use std::io::{ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use crate::exit;
use crate::holder_link::{ConnectError, Event, HolderLink, HolderRegistrar};
use crate::holder_proto::{
    decode, Dir, InBuf, Msg, OutBuf, Role, TxStatus, SOCKET_CAP, VERSION_MAJOR, VERSION_MINOR,
};
use crate::registry::Registrar;
use crate::shared::engine::{AdapterId, DisplayFacts};
use crate::shared::host::PciAddr;
use crate::shared::tunnel::{TX_ERROR, TX_NACK, TX_OK};

const T: Duration = Duration::from_secs(5);

/// The holder's end: what it sends, and what it got.
struct Holder {
    sock: UnixStream,
    inbuf: InBuf,
}

impl Holder {
    fn new(sock: UnixStream) -> Self {
        sock.set_nonblocking(true).unwrap();
        Holder { sock, inbuf: InBuf::new() }
    }

    /// Sends `msg` for port `port`.
    fn send(&mut self, port: u8, msg: Msg<'_>) {
        let mut out = OutBuf::new(SOCKET_CAP);
        msg.encode(port, &mut out).unwrap();
        out.flush(&mut self.sock).unwrap();
        assert!(out.is_empty());
    }

    /// Every message the daemon sent so far, as (port, message).
    fn got(&mut self) -> Vec<(u8, String)> {
        self.inbuf.fill(&mut self.sock).unwrap();
        let mut msgs = Vec::new();
        while let Some(f) = self.inbuf.next_frame().unwrap() {
            let port = f.port;
            msgs.push((port, format!("{:?}", decode(f, Dir::ToHolder).unwrap())));
        }
        msgs
    }
}

/// A link whose hello the holder answered with `major`.
fn handshake(major: u8) -> (Result<HolderLink, ConnectError>, Holder) {
    let (d, h) = UnixStream::pair().unwrap();
    let mut holder = Holder::new(h);
    holder.send(0, Msg::HelloReply { major, minor: 7, build_id: [0xab; 8] });
    (HolderLink::handshake(d, T), holder)
}

/// A connected link and its holder, the hello taken.
fn link() -> (HolderLink, Holder) {
    let (l, mut h) = handshake(VERSION_MAJOR);
    let l = l.unwrap();
    h.got();
    (l, h)
}

/// The holder's messages after flushing the link.
fn flushed(l: &mut HolderLink, h: &mut Holder) -> Vec<(u8, String)> {
    l.flush().unwrap();
    h.got()
}

#[test]
fn hello_as_the_daemon_and_the_holders_answer() {
    let (l, mut h) = handshake(VERSION_MAJOR);
    assert!(l.is_ok());
    let hello = Msg::Hello { major: VERSION_MAJOR, minor: VERSION_MINOR, role: Role::Daemon };
    assert_eq!(h.got(), [(0, format!("{hello:?}"))]);
}

#[test]
fn another_major_is_exit_3_naming_the_holders_unit() {
    let (l, _h) = handshake(VERSION_MAJOR + 1);
    let e = l.err().unwrap();
    assert!(matches!(e, ConnectError::Mismatch { major, minor: 7 } if major == VERSION_MAJOR + 1));
    assert_eq!(e.exit_code(), exit::PROTOCOL);
    assert!(e.to_string().contains("restart nvidia-dp-cec-holder.service"), "{e}");
}

#[test]
fn a_hang_up_during_the_hello_is_exit_1() {
    let (d, h) = UnixStream::pair().unwrap();
    drop(h);
    let e = HolderLink::handshake(d, T).err().unwrap();
    assert!(matches!(e, ConnectError::Protocol(_)), "{e:?}");
    assert_eq!(e.exit_code(), exit::FAILURE);
}

#[test]
fn a_holder_that_doesnt_answer_is_exit_4() {
    let (d, _h) = UnixStream::pair().unwrap();
    let e = HolderLink::handshake(d, Duration::from_millis(50)).err().unwrap();
    assert!(matches!(e, ConnectError::NotAnswering), "{e:?}");
    assert_eq!(e.exit_code(), exit::TRANSIENT);
}

#[test]
fn a_holder_sending_part_of_its_answer_does_not_stretch_the_wait() {
    let (d, mut h) = UnixStream::pair().unwrap();
    let wait = Duration::from_millis(400);
    // The first byte of a hello reply 250 ms in, then nothing: a read that waited the whole
    // timeout again would end at 650 ms.
    let dribble = thread::spawn(move || {
        thread::sleep(Duration::from_millis(250));
        h.write_all(&[12]).unwrap();
        thread::sleep(Duration::from_millis(600));
        h
    });
    let t = Instant::now();
    let e = HolderLink::handshake(d, wait).err().unwrap();
    let took = t.elapsed();
    assert!(matches!(e, ConnectError::NotAnswering), "{e:?}");
    assert!(took >= wait && took < Duration::from_millis(600), "{took:?}");
    drop(dribble.join().unwrap());
}

#[test]
fn a_missing_socket_is_exit_4() {
    let e = HolderLink::connect(Path::new("/nonexistent/nvidia-dp-cec/holder.sock"), T).err().unwrap();
    assert!(matches!(&e, ConnectError::Unavailable(io) if io.kind() == ErrorKind::NotFound), "{e:?}");
    assert_eq!(e.exit_code(), exit::TRANSIENT);
}

#[test]
fn handles_skip_zero_and_those_in_use_until_all_255_are() {
    let (mut l, mut h) = link();
    let mut handles: Vec<u8> = (0..255).map(|_| l.open("k").expect("a free handle")).collect();
    assert_eq!(l.open("k"), None, "all 255 in use");
    handles.sort_unstable();
    assert_eq!(handles, (1..=255).collect::<Vec<u8>>());
    assert_eq!(flushed(&mut l, &mut h).len(), 255, "one O per handle, none for the refused one");

    // A freed handle is the only one to come back; a forgotten one (after F) too, without a C.
    l.close(42);
    assert_eq!(l.open("k2"), Some(42));
    l.forget(7);
    assert_eq!(l.open("k3"), Some(7));
    let open = |key: &str| format!("{:?}", Msg::Open { key });
    assert_eq!(
        flushed(&mut l, &mut h),
        [(42, format!("{:?}", Msg::Close)), (42, open("k2")), (7, open("k3"))]
    );
}

#[test]
fn handles_rotate_past_a_closed_one() {
    let (mut l, _h) = link();
    assert_eq!(l.open("a"), Some(1));
    assert_eq!(l.open("b"), Some(2));
    l.close(1);
    // A late message for the closed port 1 can't reach a new one yet.
    assert_eq!(l.open("c"), Some(3));
}

#[test]
fn a_k_already_sent_cancels_the_transmit_before_it_is_taken() {
    let (mut l, mut h) = link();
    h.send(5, Msg::Transmit { seq: 3, bcast: false, frame: &[0x40, 0x04] });
    h.send(5, Msg::Cancel { seq: 3 });
    assert!(l.read().unwrap());
    let Some((5, Event::Transmit { seq: 3, frame })) = l.next_event() else {
        panic!("the transmit first");
    };
    assert_eq!(frame.bytes(), [0x40, 0x04]);
    assert!(l.cancelled(5, 3));
    assert!(!l.cancelled(5, 4), "another transmit");
    assert!(!l.cancelled(6, 3), "another port");
    assert_eq!(l.next_event(), Some((5, Event::Cancel { seq: 3 })));
}

#[test]
fn a_k_sent_while_the_transmit_is_taken_is_read_by_the_check() {
    let (mut l, mut h) = link();
    h.send(5, Msg::Transmit { seq: 9, bcast: true, frame: &[0x4f, 0x82, 0x10, 0x00] });
    assert!(l.read().unwrap());
    assert!(matches!(l.next_event(), Some((5, Event::Transmit { seq: 9, .. }))));
    assert!(!l.cancelled(5, 9));
    // Between the TX buffer and the SEND write.
    h.send(5, Msg::Cancel { seq: 9 });
    assert!(l.cancelled(5, 9));
    assert!(l.failure().is_none());
}

#[test]
fn a_hang_up_seen_by_the_check_is_a_failure() {
    let (mut l, h) = link();
    drop(h);
    assert!(!l.cancelled(1, 0));
    assert_eq!(l.failure().map(|e| e.kind()), Some(ErrorKind::UnexpectedEof));
    assert!(l.failure().is_none(), "reported once");
}

#[test]
fn up_goes_only_after_an_rm_call_returned_after_the_death_once_per_generation() {
    let (mut l, mut h) = link();
    h.send(4, Msg::Died { gen: 1 });
    assert!(l.read().unwrap());
    assert_eq!(l.next_event(), Some((4, Event::Died { gen: 1 })));
    l.await_rm(4, 1, 100);
    // No RM call returned since: no U, however often asked.
    l.answer_rm(100);
    l.answer_rm(100);
    assert_eq!(flushed(&mut l, &mut h), []);
    l.answer_rm(101);
    l.answer_rm(102);
    assert_eq!(flushed(&mut l, &mut h), [(4, format!("{:?}", Msg::Up { gen: 1 }))]);

    // A second death before the answer: only the current generation is answered.
    l.await_rm(4, 2, 200);
    l.await_rm(4, 3, 201);
    l.await_rm(8, 1, 201);
    l.answer_rm(202);
    let mut got = flushed(&mut l, &mut h);
    got.sort();
    assert_eq!(got, [(4, format!("{:?}", Msg::Up { gen: 3 })), (8, format!("{:?}", Msg::Up { gen: 1 }))]);

    // A port closed meanwhile gets none.
    l.await_rm(4, 4, 300);
    l.close(4);
    l.answer_rm(301);
    assert_eq!(flushed(&mut l, &mut h), [(4, format!("{:?}", Msg::Close))]);
}

#[test]
fn unknown_kinds_are_skipped_and_a_bad_payload_is_a_protocol_error() {
    let (mut l, mut h) = link();
    // A newer minor's kind, then a malformed `A`.
    h.sock.set_nonblocking(false).unwrap();
    std::io::Write::write_all(&mut h.sock, &[3, 0, b'Z', 1, 0, 3, 0, b'A', 1, 9]).unwrap();
    assert_eq!(l.read().unwrap_err().kind(), ErrorKind::InvalidData);
    assert_eq!(l.next_event(), None);
}

#[test]
fn output_over_the_cap_fails_the_link_without_half_a_message() {
    let (mut l, mut h) = link();
    let frame = [0x40; 16];
    let mut queued = 0;
    while l.failure().is_none() {
        l.send(1, &Msg::Rx { frame: &frame });
        queued += 1;
    }
    // Each `R` is 20 bytes on the wire; the last one didn't fit.
    assert_eq!(queued - 1, SOCKET_CAP / 20);
    let mut got = 0;
    loop {
        l.flush().unwrap();
        let n = h.got().len();
        if n == 0 && !l.wants_write() {
            break;
        }
        got += n;
    }
    assert_eq!(got, SOCKET_CAP / 20);
}

#[test]
fn the_registrar_answers_a_transmit_once_and_not_after_a_k() {
    let (l, mut h) = link();
    let mut reg = HolderRegistrar::new(l);
    let d = DisplayFacts {
        pci: PciAddr { domain: 0, bus: 1, devfn: 0 },
        display_id: 0x100,
        cec_cap: 0x01,
        dpcd_rev: 0x14,
        hdmi_branch: true,
        ident: [0; 12],
    };
    let a = reg.register(AdapterId::new(1).unwrap(), 0, &d, &[0; 32]).unwrap();
    let mut flush = |reg: &mut HolderRegistrar| flushed(reg.link.get_mut(), &mut h);
    assert_eq!(flush(&mut reg), [(1, format!("{:?}", Msg::Open { key: "0000:01:00.0/0x00000100" }))]);

    for (status, wire) in [(TX_OK, TxStatus::Ok), (TX_NACK, TxStatus::Nack), (TX_ERROR, TxStatus::Error)] {
        a.tx_seq.set(Some(7));
        reg.tx_done(&a, status);
        reg.tx_done(&a, status);
        assert_eq!(flush(&mut reg), [(1, format!("{:?}", Msg::TxResult { seq: 7, status: wire }))]);
    }
    // Cancelled by the holder: no result owed.
    a.tx_seq.set(None);
    reg.tx_done(&a, TX_OK);
    assert_eq!(flush(&mut reg), []);

    reg.unregister(a, true);
    assert_eq!(flush(&mut reg), [(1, format!("{:?}", Msg::Close))]);
    assert_eq!(reg.released.len(), 1);
}
