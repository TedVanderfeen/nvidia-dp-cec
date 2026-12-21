// SPDX-License-Identifier: GPL-2.0-or-later
//! The holder protocol (`daemon/src/holder_proto.rs`; `docs/development.md`, "The holder
//! protocol"): every kind both ways, the wire layout, partial reads at every byte boundary,
//! bad `len`, unknown kinds, malformed payloads, the hello's major across versions, and the
//! bounded outbound buffer against writers that take 0, 1 or k bytes (R2: whole messages or
//! nothing).

use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};

use crate::holder_proto::{
    decode, BarrierOutcome, Dir, Frame, Full, InBuf, Msg, OutBuf, ProtoError, Role, TxStatus, MAX_LEN, PTY_CAP,
    SOCKET_CAP, VERSION_MAJOR, VERSION_MINOR,
};

/// One of every message, each with its direction and the port it goes on.
fn every_kind() -> Vec<(Dir, u8, Msg<'static>)> {
    use Dir::{FromHolder as H, ToHolder as T};
    let mut v = vec![
        (T, 0, Msg::Hello { major: VERSION_MAJOR, minor: VERSION_MINOR, role: Role::Daemon }),
        (T, 0, Msg::Hello { major: 1, minor: 7, role: Role::Barrier }),
        (T, 0, Msg::Hello { major: 1, minor: 0, role: Role::Status }),
        (H, 0, Msg::HelloReply { major: 1, minor: 0, build_id: *b"\x01\x02\xfd\xfe\xff\0ab" }),
        (T, 1, Msg::Open { key: "0000:01:00.0/0x200" }),
        (T, 255, Msg::Close),
        (T, 1, Msg::Rx { frame: &[0x0f, 0x36] }),
        (T, 1, Msg::Rx { frame: &[0x40, 0x47, b'B', b'o', b'i', b'l', b'e', b'r', 1, 2, 3, 4, 5, 6, 7, 8] }),
        (T, 1, Msg::TxResult { seq: 200, status: TxStatus::Nack }),
        (T, 1, Msg::TxResult { seq: 0, status: TxStatus::Ok }),
        (T, 1, Msg::TxResult { seq: 255, status: TxStatus::Error }),
        (T, 2, Msg::PhysAddr { pa: 0x2000 }),
        (T, 2, Msg::PhysAddr { pa: 0xffff }),
        (T, 2, Msg::Up { gen: 255 }),
        (T, 0, Msg::Stop),
        (T, 0, Msg::Wait),
        (T, 0, Msg::Query),
        (H, 1, Msg::Attached { existing: true }),
        (H, 1, Msg::Attached { existing: false }),
        (H, 1, Msg::OpenFailed { errno: 13 }),
        (H, 1, Msg::OpenFailed { errno: -1 }),
        (H, 1, Msg::Enable { on: true }),
        (H, 1, Msg::Enable { on: false }),
        (H, 1, Msg::AckMask { mask: 0x0010 }),
        (H, 1, Msg::Transmit { seq: 9, bcast: true, frame: &[0x4f, 0x82, 0x20, 0x00] }),
        (H, 1, Msg::Transmit { seq: 10, bcast: false, frame: &[0x44] }),
        (H, 1, Msg::Cancel { seq: 9 }),
        (H, 1, Msg::Died { gen: 0 }),
        (H, 1, Msg::Node { path: "/dev/cec0" }),
        (H, 0, Msg::Status { text: "0000:01:00.0/0x200 pts0 /dev/cec0 up 1" }),
        (H, 0, Msg::Status { text: "" }),
    ];
    for outcome in [
        BarrierOutcome::NoDeath,
        BarrierOutcome::NoSeat,
        BarrierOutcome::NoConsumer,
        BarrierOutcome::SeatLate,
        BarrierOutcome::Configured,
        BarrierOutcome::NotConfigured,
        BarrierOutcome::Cap,
    ] {
        v.push((H, 0, Msg::WaitDone { outcome, waited_ms: 1500 }));
    }
    v
}

