// SPDX-License-Identifier: GPL-2.0-or-later
//! The emulated Pulse-Eight dongle (`daemon/src/pulse8.rs`, design
//! `docs/reports/serio-cec-design.md` §2.2, §2.3, §10.1): the command sequences of the
//! prototype's Round 2 rig log replayed byte for byte, framing and escapes both ways, one result
//! per transmit, broadcast NACK as `TRANSMIT_FAILED_LINE`, late results dropped by `seq`, and the
//! sysfs match of a `cecN` to its pts tag.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use crate::holder_proto::TxStatus;
use crate::pulse8::{node_serio_tag, rx_frames, Event, Firmware, Parser};

/// `/tmp/serio-proto/r2-rig-01-start.log` (Round 2, the rig's start: set-up, cecd's LA claim
/// and its first transmits), the emulator's debug lines `-> NAME [command] <- [answer]` and the
/// daemon's `tx result N` (the engine's 0 OK, 2 NACK), plus a `PING` of the Round 3 holder log.
const R2_RIG_START: &str = "\
-> FIRMWARE_VERSION [15] <- [15, 00, 0c]
-> GET_BUILDDATE [17] <- [17, 6a, 1c, cb, 80]
-> GET_AUTO_ENABLED [19] <- [19, 00]
-> GET_AUTO_POWER_ON [2a] <- [2a, 00]
-> GET_DEVICE_TYPE [21] <- [21, 04]
-> GET_LOGICAL_ADDRESS_MASK [1d] <- [1d, 00, 00]
-> GET_PHYSICAL_ADDRESS [1f] <- [1f, ff, ff]
-> GET_OSD_NAME [25] <- [25, 6e, 76, 69, 64, 69, 61, 2d, 64, 70, 2d, 63, 65, 63, 00]
-> SET_CONTROLLED [18, 01] <- [08, 18]
-> TRANSMIT_IDLETIME [0d, 05] <- [08, 0d]
-> TRANSMIT_ACK_POLARITY [0e, 00] <- [08, 0e]
-> TRANSMIT_EOM [0c, 44] <- [08, 0c]
tx result 2
-> TRANSMIT_IDLETIME [0d, 03] <- [08, 0d]
-> TRANSMIT_ACK_POLARITY [0e, 00] <- [08, 0e]
-> TRANSMIT_EOM [0c, 44] <- [08, 0c]
tx result 2
-> SET_ACK_MASK [0a, 00, 10] <- [08, 0a]
-> SET_AUTO_ENABLED [1a, 01] <- [08, 1a]
-> other [22, 04] <- [08, 22]
-> other [1e, 09, 10] <- [08, 1e]
-> other [1c, 04] <- [08, 1c]
-> other [20, 20, 00] <- [08, 20]
-> other [26, 42, 6f, 69, 6c, 65, 72] <- [08, 26]
-> TRANSMIT_IDLETIME [0d, 07] <- [08, 0d]
-> TRANSMIT_ACK_POLARITY [0e, 01] <- [08, 0e]
-> TRANSMIT [0b, 4f] <- [08, 0b]
-> TRANSMIT [0b, a6] <- [08, 0b]
-> TRANSMIT [0b, 06] <- [08, 0b]
-> TRANSMIT [0b, 00] <- [08, 0b]
-> TRANSMIT [0b, 00] <- [08, 0b]
-> TRANSMIT_EOM [0c, 00] <- [08, 0c]
tx result 0
-> TRANSMIT_IDLETIME [0d, 07] <- [08, 0d]
-> TRANSMIT_ACK_POLARITY [0e, 01] <- [08, 0e]
-> TRANSMIT [0b, 4f] <- [08, 0b]
-> TRANSMIT [0b, 84] <- [08, 0b]
-> TRANSMIT [0b, 20] <- [08, 0b]
-> TRANSMIT [0b, 00] <- [08, 0b]
-> TRANSMIT_EOM [0c, 04] <- [08, 0c]
tx result 0
-> TRANSMIT_IDLETIME [0d, 07] <- [08, 0d]
-> TRANSMIT_ACK_POLARITY [0e, 00] <- [08, 0e]
-> TRANSMIT [0b, 45] <- [08, 0b]
-> TRANSMIT_EOM [0c, 7d] <- [08, 0c]
tx result 2
-> PING [01] <- [08, 01]
";

const MSGSTART: u8 = 0xff;
const MSGEND: u8 = 0xfe;
const MSGESC: u8 = 0xfd;

