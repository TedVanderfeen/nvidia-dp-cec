// SPDX-License-Identifier: GPL-2.0-or-later
//! The daemon's adapter table (`daemon/src/registry.rs`) over a real `HolderLink` whose other
//! end is a `FakeHolder`, with the DRM connector lookup in a temporary sysfs tree and a
//! display-less RM session (every AUX request fails there): registration in the scan that finds
//! a display, with or without its DRM connector and never again for one (R1), naming, physical
//! address, fresh handles per registration, the GPU index each entry carries, a registration
//! without a free handle and the holder's `F` retried with one log line (R4), the holder's `A`,
//! the unregister delay, a full table, and requests and transmits without AUX while a display is
//! missing.

use std::fs;

use crate::discover::UNREGISTER_DELAY_MS;
use crate::dpcd::{DP_DS_PORT_TYPE_HDMI, DP_RECEIVER_CAP_SIZE};
use crate::engine::{DisplayFacts, Signals};
use crate::fake::{hdmi_edid as edid, FakeHost};
use crate::fake_drm::DrmTree;
use crate::fake_holder::{link, sent, FakeHolder};
use crate::fake_rm::FakeRm;
use crate::holder_proto::{Msg, TxStatus};
use crate::host::{Level, PciAddr};
use crate::registry::{Registry, MAX_ADAPTERS};
use crate::rm::session::Session;
use crate::sys;
use crate::tunnel::Probe;

const PCI: PciAddr = PciAddr { domain: 0, bus: 1, devfn: 0 };
const PCI2: PciAddr = PciAddr { domain: 0, bus: 2, devfn: 0 };
const KEY: &str = "0000:01:00.0/0x00000100";
const INVALID: u16 = 0xffff;
/// `EACCES`.
const EACCES: i32 = 13;

/// A CEC-capable DP-HDMI branch (tunneling and snooping capable).
fn facts(pci: PciAddr, display_id: u32) -> DisplayFacts {
    DisplayFacts {
        pci,
        display_id,
        cec_cap: 0x03,
        dpcd_rev: 0x12,
        hdmi_branch: true,
        ident: [0x00, 0x1c, 0xf8, b'1', b'7', b'5', 0, 0, 0, 0x10, 0x01, 0x02],
    }
}

/// The probe behind `d` (the table keeps it for the engine's scan only).
fn probe(d: &DisplayFacts) -> Probe {
    let mut caps = [0; DP_RECEIVER_CAP_SIZE];
    caps[0] = d.dpcd_rev;
    Probe { caps, is_branch: d.hdmi_branch, ds_port0: DP_DS_PORT_TYPE_HDMI, ident: d.ident, cec_cap: d.cec_cap }
}

/// The table, the holder at the other end of its link, and what the engine's scan would pass it.
struct Table {
    reg: Registry,
    holder: FakeHolder,
    host: FakeHost,
    drm: DrmTree,
    s: Session<FakeRm>,
    sig: Signals,
    /// The (GPU index, display id) of every entry that left the table.
    forgotten: Vec<(usize, u32)>,
}

impl Table {
    /// An empty table with the default unregister delay and an empty DRM tree.
    fn new() -> Self {
        Self::with_delay(Some(UNREGISTER_DELAY_MS))
    }

    /// As [`Table::new`], with an unregister delay of `delay` ms (None: never).
    fn with_delay(delay: Option<u64>) -> Self {
        let (l, holder) = link();
        let drm = DrmTree::new();
        let host = FakeHost::new();
        let s = FakeRm::new(620, Vec::new()).session(&host);
        let reg = Registry::new(l, delay, drm.root().to_path_buf(), drm.cec_root());
        Table { reg, holder, host, drm, s, sig: Signals::new(), forgotten: Vec::new() }
    }

