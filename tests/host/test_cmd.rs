// SPDX-License-Identifier: GPL-2.0-or-later
//! The daemon's `probe` and `test-tx` (`daemon/src/cmd.rs`) against `FakeRm`: `probe` prints
//! each display's DRM connector or why there is none and a driver's own CEC adapter, and
//! `test-tx` restores the adapter's control and mask, broadcast bit kept (F11), however the
//! exchange ends, and leaves a GPU whose driver has its own CEC adapter alone.

use std::cell::Cell;

use crate::cmd::{probe, test_tx};
use crate::discover::{Connector, Lookup};
use crate::dpcd::*;
use crate::fake::{FakeHost, NACK};
use crate::fake_rm::{FakeDisplay, FakeGpu, FakeRm, OR_PROTOCOL_TMDS_A};
use crate::host::{Level, PciAddr};
use crate::rm::session::Session;

const TV: u32 = 0x0100;
const BAD: u32 = 0x0200;
const MONITOR: u32 = 0x0400;
const HDMI: u32 = 0x0800;
const IDENT: &[u8; DP_DEVICE_ID_LEN] = b"\x00\x1c\xf87218\0\0\x10\x01\x02";

/// An EDID with manufacturer "TCL" and an HDMI VSDB with physical address 2.0.0.0 (as
/// test_edid.rs).
fn tv_edid() -> Vec<u8> {
    let mut e = vec![0u8; 256];
    e[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
    e[8] = 0x50;
    e[9] = 0x6c;
    e[126] = 1;
    let c = &mut e[128..];
    c[0] = 0x02;
    c[1] = 0x03;
    let body = [0x43, 0x10, 0x04, 0x03, 0x65, 0x03, 0x0c, 0x00, 0x20, 0x00];
    c[4..4 + body.len()].copy_from_slice(&body);
    c[2] = (4 + body.len()) as u8;
    e
}

/// A DP→HDMI adapter with CEC tunnelling (CH7218-like) and the TV's EDID.
fn cec_display(id: u32) -> FakeDisplay {
    let mut d = FakeDisplay::dp(id);
    d.edid = tv_edid();
    let f = &mut d.dpcd;
    f.set(DP_DPCD_REV, 0x14);
    f.set(DP_DOWNSTREAMPORT_PRESENT, DP_DWN_STRM_PORT_PRESENT);
    f.set(DP_DOWNSTREAM_PORT_0, DP_DS_PORT_TYPE_HDMI);
    f.mem[DP_BRANCH_OUI as usize..][..DP_DEVICE_ID_LEN].copy_from_slice(IDENT);
    f.set(DP_CEC_TUNNELING_CAPABILITY, DP_CEC_TUNNELING_CAPABLE | DP_CEC_SNOOPING_CAPABLE);
    d
}

/// A session of `rm` with every GPU set up.
fn session(rm: &FakeRm, host: &FakeHost) -> Session<FakeRm> {
    rm.session(host)
}

fn pci(bus: u32, devfn: u32) -> PciAddr {
    PciAddr { domain: 0, bus, devfn }
}

/// No GPU's driver has a CEC adapter of its own.
fn no_driver_cec(_: PciAddr) -> Option<String> {
    None
}

#[test]
fn probe_prints_gpus_displays_and_adapters() {
    let mut a = FakeGpu::new(0xa00, 0, 0x01);
    let mut bad = FakeDisplay::dp(BAD);
    bad.dpcd.script(&[NACK]);
    let mut monitor = FakeDisplay::dp(MONITOR);
    monitor.dpcd.set(DP_DPCD_REV, 0x12);
    let mut hdmi = cec_display(HDMI);
    hdmi.protocol = OR_PROTOCOL_TMDS_A;
    a.displays = vec![cec_display(TV), bad, monitor, hdmi];
    let mut b = FakeGpu::new(0xb00, 1, 0x02);
    b.has_display = false;
    b.device_id = 0x1234;
    let mut c = FakeGpu::new(0xc00, 2, 0x03);
    c.device_id = 0x5678;
    let rm = FakeRm::new(620, vec![a, b, c]);
    let host = FakeHost::new();
    let s = session(&rm, &host);

    // The TV's EDID is on connector DP-1 of card 0 on GPU 0000:01:00.0.
    let looked_up = std::cell::RefCell::new(Vec::new());
    let connector = |pci: PciAddr, edid: &[u8]| {
        looked_up.borrow_mut().push((pci, edid.len()));
        if edid == tv_edid().as_slice() {
            Ok(Connector { card_no: 0, name: *b"DP-1\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0" })
        } else {
            Err(Lookup::NotFound)
        }
    };
    let mut out = Vec::new();
    probe(&mut out, "620.85.02", &s, &connector, &no_driver_cec, &host).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "NVIDIA driver 620.85.02\n\
         GPU 0000:01:00.0 [10de:2684]\n\
         \x20 DP display 0x00000100: DPCD 1.4, adapter 7218 (OUI 001cf8, HW 1.0, FW 1.2 / 0x01.0x02) -> HDMI\n\
         \x20   CEC tunneling: yes, snooping\n\
         \x20   DRM connector: DP-1 (card 0)\n\
         \x20   EDID: 256 bytes, manufacturer TCL, CEC physical address 2.0.0.0\n\
         \x20 DP display 0x00000200: DPCD unreadable (Input/output error)\n\
         \x20 DP display 0x00000400: DPCD 1.2, sink unnamed (OUI 000000, HW 0.0, FW 0.0 / 0x00.0x00)\n\
         \x20   CEC tunneling: no\n\
         \x20   DRM connector: not found (no connector has this EDID)\n\
         \x20   EDID: not cached by the driver\n\
         GPU 0000:02:00.0 [10de:1234] (unavailable)\n\
         GPU 0000:03:00.0 [10de:5678]\n\
         \x20 no connected DisplayPort displays\n\
         1 CEC-capable adapter found\n"
    );
    // Read-only: no AUX write to any display.
    rm.with(|st| assert!(st.gpus[0].displays.iter().all(|d| d.dpcd.writes.is_empty())));
    // Looked up on the display's GPU, with RM's EDID.
    assert_eq!(looked_up.into_inner(), [(pci(0x01, 0), 256), (pci(0x01, 0), 0)]);
}