fn encoded(port: u8, msg: &Msg<'_>) -> Vec<u8> {
    let mut out = OutBuf::new(SOCKET_CAP);
    msg.encode(port, &mut out).unwrap();
    let mut w = Vec::new();
    out.flush(&mut w).unwrap();
    w
}

/// A non-blocking fd's reads: each non-empty chunk once, then `WouldBlock`, or EOF at the end.
struct Chunks {
    chunks: VecDeque<io::Result<Vec<u8>>>,
    eof: bool,
}

impl Chunks {
    fn new(chunks: Vec<Vec<u8>>, eof: bool) -> Self {
        Chunks { chunks: chunks.into_iter().filter(|c| !c.is_empty()).map(Ok).collect(), eof }
    }
}

impl Read for Chunks {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.chunks.pop_front() {
            Some(Ok(c)) => {
                let k = c.len().min(buf.len());
                buf[..k].copy_from_slice(&c[..k]);
                if k < c.len() {
                    self.chunks.push_front(Ok(c[k..].to_vec()));
                }
                Ok(k)
            }
            Some(Err(e)) => Err(e),
            None if self.eof => Ok(0),
            None => Err(ErrorKind::WouldBlock.into()),
        }
    }
}

/// Every message in `inb` decoded in direction `dir`, as `(port, Debug text)`.
fn drain(inb: &mut InBuf, dir: Dir) -> Vec<(u8, String)> {
    let mut got = Vec::new();
    while let Some(f) = inb.next_frame().unwrap() {
        got.push((f.port, format!("{:?}", decode(f, dir).unwrap())));
    }
    got
}

#[test]
fn every_kind_round_trips() {
    for (dir, port, msg) in every_kind() {
        let wire = encoded(port, &msg);
        let mut inb = InBuf::new();
        assert!(inb.fill(&mut Chunks::new(vec![wire], false)).unwrap());
        let f = inb.next_frame().unwrap().expect("a whole frame");
        assert_eq!(f.port, port);
        assert_eq!(decode(f, dir), Ok(msg));
        assert_eq!(inb.next_frame(), Ok(None));
    }
}

#[test]
fn wire_layout() {
    // [len u16 LE][kind][port][payload], len = 2 + payload.
    assert_eq!(encoded(0, &Msg::Hello { major: 1, minor: 2, role: Role::Daemon }), [5, 0, b'H', 0, 1, 2, b'D']);
    assert_eq!(encoded(7, &Msg::Close), [2, 0, b'C', 7]);
    assert_eq!(encoded(3, &Msg::PhysAddr { pa: 0x1234 }), [4, 0, b'P', 3, 0x34, 0x12]);
    assert_eq!(encoded(3, &Msg::AckMask { mask: 0x8010 }), [4, 0, b'M', 3, 0x10, 0x80]);
    assert_eq!(encoded(3, &Msg::TxResult { seq: 4, status: TxStatus::Nack }), [4, 0, b'T', 3, 4, 2]);
    assert_eq!(
        encoded(3, &Msg::Transmit { seq: 5, bcast: true, frame: &[0x4f, 0x36] }),
        [6, 0, b'X', 3, 5, 1, 0x4f, 0x36]
    );
    assert_eq!(encoded(3, &Msg::OpenFailed { errno: 19 }), [6, 0, b'F', 3, 19, 0, 0, 0]);
    assert_eq!(
        encoded(0, &Msg::WaitDone { outcome: BarrierOutcome::NotConfigured, waited_ms: 300 }),
        [5, 0, b'W', 0, 5, 0x2c, 0x01]
    );
    let long = "x".repeat(MAX_LEN - 2);
    let wire = encoded(0, &Msg::Status { text: &long });
    assert_eq!(&wire[..4], [0, 1, b'Q', 0]);
    assert_eq!(wire.len(), 2 + MAX_LEN);
}