    /// As the scan does for a CEC-capable display on GPU index `gpu`: its entry, new if needed,
    /// is seen with `edid`. Returns its handle; None while it is not registered or without room.
    fn seen(&mut self, gpu: usize, d: &DisplayFacts, edid: Option<&[u8]>) -> Option<u8> {
        let i = match self.reg.position(gpu, d.display_id) {
            Some(i) => i,
            None => self.reg.insert(gpu, *d, probe(d))?,
        };
        self.reg.seen(i, *d, edid, &self.host);
        self.reg.adapters[i].handle
    }

    /// The end of a scan at `now` that read every GPU's displays.
    fn scan_done(&mut self, now: u64) -> Option<u64> {
        self.scan_done_of(now, u32::MAX)
    }

    /// The end of a scan at `now` that read the displays of the GPUs in `scanned`.
    fn scan_done_of(&mut self, now: u64, scanned: u32) -> Option<u64> {
        let forgotten = &mut self.forgotten;
        self.reg.scan_done(now, scanned, |gpu, id| forgotten.push((gpu, id)), &self.host)
    }

    /// What the daemon sent the holder since the last call.
    fn got(&mut self) -> Vec<(u8, String)> {
        self.holder.flushed(&mut self.reg.link)
    }

    /// The holder sends `msg` for `port`; the daemon reads and handles it.
    fn holder_sends(&mut self, port: u8, msg: Msg<'_>) {
        self.holder.send(port, msg);
        assert!(self.reg.link.read().unwrap());
        self.reg.holder_events(&self.s, &mut self.sig, false, sys::boot_offset_ms(), &self.host);
    }

    /// The handle of display `display_id` on GPU index `gpu`.
    fn handle(&self, gpu: usize, display_id: u32) -> Option<u8> {
        self.reg.adapters[self.reg.position(gpu, display_id)?].handle
    }

    /// How many log messages at `level` contain `text`.
    fn count(&self, level: Level, text: &str) -> usize {
        self.host.logs.borrow().iter().filter(|(l, m)| *l == level && m.contains(text)).count()
    }

    /// `card0` on [`PCI`] with `card0-DP-1` showing `edid`.
    fn dp1(&self, edid: &[u8]) {
        self.drm.card(0, "0000:01:00.0");
        self.drm.connector("card0-DP-1", edid, Some("95\n"));
    }
}

/// A table with display 0x100 registered on handle 1 with connector DP-1.
fn registered() -> (Table, DisplayFacts, Vec<u8>) {
    let mut t = Table::new();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    t.dp1(&e);
    assert_eq!(t.seen(0, &d, Some(&e)), Some(1));
    assert_eq!(t.scan_done(0), None);
    t.got();
    (t, d, e)
}

#[test]
fn registers_at_once_with_the_connector() {
    let mut t = Table::new();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    t.dp1(&e);
    assert_eq!(t.seen(0, &d, Some(&e)), Some(1));
    assert_eq!(t.got(), [sent(1, Msg::Open { key: KEY }), sent(1, Msg::PhysAddr { pa: 0x1000 })]);
    let line = "NVIDIA DP-1: GPU 0000:01:00.0 display 0x100, DRM card0 connector DP-1";
    assert!(t.host.logged(Level::Info, line));
    assert!(t.host.logged(
        Level::Info,
        "NVIDIA DP-1: DP-HDMI branch OUI 001cf8 id \"175\" hw 0x10 fw 0x1.0x2, DPCD rev 0x12, CEC caps 0x3"
    ));
    assert!(t.host.logged(Level::Info, "NVIDIA DP-1: physical address 1.0.0.0 (DEL)"));
    assert_eq!(t.scan_done(0), None);

    // Later scans: no registration again, nothing changes.
    for now in [500, 1000, 60_000] {
        assert_eq!(t.seen(0, &d, Some(&e)), Some(1));
        assert_eq!(t.scan_done(now), None);
    }
    assert_eq!(t.got(), []);
    assert_eq!(t.count(Level::Info, line), 1);

    // A new EDID with another physical address.
    assert_eq!(t.seen(0, &d, Some(&edid(0x2000))), Some(1));
    assert_eq!(t.got(), [sent(1, Msg::PhysAddr { pa: 0x2000 })]);
    assert!(t.host.logged(Level::Info, "NVIDIA DP-1: physical address 2.0.0.0 (DEL)"));

    // A scan that didn't read the unchanged EDID keeps the physical address.
    assert_eq!(t.seen(0, &d, None), Some(1));
    assert_eq!(t.scan_done(60_500), None);
    assert_eq!(t.got(), []);
    assert_eq!(t.seen(0, &d, Some(&edid(0x2000))), Some(1));
    assert_eq!(t.got(), []);
}

