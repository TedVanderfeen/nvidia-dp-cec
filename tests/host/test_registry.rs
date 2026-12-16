// SPDX-License-Identifier: MIT
//! The helper's display registry against the fake registrar: the connector wait and the late
//! connector of F33/F45, the re-attach of a stopped helper's connector-less adapter when the wait
//! starts, kernels without `connector_id`, naming, physical address, caps changes,
//! fresh ids per registration, the GPU index each registration carries, and the unregister delay.

use crate::fake_registrar::{connector, registry, registry_with_delay, Effect, FakeRegistrar};
use crate::discover::{Lookup, CONNECTOR_RESCAN_MS, CONNECTOR_WAIT_MS, UNREGISTER_DELAY_MS};
use crate::registry::DisplayRegistry;
use crate::shared::edid::EDID_BLOCK;
use crate::shared::engine::{AdapterId, DisplayFacts, MAX_ADAPTERS};
use crate::shared::host::{Level, PciAddr};

type Registry = DisplayRegistry<FakeRegistrar>;

const PCI: PciAddr = PciAddr { domain: 0, bus: 1, devfn: 0 };
const PCI2: PciAddr = PciAddr { domain: 0, bus: 2, devfn: 0 };
const INVALID: u16 = 0xffff;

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
fn count(r: &mut Registry, level: Level, text: &str) -> usize {
    r.registrar().logs.borrow().iter().filter(|(l, m)| *l == level && m.contains(text)).count()
}

fn register_effect(n: u32, serial: u32, gpu: usize, facts: DisplayFacts, name: &str, conn: Option<&str>) -> Effect {
    Effect::Register { id: id(n), serial, gpu, facts, name: name.into(), conn: conn.map(|c| connector(0, 95, c)) }
}

/// A registry with display 0x100 registered as id 1 with connector DP-1 at time 0.
fn registered() -> (Box<Registry>, DisplayFacts, Vec<u8>) {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    r.registrar_mut().set_connector(PCI, &e, Ok(connector(0, 95, "DP-1")));
    assert_eq!(r.display_seen(0, 0, &d, &e), Some(id(1)));
    assert_eq!(r.scan_done(0), None);
    effects(&mut r);
    (r, d, e)
}

#[test]
fn registers_at_once_with_the_connector() {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    r.registrar_mut().set_connector(PCI, &e, Ok(connector(0, 95, "DP-1")));
    assert_eq!(r.display_seen(0, 0, &d, &e), Some(id(1)));
    assert_eq!(
        effects(&mut r),
        [register_effect(1, 1, 0, d, "NVIDIA DP-1", Some("DP-1")), Effect::PhysAddr { id: id(1), pa: 0x1000 }]
    );
    assert!(r.registrar().logged(Level::Info, "NVIDIA DP-1: GPU 0000:01:00.0 display 0x100, DRM card0 connector 95"));
    assert!(r.registrar().logged(
        Level::Info,
        "NVIDIA DP-1: DP-HDMI branch OUI 001cf8 id \"175\" hw 0x10 fw 0x1.0x2, DPCD rev 0x12, CEC caps 0x3"
    ));
    assert!(r.registrar().logged(Level::Info, "NVIDIA DP-1: physical address 1.0.0.0 (DEL)"));
    assert_eq!(r.scan_done(0), None);
    assert_eq!(r.adapter(id(1)).map(|a| a.serial), Some(1));

    // Later scans: no lookup for an adapter with its connector, nothing changes.
    let lookups = r.registrar().lookups.get();
    for t in [500, 1000, 60_000] {
        assert_eq!(r.display_seen(t, 0, &d, &e), Some(id(1)));
        assert_eq!(r.scan_done(t), None);
    }
    assert_eq!(r.registrar().lookups.get(), lookups);
    assert_eq!(effects(&mut r), []);

    // A new EDID with another physical address.
    assert_eq!(r.display_seen(61_000, 0, &d, &edid(0x2000)), Some(id(1)));
    assert_eq!(effects(&mut r), [Effect::PhysAddr { id: id(1), pa: 0x2000 }]);
    assert!(r.registrar().logged(Level::Info, "NVIDIA DP-1: physical address 2.0.0.0 (DEL)"));
}