/// `bytes` as `pulse8_send()` writes them: `MSGSTART`, escapes, `MSGEND`.
fn driver_frame(bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![MSGSTART];
    for &b in bytes {
        if b >= MSGESC {
            out.extend_from_slice(&[MSGESC, b - 3]);
        } else {
            out.push(b);
        }
    }
    out.push(MSGEND);
    out
}

/// The messages in `bytes` as `pulse8_interrupt()` cuts them.
fn driver_read(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut msgs = Vec::new();
    let mut cur: Option<Vec<u8>> = None;
    let mut escape = false;
    for &b in bytes {
        match (cur.as_mut(), b) {
            (_, MSGSTART) => cur = Some(Vec::new()),
            (None, _) => {}
            (Some(_), MSGESC) => escape = true,
            (Some(m), MSGEND) if !escape => {
                msgs.push(std::mem::take(m));
                cur = None;
            }
            (Some(m), _) => {
                m.push(if escape { b.wrapping_add(3) } else { b });
                escape = false;
            }
        }
    }
    msgs
}

fn hex_list(s: &str) -> Vec<u8> {
    let s = s.trim().trim_start_matches('[').trim_end_matches(']');
    s.split(", ").map(|h| u8::from_str_radix(h, 16).unwrap()).collect()
}

/// Feeds `bytes` to `parser` and answers each command, as the holder's main thread does.
fn answer<'f>(parser: &mut Parser, fw: &'f mut Firmware, bytes: &[u8], reply: &mut Vec<u8>) -> Vec<String> {
    let mut events = Vec::new();
    for &b in bytes {
        if let Some(cmd) = parser.feed(b) {
            let cmd = cmd.to_vec();
            if let Some(e) = fw.command(&cmd, reply) {
                events.push(format!("{e:?}"));
            }
        }
    }
    events
}

fn status(engine: u8) -> TxStatus {
    match engine {
        0 => TxStatus::Ok,
        1 => TxStatus::Error,
        2 => TxStatus::Nack,
        _ => unreachable!(),
    }
}

#[test]
fn replays_the_round_2_rig_start() {
    let mut parser = Parser::new();
    let mut fw = Firmware::new();
    let mut events = Vec::new();
    for line in R2_RIG_START.lines() {
        if let Some(r) = line.strip_prefix("tx result ") {
            // The seq of the last transmit the firmware passed on.
            let seq: u8 = events
                .iter()
                .rev()
                .find_map(|e: &String| e.strip_prefix("Transmit { seq: ")?.split(',').next()?.parse().ok())
                .expect("a transmit in flight");
            let mut out = Vec::new();
            assert!(fw.tx_result(seq, status(r.parse().unwrap()), &mut out));
            // The driver's code, in hex: 0x10 acknowledged, 0x12 not acknowledged.
            events.push(format!("result {:02x?}", driver_read(&out)));
            continue;
        }
        let (cmd, want) = line.split_once("] <- ").unwrap();
        let cmd = hex_list(cmd.split_once(" [").unwrap().1);
        let mut reply = Vec::new();
        events.extend(answer(&mut parser, &mut fw, &driver_frame(&cmd), &mut reply));
        assert_eq!(driver_read(&reply), [hex_list(want)], "answer to {line}");
    }
    assert_eq!(
        events,
        [
            "SetupDone",
            "Enable(true)",
            "Transmit { seq: 1, bcast: false, frame: [68] }",
            "result [[12]]",
            "Transmit { seq: 2, bcast: false, frame: [68] }",
            "result [[12]]",
            "AckMask(16)",
            "Transmit { seq: 3, bcast: true, frame: [79, 166, 6, 0, 0, 0] }",
            "result [[10]]",
            "Transmit { seq: 4, bcast: true, frame: [79, 132, 32, 0, 4] }",
            "result [[10]]",
            "Transmit { seq: 5, bcast: false, frame: [69, 125] }",
            "result [[12]]",
        ]
    );
    assert!(fw.controlled());
    assert_eq!(fw.ack_mask(), 0x0010);
}

#[test]
fn answers_are_escaped_on_the_wire() {
    let mut fw = Firmware::new();
    let mut reply = Vec::new();
    fw.command(&[0x1f], &mut reply);
    // GET_PHYSICAL_ADDRESS f.f.f.f: each 0xff as MSGESC, 0xfc.
    assert_eq!(reply, [0xff, 0x1f, 0xfd, 0xfc, 0xfd, 0xfc, 0xfe]);
    reply.clear();
    fw.command(&[0x15], &mut reply);
    assert_eq!(reply, [0xff, 0x15, 0x00, 0x0c, 0xfe]);
}