#[test]
fn registers_at_once_without_a_connector_and_keeps_the_port_when_one_shows_up() {
    // R1: no wait for the DRM connector, no registration again for it.
    let e = edid(0x1000);
    type Setup = fn(&DrmTree, &[u8]);
    let cases: [(&str, Setup, Setup); 3] = [
        (
            "no DRM connector has its EDID",
            |t, _| t.card(0, "0000:01:00.0"),
            |t, e| t.connector("card0-DP-1", e, None),
        ),
        ("no DRM device", |_, _| {}, |t, e| {
            t.card(0, "0000:01:00.0");
            t.connector("card0-DP-1", e, None);
        }),
        (
            "several DRM connectors have its EDID",
            |t, e| {
                t.card(0, "0000:01:00.0");
                t.connector("card0-DP-1", e, None);
                t.connector("card0-DP-2", e, None);
            },
            |t, _| fs::remove_dir_all(t.root().join("card0-DP-2")).unwrap(),
        ),
    ];
    for (why, before, after) in cases {
        let mut t = Table::new();
        let d = facts(PCI, 0x100);
        before(&t.drm, &e);
        assert_eq!(t.seen(1, &d, Some(&e)), Some(1), "{why}");
        assert_eq!(t.scan_done(0), None, "{why}: nothing to rescan for");
        assert_eq!(t.got(), [sent(1, Msg::Open { key: KEY }), sent(1, Msg::PhysAddr { pa: 0x1000 })], "{why}");
        assert_eq!(t.reg.adapters[0].gpu, 1, "{why}: the GPU index the scan passed");
        assert!(t.host.logged(Level::Info, &format!("NVIDIA DP 0x100: GPU 0000:01:00.0 display 0x100, {why}")));

        after(&t.drm, &e);
        for now in [500, 10_000, 60_000] {
            assert_eq!(t.seen(1, &d, Some(&e)), Some(1), "{why}");
            assert_eq!(t.scan_done(now), None, "{why}");
        }
        assert_eq!(t.got(), [], "{why}");
        assert!(!t.host.logged(Level::Info, "connector DP-1"), "{why}");
    }
}

#[test]
fn caps_change_keeps_the_port() {
    let (mut t, d, e) = registered();
    // Multiple-LA capability appears: pulse8-cec has one LA either way.
    let d2 = DisplayFacts { cec_cap: 0x07, ..d };
    assert_eq!(t.seen(0, &d2, Some(&e)), Some(1));
    assert_eq!(t.got(), []);
}

#[test]
fn missing_display_loses_its_phys_addr_and_is_unregistered_after_the_delay() {
    let (mut t, d, e) = registered();
    assert_eq!(UNREGISTER_DELAY_MS, 60_000, "Decision 6");
    // Each scan asks for the next one by the unregister deadline.
    let deadline = 500 + UNREGISTER_DELAY_MS;
    assert_eq!(t.scan_done(500), Some(deadline));
    assert_eq!(t.got(), [sent(1, Msg::PhysAddr { pa: INVALID })]);
    assert!(t.host.logged(Level::Info, "NVIDIA DP-1: display disconnected or no physical address"));
    assert_eq!(t.scan_done(1_000), Some(deadline));
    assert_eq!(t.scan_done(deadline - 1), Some(deadline));
    assert_eq!(t.got(), []);
    assert_eq!(t.forgotten, []);
    assert_eq!(t.scan_done(deadline), None, "nothing waits once it is unregistered");
    assert_eq!(t.got(), [sent(1, Msg::Close)]);
    assert!(t.host.logged(Level::Info, "NVIDIA DP-1: display gone, unregistering the adapter"));
    assert!(t.reg.adapters.is_empty());
    assert_eq!(t.forgotten, [(0, 0x100)]);

    // Plugged in again: a new registration on a fresh handle.
    assert_eq!(t.seen(0, &d, Some(&e)), Some(2));
    assert_eq!(t.got(), [sent(2, Msg::Open { key: KEY }), sent(2, Msg::PhysAddr { pa: 0x1000 })]);
}