#[test]
fn waits_for_the_connector_then_registers_without_it() {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    let t0 = 3_000;
    let mut t = t0;
    while t < t0 + CONNECTOR_WAIT_MS {
        assert_eq!(r.display_seen(t, 0, &d, &e), None, "at {t}");
        assert_eq!(r.scan_done(t), Some(t + CONNECTOR_RESCAN_MS));
        t += CONNECTOR_RESCAN_MS;
    }
    assert_eq!(effects(&mut r), []);
    assert_eq!(
        count(&mut r, Level::Info, "GPU 0000:01:00.0 display 0x100: no DRM connector has its EDID yet; waiting up to 10 s for it"),
        1
    );

    assert_eq!(r.display_seen(t, 0, &d, &e), Some(id(1)));
    assert_eq!(r.scan_done(t), None, "no rescan request once registered");
    assert_eq!(
        effects(&mut r),
        [register_effect(1, 1, 0, d, "NVIDIA DP 0x100", None), Effect::PhysAddr { id: id(1), pa: 0x1000 }]
    );
    assert!(r.registrar().logged(
        Level::Info,
        "NVIDIA DP 0x100: GPU 0000:01:00.0 display 0x100, no DRM connector has its EDID; registered without connector info"
    ));

    // An adapter without connector info looks the connector up every scan, without a rescan
    // request.
    let lookups = r.registrar().lookups.get();
    assert_eq!(r.display_seen(t + 2_000, 0, &d, &e), Some(id(1)));
    assert_eq!(r.scan_done(t + 2_000), None);
    assert_eq!(r.registrar().lookups.get(), lookups + 1);
    assert_eq!(effects(&mut r), []);
}

#[test]
fn late_connector_registers_again_with_a_fresh_id() {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    assert_eq!(r.display_seen(0, 0, &d, &e), None);
    r.scan_done(0);
    assert_eq!(r.display_seen(CONNECTOR_WAIT_MS, 0, &d, &e), Some(id(1)));
    r.scan_done(CONNECTOR_WAIT_MS);
    effects(&mut r);

    // nvidia-drm read the EDID late (F33): unregister with idle, register under a new id.
    r.registrar_mut().set_connector(PCI, &e, Ok(connector(0, 95, "DP-1")));
    assert_eq!(r.display_seen(CONNECTOR_WAIT_MS + 500, 0, &d, &e), Some(id(2)));
    assert_eq!(
        effects(&mut r),
        [
            Effect::Unregister { id: id(1), serial: 1, idle: true },
            register_effect(2, 2, 0, d, "NVIDIA DP-1", Some("DP-1")),
            Effect::PhysAddr { id: id(2), pa: 0x1000 },
        ]
    );
    assert!(r.registrar().logged(Level::Info, "NVIDIA DP 0x100: DRM connector found, registering again with connector info"));
    assert!(r.adapter(id(1)).is_none());
    assert_eq!(r.adapter(id(2)).map(|a| a.serial), Some(2));
}