#[test]
fn partial_reads_at_every_byte_boundary() {
    let msgs: Vec<_> = every_kind().into_iter().filter(|(d, ..)| *d == Dir::FromHolder).collect();
    let stream: Vec<u8> = msgs.iter().flat_map(|(_, port, m)| encoded(*port, m)).collect();
    let want: Vec<(u8, String)> = msgs.iter().map(|(_, port, m)| (*port, format!("{m:?}"))).collect();
    for cut in 0..=stream.len() {
        let mut inb = InBuf::new();
        let mut r = Chunks::new(vec![stream[..cut].to_vec(), stream[cut..].to_vec()], true);
        let mut got = Vec::new();
        while inb.fill(&mut r).unwrap() {
            got.extend(drain(&mut inb, Dir::FromHolder));
        }
        assert_eq!(got, want, "cut at {cut}");
    }
    // One byte per read.
    let mut inb = InBuf::new();
    let mut r = Chunks::new(stream.iter().map(|&b| vec![b]).collect(), true);
    let mut got = Vec::new();
    while inb.fill(&mut r).unwrap() {
        got.extend(drain(&mut inb, Dir::FromHolder));
    }
    assert_eq!(got, want);
}

#[test]
fn a_burst_larger_than_one_read_is_taken_over_several_polls() {
    let msg = Msg::Status { text: "0000:01:00.0/0x200 pts0 /dev/cec0 up 1" };
    let one = encoded(0, &msg);
    let burst: Vec<u8> = (0..1000).flat_map(|_| one.clone()).collect();
    let mut inb = InBuf::new();
    let mut r = Chunks::new(vec![burst], false);
    let mut n = 0;
    for _ in 0..1000 {
        assert!(inb.fill(&mut r).unwrap());
        n += drain(&mut inb, Dir::FromHolder).len();
    }
    assert_eq!(n, 1000);
}

#[test]
fn fill_retries_eintr_and_reports_eof() {
    let mut inb = InBuf::new();
    let mut r = Chunks::new(vec![], true);
    r.chunks.push_back(Err(ErrorKind::Interrupted.into()));
    r.chunks.push_back(Ok(encoded(1, &Msg::Close)));
    assert!(inb.fill(&mut r).unwrap());
    assert_eq!(drain(&mut inb, Dir::ToHolder), [(1, "Close".to_string())]);
    assert!(!inb.fill(&mut r).unwrap());
    let mut r = Chunks::new(vec![], false);
    r.chunks.push_back(Err(ErrorKind::ConnectionReset.into()));
    assert_eq!(inb.fill(&mut r).unwrap_err().kind(), ErrorKind::ConnectionReset);
}

#[test]
fn bad_len_is_an_error_as_soon_as_it_is_in() {
    for (len, bytes) in [(257u16, [1u8, 1]), (0xffff, [0xff, 0xff]), (1, [1, 0]), (0, [0, 0])] {
        let mut inb = InBuf::new();
        inb.fill(&mut Chunks::new(vec![bytes.to_vec()], false)).unwrap();
        assert_eq!(inb.next_frame(), Err(ProtoError::BadLen(len)));
    }
}

fn frame(kind: u8, payload: &[u8]) -> Frame<'_> {
    Frame { kind, port: 1, payload }
}

#[test]
fn unknown_kinds() {
    // Kinds that don't exist, and kinds of the other direction.
    for (dir, kind) in [
        (Dir::ToHolder, b'Z'),
        (Dir::FromHolder, b'Z'),
        (Dir::ToHolder, 0),
        (Dir::ToHolder, b'X'),
        (Dir::ToHolder, b'A'),
        (Dir::ToHolder, b'D'),
        (Dir::FromHolder, b'O'),
        (Dir::FromHolder, b'T'),
        (Dir::FromHolder, b'U'),
    ] {
        assert_eq!(decode(frame(kind, &[]), dir), Err(ProtoError::UnknownKind(kind)), "{dir:?} {kind}");
    }
}