#[test]
fn requests_and_transmits_skip_aux_while_the_display_is_missing() {
    // The display-less session fails every request and transmit: a warning means it was tried.
    let (mut t, d, e) = registered();
    t.host.debug = true;
    let send_all = |t: &mut Table, seq: u8| {
        t.holder_sends(1, Msg::Enable { on: true });
        t.holder_sends(1, Msg::AckMask { mask: 0x0010 });
        t.holder_sends(1, Msg::Transmit { seq, bcast: false, frame: &[0x40, 0x04] });
    };
    let warnings = |t: &Table| t.host.logs.borrow().iter().filter(|(l, _)| *l == Level::Warn).count();
    send_all(&mut t, 5);
    assert_eq!(warnings(&t), 3, "connected: tried and failed");
    assert_eq!(t.got(), [sent(1, Msg::TxResult { seq: 5, status: TxStatus::Error })]);
    // The scan misses the display: nothing goes over AUX, the transmit fails at once, and the
    // requests are kept for the state check.
    t.scan_done(500);
    t.got();
    send_all(&mut t, 6);
    assert_eq!(warnings(&t), 3, "missing: not tried");
    assert_eq!(t.got(), [sent(1, Msg::TxResult { seq: 6, status: TxStatus::Error })]);
    assert!(t.host.logged(Level::Debug, "NVIDIA DP-1: transmit 6 failed: the display is gone"));
    assert!(t.host.logged(Level::Debug, "NVIDIA DP-1: request LogAddrMask(32784) recorded: the display is gone"));
    // Back once a scan reports it.
    assert_eq!(t.seen(0, &d, Some(&e)), Some(1));
    t.scan_done(1_000);
    send_all(&mut t, 7);
    assert_eq!(warnings(&t), 6, "back: tried again");
}

#[test]
fn scan_done_asks_for_the_earliest_of_several_unregister_deadlines() {
    let (mut t, d, e) = registered();
    let (d2, e2) = (facts(PCI2, 0x100), edid(0x2000));
    assert_eq!(t.seen(0, &d, Some(&e)), Some(1));
    assert_eq!(t.seen(1, &d2, Some(&e2)), Some(2));
    assert_eq!(t.scan_done(1_000), None);
    // Display 0x100 goes at 2 s, the other one at 3 s: the earlier deadline wins.
    assert_eq!(t.seen(1, &d2, Some(&e2)), Some(2));
    assert_eq!(t.scan_done(2_000), Some(2_000 + UNREGISTER_DELAY_MS));
    assert_eq!(t.scan_done(3_000), Some(2_000 + UNREGISTER_DELAY_MS));
    // Display 0x100 comes back: only the other deadline is left.
    assert_eq!(t.seen(0, &d, Some(&e)), Some(1));
    assert_eq!(t.scan_done(4_000), Some(3_000 + UNREGISTER_DELAY_MS));
}

#[test]
fn unregister_delay_zero_unregisters_at_the_first_missing_scan() {
    let mut t = Table::with_delay(Some(0));
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    assert_eq!(t.seen(0, &d, Some(&e)), Some(1));
    assert_eq!(t.scan_done(0), None);
    t.got();
    assert_eq!(t.scan_done(500), None);
    assert_eq!(t.got(), [sent(1, Msg::PhysAddr { pa: INVALID }), sent(1, Msg::Close)]);
    assert!(t.reg.adapters.is_empty());
}