#[test]
fn waits_for_the_drm_device_without_a_rescan_request() {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    r.registrar_mut().no_device.push(PCI);
    for t in [0, 5_000, 60_000] {
        assert_eq!(r.display_seen(t, 0, &d, &e), None);
        assert_eq!(r.scan_done(t), None, "the regular rescan suffices");
    }
    assert_eq!(count(&mut r, Level::Info, "GPU 0000:01:00.0 display 0x100: no DRM device yet; registering at a later scan"), 1);

    // The card appears without the connector: the connector wait starts now.
    r.registrar_mut().no_device.clear();
    assert_eq!(r.display_seen(65_000, 0, &d, &e), None);
    assert_eq!(r.scan_done(65_000), Some(65_000 + CONNECTOR_RESCAN_MS));
    assert_eq!(r.display_seen(65_000 + CONNECTOR_WAIT_MS - 1, 0, &d, &e), None);
    r.registrar_mut().set_connector(PCI, &e, Ok(connector(0, 95, "DP-1")));
    assert_eq!(r.display_seen(65_000 + CONNECTOR_WAIT_MS, 0, &d, &e), Some(id(1)));
    assert_eq!(
        effects(&mut r),
        [register_effect(1, 1, 0, d, "NVIDIA DP-1", Some("DP-1")), Effect::PhysAddr { id: id(1), pa: 0x1000 }]
    );
}

#[test]
fn ambiguous_connector_registers_at_once_without_it() {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    r.registrar_mut().set_connector(PCI, &e, Err(Lookup::Ambiguous));
    assert_eq!(r.display_seen(0, 0, &d, &e), Some(id(1)));
    assert_eq!(r.scan_done(0), None);
    assert_eq!(
        effects(&mut r),
        [register_effect(1, 1, 0, d, "NVIDIA DP 0x100", None), Effect::PhysAddr { id: id(1), pa: 0x1000 }]
    );
    assert!(r.registrar().logged(Level::Info, "several DRM connectors have its EDID; registered without connector info"));
}

#[test]
fn orphan_without_connector_is_reattached_at_the_first_scan() {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    r.registrar_mut().orphans.push(d);
    assert_eq!(r.display_seen(0, 0, &d, &e), Some(id(1)));
    assert_eq!(r.scan_done(0), None, "no connector wait");
    assert_eq!(
        effects(&mut r),
        [
            Effect::Reattach { id: id(1), serial: 1, gpu: 0, name: "NVIDIA DP 0x100".into() },
            Effect::PhysAddr { id: id(1), pa: 0x1000 }
        ]
    );
    assert!(r.registrar().logged(
        Level::Info,
        "NVIDIA DP 0x100: GPU 0000:01:00.0 display 0x100, re-attached to the module's orphaned adapter without connector info"
    ));
    assert_eq!(count(&mut r, Level::Info, "waiting up to"), 0);
    // Later scans keep it and keep looking for the connector, without re-attaching again.
    let lookups = r.registrar().lookups.get();
    assert_eq!(r.display_seen(500, 0, &d, &e), Some(id(1)));
    assert_eq!(effects(&mut r), []);
    assert_eq!(r.registrar().lookups.get(), lookups + 1);
    assert_eq!(r.registrar().reattaches.get(), 1);
}

#[test]
fn reattached_adapter_registers_again_once_the_connector_shows_up() {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    r.registrar_mut().orphans.push(d);
    assert_eq!(r.display_seen(0, 0, &d, &e), Some(id(1)));
    effects(&mut r);
    r.registrar_mut().set_connector(PCI, &e, Ok(connector(0, 95, "DP-1")));
    assert_eq!(r.display_seen(500, 0, &d, &e), Some(id(2)));
    assert_eq!(
        effects(&mut r),
        [
            Effect::Unregister { id: id(1), serial: 1, idle: true },
            register_effect(2, 2, 0, d, "NVIDIA DP-1", Some("DP-1")),
            Effect::PhysAddr { id: id(2), pa: 0x1000 }
        ]
    );
    assert!(r.registrar().logged(Level::Info, "NVIDIA DP 0x100: DRM connector found, registering again with connector info"));
}