#[test]
fn malformed_payloads() {
    let bad = |dir, kind: u8, p: &[u8]| {
        assert_eq!(decode(frame(kind, p), dir), Err(ProtoError::BadPayload(kind)), "{dir:?} {} {p:02x?}", kind as char)
    };
    use Dir::{FromHolder as H, ToHolder as T};
    // Short and long fixed payloads.
    for (dir, kind, len) in [
        (T, b'C', 0),
        (T, b'T', 2),
        (T, b'P', 2),
        (T, b'U', 1),
        (T, b'S', 0),
        (T, b'W', 0),
        (T, b'Q', 0),
        (H, b'A', 1),
        (H, b'F', 4),
        (H, b'E', 1),
        (H, b'M', 2),
        (H, b'K', 1),
        (H, b'D', 1),
        (H, b'W', 3),
    ] {
        if len > 0 {
            bad(dir, kind, &vec![0; len - 1]);
        }
        bad(dir, kind, &vec![0; len + 1]);
    }
    // Values out of range.
    bad(T, b'H', &[1, 0, b'X']);
    bad(T, b'T', &[1, 3]);
    bad(H, b'A', &[2]);
    bad(H, b'E', &[0xff]);
    bad(H, b'W', &[7, 0, 0]);
    bad(H, b'X', &[1, 2, 0x44]);
    // Short hellos.
    bad(T, b'H', &[1, 0]);
    bad(H, b'H', &[1, 0, 1, 2, 3, 4, 5, 6, 7]);
    // CEC frames of 0 or 17 bytes.
    bad(T, b'R', &[]);
    bad(T, b'R', &[0; 17]);
    bad(H, b'X', &[1, 0]);
    bad(H, b'X', &[1]);
    bad(H, b'X', &[&[1u8, 0][..], &[0; 17]].concat());
    // Text: an empty key or path, invalid UTF-8.
    bad(T, b'O', b"");
    bad(H, b'N', b"");
    bad(T, b'O', b"\xff\xfe");
    bad(H, b'Q', b"pts\xc3");
}

#[test]
fn hellos_of_other_versions_are_read() {
    // A newer minor may append to the hello; another major keeps its leading bytes, so the
    // mismatch is seen as one.
    let p = [2, 5, b'D', 9, 9];
    assert_eq!(decode(frame(b'H', &p), Dir::ToHolder), Ok(Msg::Hello { major: 2, minor: 5, role: Role::Daemon }));
    let p = [2, 0, 1, 2, 3, 4, 5, 6, 7, 8, 0xaa];
    assert_eq!(
        decode(frame(b'H', &p), Dir::FromHolder),
        Ok(Msg::HelloReply { major: 2, minor: 0, build_id: [1, 2, 3, 4, 5, 6, 7, 8] })
    );
}

/// A non-blocking fd's writes: each call takes up to the next allowance (0 = `WouldBlock`);
/// with no allowance left, everything.
struct Takes {
    allow: VecDeque<usize>,
    got: Vec<u8>,
    calls: usize,
}

impl Takes {
    fn new(allow: &[usize]) -> Self {
        Takes { allow: allow.iter().copied().collect(), got: Vec::new(), calls: 0 }
    }
}