#[test]
fn unregister_delay_never_keeps_the_port_of_a_missing_display() {
    let mut t = Table::with_delay(None);
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    assert_eq!(t.seen(0, &d, Some(&e)), Some(1));
    assert_eq!(t.scan_done(0), None);
    t.got();
    // Gone for a day: no rescan request, no unregister; only the physical address goes.
    for now in [500, 60_000, 86_400_000] {
        assert_eq!(t.scan_done(now), None);
    }
    assert_eq!(t.got(), [sent(1, Msg::PhysAddr { pa: INVALID })]);
    // Back: the same port gets its physical address again.
    assert_eq!(t.seen(0, &d, Some(&e)), Some(1));
    assert_eq!(t.got(), [sent(1, Msg::PhysAddr { pa: 0x1000 })]);
}

#[test]
fn short_hpd_cycle_keeps_the_port() {
    let (mut t, d, e) = registered();
    t.scan_done(500);
    assert_eq!(t.seen(0, &d, Some(&e)), Some(1));
    t.scan_done(1_200);
    assert_eq!(t.got(), [sent(1, Msg::PhysAddr { pa: INVALID }), sent(1, Msg::PhysAddr { pa: 0x1000 })]);
    // The debounce restarts with the next absence.
    t.scan_done(2_000);
    t.scan_done(2_000 + UNREGISTER_DELAY_MS - 1);
    assert_eq!(t.got(), [sent(1, Msg::PhysAddr { pa: INVALID })]);
    t.scan_done(2_000 + UNREGISTER_DELAY_MS);
    assert_eq!(t.got(), [sent(1, Msg::Close)]);
}

#[test]
fn registration_without_a_free_handle_is_retried_and_logged_once() {
    // 32 entries never use up 255 handles: take them here.
    let mut t = Table::new();
    let busy: Vec<u8> = (0..255).map(|_| t.reg.link.open("busy").unwrap()).collect();
    t.got();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    for now in [0, 2_000, 4_000] {
        assert_eq!(t.seen(0, &d, Some(&e)), None);
        assert_eq!(t.scan_done(now), None);
    }
    assert_eq!(t.got(), []);
    assert_eq!(
        t.count(
            Level::Warn,
            "GPU 0000:01:00.0 display 0x100: registering the CEC adapter failed (Too many open files"
        ),
        1
    );

    // A handle is free again: registered, its lines at Debug after the failure.
    t.reg.link.forget(busy[0]);
    assert_eq!(t.seen(0, &d, Some(&e)), Some(busy[0]));
    assert_eq!(t.got(), [sent(busy[0], Msg::Open { key: KEY }), sent(busy[0], Msg::PhysAddr { pa: 0x1000 })]);
    assert!(t.host.logged(Level::Debug, "NVIDIA DP 0x100: GPU 0000:01:00.0 display 0x100, no DRM device"));
    assert!(!t.host.logged(Level::Info, "display 0x100, no DRM device"));
}

#[test]
fn holder_open_failure_is_retried_at_the_next_scan_with_one_log_line() {
    // R4: the holder's F comes after the O.
    let (mut t, d, e) = registered();
    t.holder_sends(1, Msg::OpenFailed { errno: EACCES });
    assert_eq!(t.got(), [], "no close: the holder has no port there");
    assert_eq!(t.handle(0, 0x100), None);
    assert_eq!(t.count(Level::Warn, "NVIDIA DP-1: the holder could not open its port (Permission denied"), 1);

    // The next scan registers it again, on a fresh handle, without the registration lines at
    // Info.
    assert_eq!(t.seen(0, &d, Some(&e)), Some(2));
    assert_eq!(t.got(), [sent(2, Msg::Open { key: KEY }), sent(2, Msg::PhysAddr { pa: 0x1000 })]);
    // Failing again with the same errno logs nothing more.
    t.holder_sends(2, Msg::OpenFailed { errno: EACCES });
    assert_eq!(t.seen(0, &d, Some(&e)), Some(3));
    assert_eq!(t.count(Level::Warn, "the holder could not open its port"), 1);
    assert_eq!(t.count(Level::Info, "NVIDIA DP-1: GPU 0000:01:00.0 display 0x100, DRM card0 connector DP-1"), 1);

    // Attached at last: logged once.
    t.holder_sends(3, Msg::Attached { existing: false });
    t.holder_sends(3, Msg::Attached { existing: false });
    assert_eq!(t.count(Level::Info, "NVIDIA DP-1: holder port new"), 2);
    assert_eq!(t.count(Level::Info, "NVIDIA DP-1: the holder opened its port"), 1);
    // A failure after that is new again.
    t.holder_sends(3, Msg::OpenFailed { errno: EACCES });
    assert_eq!(t.count(Level::Warn, "the holder could not open its port"), 2);
}