#[test]
fn without_a_matching_orphan_the_connector_wait_runs_with_one_attempt() {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    // Orphans of another display, and of this one with other CEC caps, are not this adapter.
    r.registrar_mut().orphans.extend([facts(PCI, 0x200), DisplayFacts { cec_cap: 0x07, ..d }]);
    let mut t = 0;
    while t < CONNECTOR_WAIT_MS {
        assert_eq!(r.display_seen(t, 0, &d, &e), None, "at {t}");
        assert_eq!(r.scan_done(t), Some(t + CONNECTOR_RESCAN_MS));
        t += CONNECTOR_RESCAN_MS;
    }
    // Tried when the wait started only, not at the NotFound rescans.
    assert_eq!(r.registrar().reattaches.get(), 1);
    assert_eq!(effects(&mut r), []);
    // Registered as before, under the first id.
    assert_eq!(r.display_seen(t, 0, &d, &e), Some(id(1)));
    assert_eq!(
        effects(&mut r),
        [register_effect(1, 1, 0, d, "NVIDIA DP 0x100", None), Effect::PhysAddr { id: id(1), pa: 0x1000 }]
    );
    assert_eq!(r.registrar().orphans.len(), 2, "the module's other orphans are untouched");
    assert_eq!(r.registrar().reattaches.get(), 1);
}

#[test]
fn a_display_back_after_its_wait_was_forgotten_tries_again() {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    assert_eq!(r.display_seen(0, 0, &d, &e), None);
    r.scan_done(0);
    // Gone while waiting: forgotten. Back: a new wait, and with it a new attempt.
    assert_eq!(r.scan_done(500), None);
    r.registrar_mut().orphans.push(d);
    assert_eq!(r.display_seen(1_000, 0, &d, &e), Some(id(1)));
    assert_eq!(r.registrar().reattaches.get(), 2);
}

#[test]
fn failed_reattach_is_logged_and_the_connector_wait_runs() {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    r.registrar_mut().orphans.push(d);
    r.registrar_mut().reattach_err = Some(-5);
    assert_eq!(r.display_seen(0, 0, &d, &e), None);
    assert_eq!(r.scan_done(0), Some(CONNECTOR_RESCAN_MS));
    assert!(r.registrar().logged(
        Level::Warn,
        "GPU 0000:01:00.0 display 0x100: re-attaching the module's orphaned adapter failed (-5); waiting for the DRM connector"
    ));
    assert_eq!(count(&mut r, Level::Info, "no DRM connector has its EDID yet; waiting up to 10 s for it"), 1);
    assert_eq!(r.display_seen(CONNECTOR_RESCAN_MS, 0, &d, &e), None);
    assert_eq!(r.registrar().reattaches.get(), 1);
    assert_eq!(effects(&mut r), []);
}

#[test]
fn no_drm_device_tries_no_reattach_until_the_card_is_there() {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    r.registrar_mut().orphans.push(d);
    r.registrar_mut().no_device.push(PCI);
    for t in [0, 5_000] {
        assert_eq!(r.display_seen(t, 0, &d, &e), None);
        r.scan_done(t);
    }
    assert_eq!(r.registrar().reattaches.get(), 0);
    // The card is there but has no connector with the EDID: the wait starts with the attempt.
    r.registrar_mut().no_device.clear();
    assert_eq!(r.display_seen(10_000, 0, &d, &e), Some(id(1)));
    assert!(matches!(&effects(&mut r)[..], [Effect::Reattach { .. }, Effect::PhysAddr { .. }]));
}

#[test]
fn kernel_without_connector_id_registers_at_once_and_keeps_the_adapter() {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    r.registrar_mut().set_connector(PCI, &e, Err(Lookup::NoConnectorId));
    assert_eq!(r.display_seen(0, 1, &d, &e), Some(id(1)));
    assert_eq!(r.scan_done(0), None, "no connector wait: waiting does not bring connector_id");
    assert_eq!(
        effects(&mut r),
        [register_effect(1, 1, 1, d, "NVIDIA DP 0x100", None), Effect::PhysAddr { id: id(1), pa: 0x1000 }]
    );
    assert!(r.registrar().logged(
        Level::Info,
        "NVIDIA DP 0x100: GPU 0000:01:00.0 display 0x100, the kernel has no DRM connector_id in sysfs (before Linux 6.5); registered without connector info"
    ));
    // Later scans keep the adapter as it is.
    assert_eq!(r.display_seen(5_000, 1, &d, &e), Some(id(1)));
    assert_eq!(effects(&mut r), []);
}