#[test]
fn parser_unescapes_and_resyncs() {
    let mut p = Parser::new();
    let mut cmds = Vec::new();
    // Garbage before MSGSTART, a frame cut short by a new MSGSTART, an empty frame, and a
    // transmit byte of each escaped value.
    let mut bytes = vec![0x01, 0x0b, MSGEND, MSGSTART, 0x0b];
    bytes.extend(driver_frame(&[]));
    for b in [0xfd, 0xfe, 0xff] {
        bytes.extend(driver_frame(&[0x0b, b]));
    }
    bytes.extend(driver_frame(&[0x0a, 0xff, 0xfe]));
    for b in bytes {
        if let Some(c) = p.feed(b) {
            cmds.push(c.to_vec());
        }
    }
    assert_eq!(cmds, [vec![0x0b, 0xfd], vec![0x0b, 0xfe], vec![0x0b, 0xff], vec![0x0a, 0xff, 0xfe]]);
}

#[test]
fn set_controlled_and_ack_mask_are_cached_and_passed_on() {
    let mut fw = Firmware::new();
    let mut reply = Vec::new();
    assert_eq!(fw.command(&[0x18, 0x01], &mut reply), Some(Event::Enable(true)));
    assert_eq!(fw.command(&[0x0a, 0x80, 0x10], &mut reply), Some(Event::AckMask(0x8010)));
    assert!(fw.controlled());
    assert_eq!(fw.ack_mask(), 0x8010);
    assert_eq!(fw.command(&[0x0a, 0x00, 0x00], &mut reply), Some(Event::AckMask(0)));
    assert_eq!(fw.command(&[0x18, 0x00], &mut reply), Some(Event::Enable(false)));
    assert!(!fw.controlled());
    assert_eq!(fw.ack_mask(), 0);
    assert_eq!(driver_read(&reply), [[0x08, 0x18], [0x08, 0x0a], [0x08, 0x0a], [0x08, 0x18]]);
}

/// Sends one transmit's command sequence; its seq.
fn transmit(fw: &mut Firmware, frame: &[u8], bcast: bool) -> u8 {
    let mut reply = Vec::new();
    assert_eq!(fw.command(&[0x0d, 0x07], &mut reply), None);
    assert_eq!(fw.command(&[0x0e, u8::from(bcast)], &mut reply), None);
    let (last, head) = frame.split_last().unwrap();
    for &b in head {
        assert_eq!(fw.command(&[0x0b, b], &mut reply), None);
    }
    let Some(Event::Transmit { seq, bcast: b, frame: f }) = fw.command(&[0x0c, *last], &mut reply) else {
        panic!("no transmit");
    };
    assert_eq!((b, f), (bcast, frame));
    assert_eq!(driver_read(&reply).len(), frame.len() + 2);
    seq
}

fn result(fw: &mut Firmware, seq: u8, st: TxStatus) -> Option<u8> {
    let mut out = Vec::new();
    let done = fw.tx_result(seq, st, &mut out);
    assert_eq!(done, !out.is_empty());
    done.then(|| driver_read(&out)[0][0])
}

#[test]
fn transmit_results_map_to_the_drivers_codes() {
    let mut fw = Firmware::new();
    let seq = transmit(&mut fw, &[0x40, 0x04], false);
    assert_eq!(result(&mut fw, seq, TxStatus::Ok), Some(0x10));
    let seq = transmit(&mut fw, &[0x40, 0x04], false);
    assert_eq!(result(&mut fw, seq, TxStatus::Nack), Some(0x12));
    let seq = transmit(&mut fw, &[0x40, 0x04], false);
    assert_eq!(result(&mut fw, seq, TxStatus::Error), Some(0x11));
    // The driver drops FAILED_ACK for a broadcast: a broadcast NACK is a line failure.
    let seq = transmit(&mut fw, &[0x4f, 0x82, 0x20, 0x00], true);
    assert_eq!(result(&mut fw, seq, TxStatus::Nack), Some(0x11));
    let seq = transmit(&mut fw, &[0x4f, 0x82, 0x20, 0x00], true);
    assert_eq!(result(&mut fw, seq, TxStatus::Ok), Some(0x10));
}