#[test]
fn probe_says_why_a_display_has_no_drm_connector() {
    let mut a = FakeGpu::new(0xa00, 0, 0x01);
    a.displays = vec![cec_display(TV)];
    let rm = FakeRm::new(620, vec![a]);
    let host = FakeHost::new();
    let s = session(&rm, &host);
    for (why, line) in [
        (Lookup::NoDevice, "DRM connector: none (no DRM device for this GPU)"),
        (Lookup::Ambiguous, "DRM connector: ambiguous (several connectors have this EDID)"),
    ] {
        let mut out = Vec::new();
        probe(&mut out, "620.85.02", &s, &|_, _| Err(why), &no_driver_cec, &host).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains(&format!("    CEC tunneling: yes, snooping\n    {line}\n    EDID: 256 bytes")), "{out}");
    }
}

#[test]
fn probe_names_the_drivers_own_cec_adapter() {
    let mut a = FakeGpu::new(0xa00, 0, 0x01);
    a.displays = vec![cec_display(TV)];
    let mut b = FakeGpu::new(0xb00, 1, 0x02);
    b.displays = vec![cec_display(TV)];
    let rm = FakeRm::new(620, vec![a, b]);
    let host = FakeHost::new();
    let s = session(&rm, &host);
    let driver_cec = |p: PciAddr| (p == pci(0x01, 0)).then(|| "cec0".to_owned());
    let mut out = Vec::new();
    probe(&mut out, "620.85.02", &s, &|_, _| Err(Lookup::NotFound), &driver_cec, &host).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(
        out.starts_with(
            "NVIDIA driver 620.85.02\n\
             GPU 0000:01:00.0 [10de:2684]\n\
             \x20 NVIDIA driver's own CEC adapter: /dev/cec0 (nvidia-dp-cecd leaves this GPU to it)\n\
             \x20 DP display 0x00000100: "
        ),
        "{out}"
    );
    assert_eq!(out.matches("own CEC adapter").count(), 1, "{out}");
    assert!(out.ends_with(
        "2 CEC-capable adapters found\n\
         The NVIDIA driver provides DisplayPort CEC itself here: use its /dev/cecN; nvidia-dp-cec is not needed\n"
    ));
}