#[test]
fn caps_change_registers_again_with_a_fresh_id() {
    let (mut r, d, e) = registered();

    // Another ident with the same CEC capabilities: nothing to do.
    let mut d2 = d;
    d2.ident[11] = 0x03;
    assert_eq!(r.display_seen(500, 0, &d2, &e), Some(id(1)));
    assert_eq!(effects(&mut r), []);

    // Multiple-LA capability appears (drm_dp_cec_attach()).
    let mut d3 = d2;
    d3.cec_cap = 0x07;
    assert_eq!(r.display_seen(1_000, 0, &d3, &e), Some(id(2)));
    assert_eq!(
        effects(&mut r),
        [
            Effect::Unregister { id: id(1), serial: 1, idle: true },
            register_effect(2, 2, 0, d3, "NVIDIA DP-1", Some("DP-1")),
            Effect::PhysAddr { id: id(2), pa: 0x1000 },
        ]
    );
    assert!(r.registrar().logged(Level::Info, "NVIDIA DP-1: CEC capabilities changed, registering again"));
    assert!(r.registrar().logged(Level::Info, "CEC caps 0x7"));
}

#[test]
fn missing_display_loses_its_phys_addr_and_is_unregistered_after_the_delay() {
    let (mut r, d, e) = registered();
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
    assert_eq!(r.display_seen(deadline + 1_000, 0, &d, &e), Some(id(2)));
}

#[test]
fn phys_addr_tells_whether_the_display_is_gone() {
    let (mut r, d, e) = registered();
    assert_eq!(r.phys_addr(id(1)), Some(0x1000));
    // The scan misses the display: invalid at once (the framework disables the adapter).
    r.scan_done(500);
    assert_eq!(r.phys_addr(id(1)), Some(INVALID));
    assert_eq!(r.display_seen(1_000, 0, &d, &e), Some(id(1)));
    assert_eq!(r.phys_addr(id(1)), Some(0x1000));
    assert_eq!(r.phys_addr(id(2)), None);
}

#[test]
fn scan_done_asks_for_the_earliest_deadline() {
    let (mut r, _, _) = registered();
    let gone = 500 + UNREGISTER_DELAY_MS;
    assert_eq!(r.scan_done(500), Some(gone));
    // A second display waits for its connector: the 500 ms rescan comes first ...
    let (d2, e2) = (facts(PCI, 0x200), edid(0x2000));
    assert_eq!(r.display_seen(1_000, 0, &d2, &e2), None);
    assert_eq!(r.scan_done(1_000), Some(1_000 + CONNECTOR_RESCAN_MS));
    // ... until the unregister deadline is nearer.
    let t = gone - CONNECTOR_RESCAN_MS / 2;
    assert_eq!(r.display_seen(t, 0, &d2, &e2), None);
    assert_eq!(r.scan_done(t), Some(gone));
}

#[test]
fn scan_done_asks_for_the_earliest_of_several_unregister_deadlines() {
    let (mut r, d, e) = registered();
    let (d2, e2) = (facts(PCI2, 0x100), edid(0x2000));
    r.registrar_mut().set_connector(PCI2, &e2, Err(Lookup::Ambiguous));
    assert_eq!(r.display_seen(1_000, 0, &d, &e), Some(id(1)));
    assert_eq!(r.display_seen(1_000, 1, &d2, &e2), Some(id(2)));
    assert_eq!(r.scan_done(1_000), None);
    // Display 0x100 goes at 2 s, the other one at 3 s: the earlier deadline wins.
    assert_eq!(r.display_seen(2_000, 1, &d2, &e2), Some(id(2)));
    assert_eq!(r.scan_done(2_000), Some(2_000 + UNREGISTER_DELAY_MS));
    assert_eq!(r.scan_done(3_000), Some(2_000 + UNREGISTER_DELAY_MS));
    // Display 0x100 comes back: only the other deadline is left.
    assert_eq!(r.display_seen(4_000, 0, &d, &e), Some(id(1)));
    assert_eq!(r.scan_done(4_000), Some(3_000 + UNREGISTER_DELAY_MS));
}