impl Write for Takes {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.calls += 1;
        let k = match self.allow.pop_front() {
            Some(0) => return Err(ErrorKind::WouldBlock.into()),
            Some(k) => k.min(buf.len()),
            None => buf.len(),
        };
        self.got.extend_from_slice(&buf[..k]);
        Ok(k)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn flush_writes_what_the_fd_takes() {
    let msgs = [Msg::Cancel { seq: 3 }, Msg::Died { gen: 4 }, Msg::Node { path: "/dev/cec1" }];
    let mut out = OutBuf::new(SOCKET_CAP);
    for m in &msgs {
        m.encode(1, &mut out).unwrap();
    }
    let all: Vec<u8> = msgs.iter().flat_map(|m| encoded(1, m)).collect();
    assert!(!out.is_empty());

    // Takes nothing: one write, nothing lost.
    let mut w = Takes::new(&[0]);
    out.flush(&mut w).unwrap();
    assert_eq!((w.calls, w.got.len()), (1, 0));
    assert!(!out.is_empty());

    // Takes 1 byte, then k, then would block: the rest waits for POLLOUT.
    let mut w = Takes::new(&[1, 5, 0]);
    out.flush(&mut w).unwrap();
    assert_eq!(w.got, all[..6]);
    assert!(!out.is_empty());

    // A message queued meanwhile goes after the rest; then everything is taken.
    Msg::Enable { on: true }.encode(1, &mut out).unwrap();
    let mut rest = Takes::new(&[]);
    out.flush(&mut rest).unwrap();
    assert!(out.is_empty());
    let mut want = all[6..].to_vec();
    want.extend(encoded(1, &Msg::Enable { on: true }));
    assert_eq!(rest.got, want);
}

#[test]
fn flush_reports_write_errors_and_keeps_the_rest() {
    struct Broken(usize);
    impl Write for Broken {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            match self.0 {
                0 => Err(ErrorKind::BrokenPipe.into()),
                k => {
                    self.0 = 0;
                    Ok(k.min(buf.len()))
                }
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut out = OutBuf::new(PTY_CAP);
    out.push(&[1, 2, 3, 4]).unwrap();
    assert_eq!(out.flush(&mut Broken(3)).unwrap_err().kind(), ErrorKind::BrokenPipe);
    let mut w = Takes::new(&[]);
    out.flush(&mut w).unwrap();
    assert_eq!(w.got, [4]);
}

#[test]
fn the_cap_refuses_whole_messages() {
    let msg = Msg::Transmit { seq: 1, bcast: false, frame: &[0x40, 0x04] };
    let size = encoded(1, &msg).len();
    let mut out = OutBuf::new(3 * size + size - 1);
    for _ in 0..3 {
        msg.encode(1, &mut out).unwrap();
    }
    // The fourth would pass the cap by one byte: nothing of it goes in.
    assert_eq!(msg.encode(1, &mut out), Err(Full));
    assert_eq!(out.push(&vec![0; size]), Err(Full));
    out.push(&vec![0; size - 1]).unwrap();
    assert_eq!(out.push(&[0]), Err(Full));

    // What was queued is whole messages and the pushed bytes, nothing torn.
    let mut w = Takes::new(&[]);
    out.flush(&mut w).unwrap();
    assert_eq!(w.got.len(), 4 * size - 1);
    let mut inb = InBuf::new();
    inb.fill(&mut Chunks::new(vec![w.got[..3 * size].to_vec()], false)).unwrap();
    assert_eq!(drain(&mut inb, Dir::FromHolder).len(), 3);

    // Once flushed, the room is back.
    msg.encode(1, &mut out).unwrap();
}

#[test]
fn a_full_buffer_stays_full_until_flushed() {
    // A peer that doesn't read: the writer sees Full and drops it (socket) or the bytes (pty).
    let msg = Msg::Status { text: "0000:01:00.0/0x200 pts0" };
    let size = encoded(0, &msg).len();
    let mut out = OutBuf::new(SOCKET_CAP);
    let mut n = 0;
    while msg.encode(0, &mut out).is_ok() {
        n += 1;
    }
    assert_eq!(n, SOCKET_CAP / size);
    out.flush(&mut Takes::new(&[0])).unwrap();
    assert_eq!(msg.encode(0, &mut out), Err(Full));
    // Room for one more once the fd took one message's bytes.
    out.flush(&mut Takes::new(&[size - SOCKET_CAP % size, 0])).unwrap();
    msg.encode(0, &mut out).unwrap();
    assert_eq!(msg.encode(0, &mut out), Err(Full));
}