#[test]
fn exactly_one_result_per_transmit() {
    let mut fw = Firmware::new();
    let first = transmit(&mut fw, &[0x44], false);
    assert_eq!(result(&mut fw, first.wrapping_add(1), TxStatus::Ok), None);
    assert_eq!(result(&mut fw, first, TxStatus::Nack), Some(0x12));
    // A second result for the same transmit (the holder's bound, then the daemon's).
    assert_eq!(result(&mut fw, first, TxStatus::Ok), None);
    // A transmit that replaces one still in flight: the old one's result is late.
    let a = transmit(&mut fw, &[0x44], false);
    let b = transmit(&mut fw, &[0x40, 0x8f], false);
    assert_ne!(a, b);
    assert_eq!(result(&mut fw, a, TxStatus::Ok), None);
    assert_eq!(result(&mut fw, b, TxStatus::Ok), Some(0x10));
}

#[test]
fn reset_keeps_the_sequence_counter() {
    let mut fw = Firmware::new();
    let mut reply = Vec::new();
    fw.command(&[0x18, 0x01], &mut reply);
    fw.command(&[0x0a, 0x00, 0x10], &mut reply);
    let old = transmit(&mut fw, &[0x40, 0x36], false);
    fw.reset();
    assert!(!fw.controlled());
    assert_eq!(fw.ack_mask(), 0);
    // The reset dropped the transmit in flight.
    assert_eq!(result(&mut fw, old, TxStatus::Ok), None);
    let new = transmit(&mut fw, &[0x44], false);
    assert_ne!(new, old);
    assert_eq!(result(&mut fw, old, TxStatus::Ok), None);
    assert_eq!(result(&mut fw, new, TxStatus::Ok), Some(0x10));
}

#[test]
fn sequence_numbers_wrap() {
    let mut fw = Firmware::new();
    let mut last: u8 = 0;
    for _ in 0..300 {
        let seq = transmit(&mut fw, &[0x44], false);
        assert_eq!(seq, last.wrapping_add(1));
        last = seq;
        assert_eq!(result(&mut fw, seq, TxStatus::Ok), Some(0x10));
    }
}

#[test]
fn received_frames_for_the_driver() {
    let mut out = Vec::new();
    rx_frames(&[0x0f, 0x36], &mut out);
    assert_eq!(out, [0xff, 0x05, 0x0f, 0xfe, 0xff, 0x86, 0x36, 0xfe]);
    out.clear();
    // A one-byte frame (a poll) is FRAME_START with FRAME_EOM; data bytes are escaped.
    rx_frames(&[0x04], &mut out);
    rx_frames(&[0x0f, 0x87, 0xff, 0xfd], &mut out);
    assert_eq!(
        driver_read(&out),
        [vec![0x85, 0x04], vec![0x05, 0x0f], vec![0x06, 0x87], vec![0x06, 0xff], vec![0x86, 0xfd]]
    );
}

/// A temporary `/sys` with `bus/cec/devices` linking to `cecN` below serio ports, removed on drop.
struct Sys(PathBuf);

impl Sys {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("nvdpcec-test-pulse8-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("bus/cec/devices")).unwrap();
        Sys(root)
    }

    /// `devices/<parent>/<cec>` with the parent's `description` and `id/{id,extra}`.
    fn cec(&self, cec: &str, parent: &str, description: &str, id: &str, extra: &str) {
        let dir = self.0.join("devices").join(parent);
        fs::create_dir_all(dir.join(cec)).unwrap();
        fs::create_dir_all(dir.join("id")).unwrap();
        fs::write(dir.join("description"), description).unwrap();
        fs::write(dir.join("id/id"), id).unwrap();
        fs::write(dir.join("id/extra"), extra).unwrap();
        symlink(format!("../../../devices/{parent}/{cec}"), self.cec_dir().join(cec)).unwrap();
    }

    fn cec_dir(&self) -> PathBuf {
        self.0.join("bus/cec/devices")
    }
}

impl Drop for Sys {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn node_serio_tag_reads_the_serio_ports_tag() {
    let sys = Sys::new("tag");
    sys.cec("cec0", "serio1", "Serial port\n", "2a\n", "01\n");
    sys.cec("cec1", "serio2", "Serial port\n", "00\n", "00\n");
    sys.cec("cec2", "pci0000:00/0000:00:02.0/i2c-3", "i2c adapter\n", "00\n", "00\n");
    let d = sys.cec_dir();
    assert_eq!(node_serio_tag(&d, "cec0"), Some(((0x2a, 0x01), "serio1".to_owned())));
    assert_eq!(node_serio_tag(&d, "cec1"), Some(((0, 0), "serio2".to_owned())));
    assert_eq!(node_serio_tag(&d, "cec2"), None);
    assert_eq!(node_serio_tag(&d, "cec3"), None);
}