#[test]
fn unregister_delay_zero_unregisters_at_the_first_missing_scan() {
    let mut r = registry_with_delay(Some(0));
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    r.registrar_mut().set_connector(PCI, &e, Ok(connector(0, 95, "DP-1")));
    assert_eq!(r.display_seen(0, 0, &d, &e), Some(id(1)));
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
    r.registrar_mut().set_connector(PCI, &e, Ok(connector(0, 95, "DP-1")));
    assert_eq!(r.display_seen(0, 0, &d, &e), Some(id(1)));
    assert_eq!(r.scan_done(0), None);
    effects(&mut r);
    // Gone for a day: no rescan request, no unregister; only the physical address goes.
    for t in [500, 60_000, 86_400_000] {
        assert_eq!(r.scan_done(t), None);
    }
    assert_eq!(effects(&mut r), [Effect::PhysAddr { id: id(1), pa: INVALID }]);
    // Back: the same adapter gets its physical address again.
    assert_eq!(r.display_seen(86_401_000, 0, &d, &e), Some(id(1)));
    assert_eq!(effects(&mut r), [Effect::PhysAddr { id: id(1), pa: 0x1000 }]);
}

#[test]
fn short_hpd_cycle_keeps_the_adapter() {
    let (mut r, d, e) = registered();
    r.scan_done(500);
    assert_eq!(r.display_seen(1_200, 0, &d, &e), Some(id(1)));
    r.scan_done(1_200);
    assert_eq!(
        effects(&mut r),
        [Effect::PhysAddr { id: id(1), pa: INVALID }, Effect::PhysAddr { id: id(1), pa: 0x1000 }]
    );
    // The debounce restarts with the next absence.
    r.scan_done(2_000);
    r.scan_done(2_000 + UNREGISTER_DELAY_MS - 1);
    assert_eq!(effects(&mut r), [Effect::PhysAddr { id: id(1), pa: INVALID }]);
    r.scan_done(2_000 + UNREGISTER_DELAY_MS);
    assert_eq!(effects(&mut r), [Effect::Unregister { id: id(1), serial: 1, idle: false }]);
}

#[test]
fn waiting_display_is_forgotten_at_once_and_waits_afresh() {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    assert_eq!(r.display_seen(0, 0, &d, &e), None);
    assert!(r.scan_done(0).is_some());
    assert_eq!(r.scan_done(4_000), None, "a missing display waits for nothing");
    assert_eq!(r.display_seen(5_000, 0, &d, &e), None);
    assert_eq!(r.display_seen(5_000 + CONNECTOR_WAIT_MS - 1, 0, &d, &e), None);
    assert_eq!(effects(&mut r), []);
    assert_eq!(r.display_seen(5_000 + CONNECTOR_WAIT_MS, 0, &d, &e), Some(id(1)));
}

#[test]
fn failed_registration_is_retried_and_logged_once() {
    let mut r = registry();
    let (d, e) = (facts(PCI, 0x100), edid(0x1000));
    r.registrar_mut().set_connector(PCI, &e, Ok(connector(0, 95, "DP-1")));
    r.registrar_mut().register_err = Some(-12);
    for t in [0, 2_000, 4_000] {
        assert_eq!(r.display_seen(t, 0, &d, &e), None);
        assert_eq!(r.scan_done(t), None);
    }
    assert!(effects(&mut r).iter().all(|e| matches!(e, Effect::RegisterFailed { err: -12, .. })));
    assert_eq!(count(&mut r, Level::Warn, "GPU 0000:01:00.0 display 0x100: registering the CEC adapter failed (-12)"), 1);

    r.registrar_mut().register_err = None;
    let got = r.display_seen(6_000, 0, &d, &e).expect("registered");
    assert_eq!(effects(&mut r).len(), 2);
    assert_eq!(r.adapter(got).map(|a| a.id), Some(got));
}