/// `test-tx` on one adapter whose control and mask start at `ctl` and `mask`; `tv` makes the TV
/// answer on the first listening round. Returns (exit code, output, the adapter's writes).
fn run_test_tx(ctl: u8, mask: u16, tv: bool) -> (u8, String, Vec<(u32, Vec<u8>)>) {
    let mut a = FakeGpu::new(0xa00, 0, 0x01);
    let mut d = cec_display(TV);
    d.dpcd.set(DP_CEC_TUNNELING_CONTROL, ctl);
    d.dpcd.mem[DP_CEC_LOGICAL_ADDRESS_MASK as usize..][..2].copy_from_slice(&mask.to_le_bytes());
    a.displays = vec![d];
    let rm = FakeRm::new(620, vec![a]);
    let host = FakeHost::new();
    let s = session(&rm, &host);

    let rounds = Cell::new(0);
    let stop = || {
        rounds.set(rounds.get() + 1);
        if rounds.get() == 1 && tv {
            // The TV acknowledges and reports its power status: 0 -> 4, on.
            rm.with(|st| {
                let f = &mut st.gpus[0].displays[0].dpcd;
                f.set(DP_CEC_RX_MESSAGE_INFO, DP_CEC_RX_MESSAGE_ENDED | 2);
                f.mem[DP_CEC_RX_MESSAGE_BUFFER as usize..][..3].copy_from_slice(&[0x04, 0x90, 0x00]);
                f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_RX_MESSAGE_INFO_VALID | DP_CEC_TX_MESSAGE_SENT);
            });
        }
        rounds.get() > 3
    };
    let mut out = Vec::new();
    let rc = test_tx(&mut out, &s, &no_driver_cec, &host, &stop).unwrap();
    let writes = rm.with(|st| st.gpus[0].displays[0].dpcd.writes.clone());
    (rc, String::from_utf8(out).unwrap(), writes)
}

#[test]
fn test_tx_reports_the_reply_and_restores_with_broadcast() {
    let (rc, out, writes) = run_test_tx(0x00, 0x0000, true);
    assert_eq!(rc, 0);
    assert_eq!(
        out,
        "adapter: display 0x00000100\n\
         saved state: control 0x00, logical address mask 0x0000\n\
         \x20   0.000 s tx 4 -> 0: 40:8f\n\
         \x20   0.000 s tx result: sent (TV acknowledged)\n\
         \x20   0.000 s rx 0 -> 4: 04:90:00  (Report Power Status: on)\n\
         1 message received; the TV answered\n\
         restored adapter state: control 0x00, logical address mask 0x8000\n"
    );
    // Logical address 4 with broadcast while testing; the message; then control before mask, the
    // mask keeping the broadcast bit (F11).
    assert!(writes.contains(&(DP_CEC_LOGICAL_ADDRESS_MASK, vec![0x10, 0x80])));
    assert!(writes.contains(&(DP_CEC_TX_MESSAGE_BUFFER, vec![0x40, 0x8f])));
    assert_eq!(
        writes[writes.len() - 2..],
        [(DP_CEC_TUNNELING_CONTROL, vec![0x00]), (DP_CEC_LOGICAL_ADDRESS_MASK, vec![0x00, 0x80])]
    );
}

#[test]
fn test_tx_without_a_reply_still_restores() {
    let (rc, out, writes) = run_test_tx(DP_CEC_TUNNELING_ENABLE, 0x8010, false);
    assert_eq!(rc, 1);
    assert!(out.contains("no transmit result within 2 s\n0 messages received; no power-status reply from the TV\n"));
    assert!(out.ends_with("restored adapter state: control 0x01, logical address mask 0x8010\n"));
    assert_eq!(
        writes[writes.len() - 2..],
        [(DP_CEC_TUNNELING_CONTROL, vec![DP_CEC_TUNNELING_ENABLE]), (DP_CEC_LOGICAL_ADDRESS_MASK, vec![0x10, 0x80])]
    );
}

#[test]
fn test_tx_needs_a_cec_adapter() {
    let mut a = FakeGpu::new(0xa00, 0, 0x01);
    a.displays = vec![FakeDisplay::dp(MONITOR)];
    let rm = FakeRm::new(620, vec![a]);
    let host = FakeHost::new();
    let s = session(&rm, &host);
    let mut out = Vec::new();
    assert_eq!(test_tx(&mut out, &s, &no_driver_cec, &host, &|| false).unwrap(), 2);
    assert!(out.is_empty());
    assert!(host.logged(Level::Err, "no CEC-capable adapter found"));
}

#[test]
fn test_tx_leaves_a_gpu_whose_driver_has_its_own_cec_adapter() {
    let mut a = FakeGpu::new(0xa00, 0, 0x01);
    a.displays = vec![cec_display(TV)];
    let rm = FakeRm::new(620, vec![a]);
    let host = FakeHost::new();
    let s = session(&rm, &host);
    let mut out = Vec::new();
    let driver_cec = |_: PciAddr| Some("cec0".to_owned());
    assert_eq!(test_tx(&mut out, &s, &driver_cec, &host, &|| false).unwrap(), 2);
    assert!(out.is_empty());
    assert!(host.logged(Level::Info, "GPU 0000:01:00.0: skipped, the NVIDIA driver has its own CEC adapter /dev/cec0"));
    // not even probed
    rm.with(|st| assert_eq!(st.gpus[0].displays[0].dpcd.calls, 0));
}