#[test]
fn a_display_whose_open_failed_is_forgotten_when_it_goes() {
    let (mut t, _, _) = registered();
    t.holder_sends(1, Msg::OpenFailed { errno: EACCES });
    assert_eq!(t.scan_done(500), None, "no port: nothing to wait for");
    assert_eq!(t.got(), []);
    assert!(t.reg.adapters.is_empty());
    assert_eq!(t.forgotten, [(0, 0x100)]);
}

#[test]
fn messages_for_an_unknown_handle_are_ignored() {
    let (mut t, _, _) = registered();
    t.host.debug = true;
    t.holder_sends(7, Msg::OpenFailed { errno: EACCES });
    t.holder_sends(7, Msg::Attached { existing: true });
    assert_eq!(t.got(), []);
    assert_eq!(t.handle(0, 0x100), Some(1));
    assert_eq!(t.count(Level::Debug, "for unknown handle 7"), 2);
    assert!(!t.host.logged(Level::Warn, "could not open"));
}

#[test]
fn handles_are_fresh_per_registration_and_entries_keyed_by_gpu_and_display() {
    let mut t = Table::new();
    let e = edid(0x1000);
    let (a, b) = (facts(PCI, 0x100), facts(PCI2, 0x100));
    assert_eq!(t.seen(0, &a, Some(&e)), Some(1));
    assert_eq!(t.seen(1, &b, Some(&e)), Some(2));
    assert_eq!(
        t.got(),
        [
            sent(1, Msg::Open { key: KEY }),
            sent(1, Msg::PhysAddr { pa: 0x1000 }),
            sent(2, Msg::Open { key: "0000:02:00.0/0x00000100" }),
            sent(2, Msg::PhysAddr { pa: 0x1000 }),
        ]
    );
    assert_eq!((t.reg.adapters[0].gpu, t.reg.adapters[1].gpu), (0, 1));

    // Registering either display again never hands out a handle seen before.
    let mut seen = vec![1, 2];
    let mut last = 1;
    for _ in 1..10 {
        t.holder_sends(last, Msg::OpenFailed { errno: EACCES });
        last = t.seen(0, &a, Some(&e)).unwrap();
        assert!(!seen.contains(&last), "handle {last} reused");
        seen.push(last);
        assert_eq!(t.seen(1, &b, Some(&e)), Some(2));
    }
}

#[test]
fn a_full_table_takes_no_more_displays() {
    let mut t = Table::with_delay(Some(0));
    let e = edid(0x1000);
    for bit in 0..MAX_ADAPTERS as u32 {
        assert_eq!(t.seen(0, &facts(PCI, 1 << bit), Some(&e)), Some(bit as u8 + 1));
    }
    let extra = facts(PCI2, 0x100);
    assert_eq!(t.seen(1, &extra, Some(&e)), None);
    assert_eq!(t.reg.adapters.len(), MAX_ADAPTERS);
    assert_eq!(t.got().len(), 2 * MAX_ADAPTERS, "an O and a P each, nothing for the extra display");
    t.scan_done(0);

    // The displays go away: room again.
    t.scan_done(500);
    assert_eq!(t.forgotten.len(), MAX_ADAPTERS);
    assert_eq!(t.seen(1, &extra, Some(&e)), Some(MAX_ADAPTERS as u8 + 1));
}