#[test]
fn ids_are_fresh_per_registration_and_keyed_by_gpu_and_display() {
    let mut r = registry();
    let e = edid(0x1000);
    r.registrar_mut().set_connector(PCI, &e, Err(Lookup::Ambiguous));
    r.registrar_mut().set_connector(PCI2, &e, Err(Lookup::Ambiguous));
    let (a, b) = (facts(PCI, 0x100), facts(PCI2, 0x100));
    assert_eq!(r.display_seen(0, 0, &a, &e), Some(id(1)));
    assert_eq!(r.display_seen(0, 1, &b, &e), Some(id(2)));
    assert!(matches!(&effects(&mut r)[..], [Effect::Register { gpu: 0, .. }, _, Effect::Register { gpu: 1, .. }, _]));

    // Re-registering either adapter never hands out an id seen before.
    let mut seen = vec![1, 2];
    let mut cap = 0x03;
    for t in 1..10u64 {
        cap ^= 0x04;
        let d = DisplayFacts { cec_cap: cap, ..a };
        let got = r.display_seen(t * 100, 0, &d, &e).unwrap().0.get();
        assert!(!seen.contains(&got), "id {got} reused");
        seen.push(got);
        assert_eq!(r.display_seen(t * 100, 1, &b, &e), Some(id(2)));
    }
}

#[test]
fn a_full_registry_takes_no_more_displays() {
    let mut r = registry();
    let e = edid(0x1000);
    r.registrar_mut().no_device.push(PCI);
    for bit in 0..MAX_ADAPTERS as u32 {
        assert_eq!(r.display_seen(0, 0, &facts(PCI, 1 << bit), &e), None);
    }
    r.registrar_mut().set_connector(PCI2, &e, Ok(connector(0, 95, "DP-1")));
    let extra = facts(PCI2, 0x100);
    let lookups = r.registrar().lookups.get();
    assert_eq!(r.display_seen(0, 1, &extra, &e), None);
    assert_eq!(r.registrar().lookups.get(), lookups);
    r.scan_done(0);

    // The waiting displays go away: room again.
    r.scan_done(500);
    assert_eq!(r.display_seen(1_000, 1, &extra, &e), Some(id(1)));
}

#[test]
fn adapters_lists_the_registered_adapters_only() {
    // The helper idles every adapter through it when it stops.
    let mut r = registry_with_delay(Some(0));
    let e = edid(0x1000);
    r.registrar_mut().set_connector(PCI, &e, Err(Lookup::Ambiguous));
    r.registrar_mut().no_device.push(PCI2);
    assert_eq!(r.display_seen(0, 0, &facts(PCI, 0x100), &e), Some(id(1)));
    assert_eq!(r.display_seen(0, 0, &facts(PCI, 0x200), &e), Some(id(2)));
    assert_eq!(r.display_seen(0, 0, &facts(PCI2, 0x100), &e), None);
    let ids: Vec<u32> = r.adapters().map(|a| a.id.0.get()).collect();
    assert_eq!(ids, [1, 2]);
    // The next scan finds display 0x200 gone; with no unregister delay its adapter goes.
    r.scan_done(0);
    assert_eq!(r.display_seen(500, 0, &facts(PCI, 0x100), &e), Some(id(1)));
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
    assert_eq!(
        effects(&mut r),
        [Effect::Received { id: id(1), msg: vec![0x04, 0x36] }, Effect::TxDone { id: id(1), status: 2 }]
    );
}

