// SPDX-License-Identifier: GPL-2.0-or-later
//! The daemon's display registry against the fake registrar: registration in the scan that finds
//! a display, with or without its DRM connector and never again for one (R1), naming, physical
//! address, fresh ids per registration, the GPU index each registration carries, a failed
//! registration and the holder's `F` retried with one log line (R4), and the unregister delay.

use crate::fake_registrar::{connector, registry, registry_with_delay, Effect, FakeRegistrar};
use crate::discover::{Lookup, UNREGISTER_DELAY_MS};
use crate::registry::DisplayRegistry;
use crate::shared::edid::EDID_BLOCK;
use crate::shared::engine::{AdapterId, DisplayFacts, MAX_ADAPTERS};
use crate::shared::host::{Level, PciAddr};

type Registry = DisplayRegistry<FakeRegistrar>;

const PCI: PciAddr = PciAddr { domain: 0, bus: 1, devfn: 0 };
const PCI2: PciAddr = PciAddr { domain: 0, bus: 2, devfn: 0 };
const INVALID: u16 = 0xffff;
/// `EACCES`.
const EACCES: i32 = 13;

fn id(n: u32) -> AdapterId {
    AdapterId::new(n).unwrap()
}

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

/// An EDID of manufacturer "DEL" with physical address `pa` in its HDMI VSDB.
fn edid(pa: u16) -> Vec<u8> {
    let mut e = vec![0u8; 2 * EDID_BLOCK];
    e[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
    e[8] = 0x10;
    e[9] = 0xac;
    e[126] = 1;
    let c = &mut e[EDID_BLOCK..];
    c[0] = 0x02;
    c[1] = 0x03;
    c[2] = 10;
    c[4..10].copy_from_slice(&[0x65, 0x03, 0x0c, 0x00, (pa >> 8) as u8, pa as u8]);
    e
}

/// The effects since the last call.
fn effects(r: &mut Registry) -> Vec<Effect> {
    std::mem::take(&mut r.registrar_mut().effects)
}

/// How many log messages at `level` contain `text`.
fn count(r: &Registry, level: Level, text: &str) -> usize {
    r.registrar().logs.borrow().iter().filter(|(l, m)| *l == level && m.contains(text)).count()
}

fn register_effect(n: u32, serial: u32, gpu: usize, facts: DisplayFacts, name: &str) -> Effect {
    Effect::Register { id: id(n), serial, gpu, facts, name: name.into() }
}

/// A registry with display 0x100 registered as id 1 with connector DP-1.
fn registered() -> (Box<Registry>, DisplayFacts, Vec<u8>) {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    r.registrar_mut().set_connector(PCI, &e, Ok(connector(0, "DP-1")));
    assert_eq!(r.display_seen(0, &d, Some(&e)), Some(id(1)));
    assert_eq!(r.scan_done(0), None);
    effects(&mut r);
    (r, d, e)
}

#[test]
fn registers_at_once_with_the_connector() {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    r.registrar_mut().set_connector(PCI, &e, Ok(connector(0, "DP-1")));
    assert_eq!(r.display_seen(0, &d, Some(&e)), Some(id(1)));
    assert_eq!(effects(&mut r), [register_effect(1, 1, 0, d, "NVIDIA DP-1"), Effect::PhysAddr { id: id(1), pa: 0x1000 }]);
    assert!(r.registrar().logged(Level::Info, "NVIDIA DP-1: GPU 0000:01:00.0 display 0x100, DRM card0 connector DP-1"));
    assert!(r.registrar().logged(
        Level::Info,
        "NVIDIA DP-1: DP-HDMI branch OUI 001cf8 id \"175\" hw 0x10 fw 0x1.0x2, DPCD rev 0x12, CEC caps 0x3"
    ));
    assert!(r.registrar().logged(Level::Info, "NVIDIA DP-1: physical address 1.0.0.0 (DEL)"));
    assert_eq!(r.scan_done(0), None);
    assert_eq!(r.adapter(id(1)).map(|a| a.serial), Some(1));

    // Later scans: no lookup for a registered adapter, nothing changes.
    let lookups = r.registrar().lookups.get();
    for t in [500, 1000, 60_000] {
        assert_eq!(r.display_seen(0, &d, Some(&e)), Some(id(1)));
        assert_eq!(r.scan_done(t), None);
    }
    assert_eq!(r.registrar().lookups.get(), lookups);
    assert_eq!(effects(&mut r), []);

    // A new EDID with another physical address.
    assert_eq!(r.display_seen(0, &d, Some(&edid(0x2000))), Some(id(1)));
    assert_eq!(effects(&mut r), [Effect::PhysAddr { id: id(1), pa: 0x2000 }]);
    assert!(r.registrar().logged(Level::Info, "NVIDIA DP-1: physical address 2.0.0.0 (DEL)"));

    // A scan that didn't read the unchanged EDID keeps the physical address.
    assert_eq!(r.display_seen(0, &d, None), Some(id(1)));
    assert_eq!(r.scan_done(60_500), None);
    assert_eq!(effects(&mut r), []);
    assert_eq!(r.phys_addr(id(1)), Some(0x2000));
}

#[test]
fn registers_at_once_without_a_connector_and_keeps_the_adapter_when_one_shows_up() {
    // R1: no wait for the DRM connector, no registration again for it.
    for (lookup, why) in [
        (None, "no DRM connector has its EDID"),
        (Some(Err(Lookup::NoDevice)), "no DRM device"),
        (Some(Err(Lookup::Ambiguous)), "several DRM connectors have its EDID"),
    ] {
        let mut r = registry();
        let (d, e) = (facts(PCI, 0x100), edid(0x1000));
        if let Some(Err(Lookup::NoDevice)) = lookup {
            r.registrar_mut().no_device.push(PCI);
        } else if let Some(l) = lookup {
            r.registrar_mut().set_connector(PCI, &e, l);
        }
        assert_eq!(r.display_seen(1, &d, Some(&e)), Some(id(1)), "{why}");
        assert_eq!(r.scan_done(0), None, "{why}: nothing to rescan for");
        assert_eq!(
            effects(&mut r),
            [register_effect(1, 1, 1, d, "NVIDIA DP 0x100"), Effect::PhysAddr { id: id(1), pa: 0x1000 }],
            "{why}"
        );
        assert!(r.registrar().logged(Level::Info, &format!("NVIDIA DP 0x100: GPU 0000:01:00.0 display 0x100, {why}")));

        r.registrar_mut().no_device.clear();
        r.registrar_mut().set_connector(PCI, &e, Ok(connector(0, "DP-1")));
        for t in [500, 10_000, 60_000] {
            assert_eq!(r.display_seen(1, &d, Some(&e)), Some(id(1)));
            assert_eq!(r.scan_done(t), None);
        }
        assert_eq!(effects(&mut r), [], "{why}");
    }
}

#[test]
fn caps_change_keeps_the_adapter() {
    let (mut r, d, e) = registered();
    // Multiple-LA capability appears: pulse8-cec has one LA either way.
    let d2 = DisplayFacts { cec_cap: 0x07, ..d };
    assert_eq!(r.display_seen(0, &d2, Some(&e)), Some(id(1)));
    assert_eq!(effects(&mut r), []);
}

#[test]
fn missing_display_loses_its_phys_addr_and_is_unregistered_after_the_delay() {
    let (mut r, d, e) = registered();
    assert_eq!(UNREGISTER_DELAY_MS, 60_000, "Decision 6");
    // Each scan asks for the next one by the unregister deadline.
    let deadline = 500 + UNREGISTER_DELAY_MS;
    assert_eq!(r.scan_done(500), Some(deadline));
    assert_eq!(effects(&mut r), [Effect::PhysAddr { id: id(1), pa: INVALID }]);
    assert!(r.registrar().logged(Level::Info, "NVIDIA DP-1: display disconnected or no physical address"));
    assert_eq!(r.scan_done(1_000), Some(deadline));
    assert_eq!(r.scan_done(deadline - 1), Some(deadline));
    assert_eq!(effects(&mut r), []);
    assert_eq!(r.scan_done(deadline), None, "nothing waits once it is unregistered");
    assert_eq!(effects(&mut r), [Effect::Unregister { id: id(1), serial: 1, idle: false }]);
    assert!(r.registrar().logged(Level::Info, "NVIDIA DP-1: display gone, unregistering the adapter"));
    assert!(r.registrar().live.is_empty());

    // Plugged in again: a new registration under a fresh id.
    assert_eq!(r.display_seen(0, &d, Some(&e)), Some(id(2)));
}

#[test]
fn phys_addr_tells_whether_the_display_is_gone() {
    let (mut r, d, e) = registered();
    assert_eq!(r.phys_addr(id(1)), Some(0x1000));
    // The scan misses the display: invalid at once (the framework disables the adapter).
    r.scan_done(500);
    assert_eq!(r.phys_addr(id(1)), Some(INVALID));
    assert_eq!(r.display_seen(0, &d, Some(&e)), Some(id(1)));
    assert_eq!(r.phys_addr(id(1)), Some(0x1000));
    assert_eq!(r.phys_addr(id(2)), None);
}

#[test]
fn scan_done_asks_for_the_earliest_of_several_unregister_deadlines() {
    let (mut r, d, e) = registered();
    let (d2, e2) = (facts(PCI2, 0x100), edid(0x2000));
    assert_eq!(r.display_seen(0, &d, Some(&e)), Some(id(1)));
    assert_eq!(r.display_seen(1, &d2, Some(&e2)), Some(id(2)));
    assert_eq!(r.scan_done(1_000), None);
    // Display 0x100 goes at 2 s, the other one at 3 s: the earlier deadline wins.
    assert_eq!(r.display_seen(1, &d2, Some(&e2)), Some(id(2)));
    assert_eq!(r.scan_done(2_000), Some(2_000 + UNREGISTER_DELAY_MS));
    assert_eq!(r.scan_done(3_000), Some(2_000 + UNREGISTER_DELAY_MS));
    // Display 0x100 comes back: only the other deadline is left.
    assert_eq!(r.display_seen(0, &d, Some(&e)), Some(id(1)));
    assert_eq!(r.scan_done(4_000), Some(3_000 + UNREGISTER_DELAY_MS));
}

#[test]
fn unregister_delay_zero_unregisters_at_the_first_missing_scan() {
    let mut r = registry_with_delay(Some(0));
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    assert_eq!(r.display_seen(0, &d, Some(&e)), Some(id(1)));
    assert_eq!(r.scan_done(0), None);
    effects(&mut r);
    assert_eq!(r.scan_done(500), None);
    assert_eq!(
        effects(&mut r),
        [Effect::PhysAddr { id: id(1), pa: INVALID }, Effect::Unregister { id: id(1), serial: 1, idle: false }]
    );
}

#[test]
fn unregister_delay_never_keeps_the_adapter_of_a_missing_display() {
    let mut r = registry_with_delay(None);
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    assert_eq!(r.display_seen(0, &d, Some(&e)), Some(id(1)));
    assert_eq!(r.scan_done(0), None);
    effects(&mut r);
    // Gone for a day: no rescan request, no unregister; only the physical address goes.
    for t in [500, 60_000, 86_400_000] {
        assert_eq!(r.scan_done(t), None);
    }
    assert_eq!(effects(&mut r), [Effect::PhysAddr { id: id(1), pa: INVALID }]);
    // Back: the same adapter gets its physical address again.
    assert_eq!(r.display_seen(0, &d, Some(&e)), Some(id(1)));
    assert_eq!(effects(&mut r), [Effect::PhysAddr { id: id(1), pa: 0x1000 }]);
}

#[test]
fn short_hpd_cycle_keeps_the_adapter() {
    let (mut r, d, e) = registered();
    r.scan_done(500);
    assert_eq!(r.display_seen(0, &d, Some(&e)), Some(id(1)));
    r.scan_done(1_200);
    assert_eq!(effects(&mut r), [Effect::PhysAddr { id: id(1), pa: INVALID }, Effect::PhysAddr { id: id(1), pa: 0x1000 }]);
    // The debounce restarts with the next absence.
    r.scan_done(2_000);
    r.scan_done(2_000 + UNREGISTER_DELAY_MS - 1);
    assert_eq!(effects(&mut r), [Effect::PhysAddr { id: id(1), pa: INVALID }]);
    r.scan_done(2_000 + UNREGISTER_DELAY_MS);
    assert_eq!(effects(&mut r), [Effect::Unregister { id: id(1), serial: 1, idle: false }]);
}

#[test]
fn failed_registration_is_retried_and_logged_once() {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    r.registrar_mut().register_err = Some(-24);
    for t in [0, 2_000, 4_000] {
        assert_eq!(r.display_seen(0, &d, Some(&e)), None);
        assert_eq!(r.scan_done(t), None);
    }
    assert!(effects(&mut r).iter().all(|e| matches!(e, Effect::RegisterFailed { err: -24, .. })));
    assert_eq!(count(&r, Level::Warn, "GPU 0000:01:00.0 display 0x100: registering the CEC adapter failed"), 1);

    r.registrar_mut().register_err = None;
    let got = r.display_seen(0, &d, Some(&e)).expect("registered");
    assert_eq!(effects(&mut r).len(), 2);
    assert_eq!(r.adapter(got).map(|a| a.id), Some(got));
}

#[test]
fn holder_open_failure_is_retried_at_the_next_scan_with_one_log_line() {
    // R4: the holder's F comes after register returned.
    let (mut r, d, e) = registered();
    r.open_failed(id(1), EACCES);
    assert_eq!(effects(&mut r), [Effect::OpenFailed { id: id(1), serial: 1 }]);
    assert!(r.adapter(id(1)).is_none());
    assert!(r.registrar().live.is_empty());
    assert_eq!(count(&r, Level::Warn, "NVIDIA DP-1: the holder could not open its port"), 1);

    // The next scan registers it again, under a fresh id, without the registration lines at Info.
    assert_eq!(r.display_seen(0, &d, Some(&e)), Some(id(2)));
    assert_eq!(effects(&mut r), [register_effect(2, 2, 0, d, "NVIDIA DP-1"), Effect::PhysAddr { id: id(2), pa: 0x1000 }]);
    // Failing again with the same errno logs nothing more.
    r.open_failed(id(2), EACCES);
    assert_eq!(r.display_seen(0, &d, Some(&e)), Some(id(3)));
    assert_eq!(count(&r, Level::Warn, "the holder could not open its port"), 1);
    assert_eq!(count(&r, Level::Info, "NVIDIA DP-1: GPU 0000:01:00.0 display 0x100, DRM card0 connector DP-1"), 1);

    // Attached at last: logged once.
    r.attached(id(3));
    r.attached(id(3));
    assert_eq!(count(&r, Level::Info, "NVIDIA DP-1: the holder opened its port"), 1);
    // A failure after that is new again.
    r.open_failed(id(3), EACCES);
    assert_eq!(count(&r, Level::Warn, "the holder could not open its port"), 2);
}

#[test]
fn a_display_whose_open_failed_is_forgotten_when_it_goes() {
    let (mut r, _, _) = registered();
    r.open_failed(id(1), EACCES);
    effects(&mut r);
    assert_eq!(r.scan_done(500), None, "no adapter: nothing to wait for");
    assert_eq!(effects(&mut r), []);
}

#[test]
fn open_failure_or_attach_of_an_unknown_id_is_ignored() {
    let (mut r, _, _) = registered();
    r.open_failed(id(7), EACCES);
    r.attached(id(7));
    assert_eq!(effects(&mut r), []);
    assert!(r.adapter(id(1)).is_some());
}

#[test]
fn ids_are_fresh_per_registration_and_keyed_by_gpu_and_display() {
    let mut r = registry();
    let e = edid(0x1000);
    let (a, b) = (facts(PCI, 0x100), facts(PCI2, 0x100));
    assert_eq!(r.display_seen(0, &a, Some(&e)), Some(id(1)));
    assert_eq!(r.display_seen(1, &b, Some(&e)), Some(id(2)));
    assert!(matches!(&effects(&mut r)[..], [Effect::Register { gpu: 0, .. }, _, Effect::Register { gpu: 1, .. }, _]));

    // Registering either adapter again never hands out an id seen before.
    let mut seen = vec![1, 2];
    let mut last = 1;
    for _ in 1..10 {
        r.open_failed(id(last), EACCES);
        last = r.display_seen(0, &a, Some(&e)).unwrap().0.get();
        assert!(!seen.contains(&last), "id {last} reused");
        seen.push(last);
        assert_eq!(r.display_seen(1, &b, Some(&e)), Some(id(2)));
    }
}

#[test]
fn a_full_registry_takes_no_more_displays() {
    let mut r = registry();
    let e = edid(0x1000);
    r.registrar_mut().register_err = Some(-24);
    for bit in 0..MAX_ADAPTERS as u32 {
        assert_eq!(r.display_seen(0, &facts(PCI, 1 << bit), Some(&e)), None);
    }
    r.registrar_mut().register_err = None;
    let extra = facts(PCI2, 0x100);
    let lookups = r.registrar().lookups.get();
    assert_eq!(r.display_seen(1, &extra, Some(&e)), None);
    assert_eq!(r.registrar().lookups.get(), lookups);
    r.scan_done(0);

    // The unregistered displays go away: room again (the failed attempts used ids 1 to 32).
    r.scan_done(500);
    assert_eq!(r.display_seen(1, &extra, Some(&e)), Some(id(MAX_ADAPTERS as u32 + 1)));
}

#[test]
fn adapters_lists_the_registered_adapters_only() {
    // The daemon idles every adapter through it when it stops.
    let mut r = registry_with_delay(Some(0));
    let e = edid(0x1000);
    assert_eq!(r.display_seen(0, &facts(PCI, 0x100), Some(&e)), Some(id(1)));
    assert_eq!(r.display_seen(0, &facts(PCI, 0x200), Some(&e)), Some(id(2)));
    r.registrar_mut().register_err = Some(-24);
    assert_eq!(r.display_seen(0, &facts(PCI2, 0x100), Some(&e)), None);
    let ids: Vec<u32> = r.adapters().map(|a| a.id.0.get()).collect();
    assert_eq!(ids, [1, 2]);
    // The next scan finds display 0x200 gone; with no unregister delay its adapter goes.
    r.scan_done(0);
    assert_eq!(r.display_seen(0, &facts(PCI, 0x100), Some(&e)), Some(id(1)));
    r.scan_done(500);
    let ids: Vec<u32> = r.adapters().map(|a| a.id.0.get()).collect();
    assert_eq!(ids, [1]);
}

#[test]
fn traffic_reaches_the_registered_adapter_only() {
    let (mut r, _, _) = registered();
    r.received(id(1), &[0x04, 0x36]);
    r.tx_done(id(1), 2);
    r.received(id(7), &[0x0f]);
    r.tx_done(id(7), 0);
    assert_eq!(effects(&mut r), [Effect::Received { id: id(1), msg: vec![0x04, 0x36] }, Effect::TxDone { id: id(1), status: 2 }]);
}