#[test]
fn only_entries_with_a_port_are_registered() {
    // The engine services and the daemon's stop idles those only.
    let mut t = Table::with_delay(Some(0));
    let e = edid(0x1000);
    assert_eq!(t.seen(0, &facts(PCI, 0x100), Some(&e)), Some(1));
    assert_eq!(t.seen(0, &facts(PCI, 0x200), Some(&e)), Some(2));
    assert_eq!(t.seen(1, &facts(PCI2, 0x100), Some(&e)), Some(3));
    t.holder_sends(3, Msg::OpenFailed { errno: EACCES });
    let handles: Vec<Option<u8>> = t.reg.adapters.iter().map(|a| a.handle).collect();
    assert_eq!(handles, [Some(1), Some(2), None]);
    t.scan_done(0);
    t.got();
    // The next scan finds display 0x200 gone; with no unregister delay its port goes, and the
    // unregistered entry leaves without a close.
    assert_eq!(t.seen(0, &facts(PCI, 0x100), Some(&e)), Some(1));
    t.scan_done(500);
    assert_eq!(t.got(), [sent(2, Msg::PhysAddr { pa: INVALID }), sent(2, Msg::Close)]);
    let handles: Vec<Option<u8>> = t.reg.adapters.iter().map(|a| a.handle).collect();
    assert_eq!(handles, [Some(1)]);
    assert_eq!(t.forgotten, [(0, 0x200), (1, 0x100)]);
}

#[test]
fn a_scan_that_could_not_read_a_gpu_leaves_its_displays_as_they_were() {
    // No unregister delay: a display a scan misses loses its port at once.
    let mut t = Table::with_delay(Some(0));
    let e = edid(0x1000);
    assert_eq!(t.seen(0, &facts(PCI, 0x100), Some(&e)), Some(1));
    assert_eq!(t.seen(1, &facts(PCI2, 0x100), Some(&e)), Some(2));
    assert_eq!(t.seen(1, &facts(PCI2, 0x200), Some(&e)), Some(3));
    t.scan_done(0);
    t.got();
    // GPU 1's display 0x200 goes missing.
    assert_eq!(t.seen(1, &facts(PCI2, 0x100), Some(&e)), Some(2));
    t.scan_done_of(500, 0b10);
    assert_eq!(t.got(), [sent(3, Msg::PhysAddr { pa: INVALID }), sent(3, Msg::Close)]);
    // Only GPU 0's display list was read: GPU 1's display keeps its port and address.
    assert_eq!(t.seen(0, &facts(PCI, 0x100), Some(&e)), Some(1));
    assert_eq!(t.scan_done_of(1_000, 0b01), None);
    assert_eq!(t.got(), []);
    assert_eq!(t.handle(1, 0x100), Some(2));
    assert!(t.reg.adapters[t.reg.position(1, 0x100).unwrap()].reported);
    assert_eq!(t.forgotten, [(1, 0x200)]);
}

#[test]
fn traffic_reaches_the_registered_ports_only() {
    let (mut t, _, _) = registered();
    let e = edid(0x2000);
    assert_eq!(t.seen(1, &facts(PCI2, 0x100), Some(&e)), Some(2));
    t.holder_sends(2, Msg::OpenFailed { errno: EACCES });
    t.got();
    let Table { reg, .. } = &mut t;
    reg.adapters[0].received(&mut reg.link, &[0x04, 0x36]);
    reg.adapters[1].received(&mut reg.link, &[0x0f]);
    assert_eq!(t.got(), [sent(1, Msg::Rx { frame: &[0x04, 0x36] })]);
    // A transmit whose AUX fails (no GPU here) is answered with an error at once; none for a
    // handle the table doesn't have.
    t.holder_sends(1, Msg::Transmit { seq: 5, bcast: false, frame: &[0x40, 0x04] });
    t.holder_sends(2, Msg::Transmit { seq: 6, bcast: false, frame: &[0x40, 0x04] });
    assert_eq!(t.got(), [sent(1, Msg::TxResult { seq: 5, status: TxStatus::Error })]);
    assert!(t.host.logged(Level::Warn, "NVIDIA DP-1: transmit 5 failed"));
}
