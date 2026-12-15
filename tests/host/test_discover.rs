// SPDX-License-Identifier: MIT
//! Adapter names, physical addresses, the wait for the DRM connector and the
//! unregister debounce of the RM backend's display scan.

use crate::logic::discover::*;
use Registration::{Pending, WithConnector, WithoutConnector};
use crate::shared::edid::EDID_BLOCK;

#[test]
fn names_match_the_helper() {
    assert_eq!(name_str(&adapter_name(Some(b"DP-1\0junk"), 0x200)), "NVIDIA DP-1");
    assert_eq!(name_str(&adapter_name(None, 0x200)), "NVIDIA DP 0x200");
    assert_eq!(name_str(&adapter_name(Some(b""), 0x800)), "NVIDIA DP 0x800");
    // "NVIDIA %.20s"
    let long = adapter_name(Some(b"DP-123456789012345678901234"), 1);
    assert_eq!(name_str(&long), "NVIDIA DP-12345678901234567");
    assert_eq!(long[NAME_LEN - 1], 0);
    assert_eq!(name_str(&adapter_name(Some(b"DP\x011"), 1)), "NVIDIA DP?1");
}

#[test]
fn phys_addr_is_invalid_without_a_vsdb() {
    assert_eq!(phys_addr(&[]), 0xffff);
    let mut e = [0u8; 2 * EDID_BLOCK];
    e[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
    assert_eq!(phys_addr(&e), 0xffff);
    e[126] = 1;
    let c = &mut e[EDID_BLOCK..];
    c[0] = 0x02;
    c[1] = 0x03;
    let vsdb = [0x65, 0x03, 0x0c, 0x00, 0x21, 0x00];
    c[4..10].copy_from_slice(&vsdb);
    c[2] = 10;
    assert_eq!(phys_addr(&e), 0x2100);
}

/// A connector the lookup found.
const CONN: Connector = Connector { card_no: 0, id: 95, name: *b"DP-1\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0" };

fn lookup(l: Result<Connector, Lookup>) -> impl FnOnce() -> Result<Connector, Lookup> {
    move || l
}

fn no_lookup() -> Result<Connector, Lookup> {
    panic!("looked up the connector of an adapter that has it");
}

#[test]
fn adapters_are_unregistered_after_a_second_missing() {
    for reg in [WithConnector, WithoutConnector] {
        let mut s = Slot::default();
        assert!(!s.missing(10_000, reg));
        assert!(!s.missing(10_999, reg));
        assert!(s.missing(11_000, reg));
    }
}

#[test]
fn reappearing_restarts_the_debounce() {
    let mut s = Slot::default();
    assert!(!s.missing(0, WithConnector));
    assert_eq!(s.seen(4_000, WithConnector, no_lookup), Action::Keep);
    assert!(!s.missing(5_000, WithConnector), "a short HPD cycle keeps the adapter");
    assert!(s.missing(6_000, WithConnector));
}

#[test]
fn connector_found_at_once_registers() {
    let mut s = Slot::default();
    assert_eq!(s.seen(0, Pending, lookup(Ok(CONN))), Action::Register);
    assert_eq!(s.seen(5_000, WithConnector, no_lookup), Action::Keep);
}

#[test]
fn connector_found_late_registers_with_it() {
    // HDMI replug: the RM has the display ~0.6 s before nvidia-drm has the EDID.
    let mut s = Slot::default();
    assert_eq!(s.seen(100_000, Pending, lookup(Err(Lookup::NotFound))), Action::WaitConnector);
    let t = 100_000 + CONNECTOR_RESCAN_MS;
    assert_eq!(s.seen(t, Pending, lookup(Err(Lookup::NotFound))), Action::WaitConnector);
    let t = t + CONNECTOR_RESCAN_MS;
    assert_eq!(s.seen(t, Pending, lookup(Ok(CONN))), Action::Register);
}

#[test]
fn connector_never_found_registers_without_it_after_the_wait() {
    let mut s = Slot::default();
    let t0 = 50_000;
    assert_eq!(s.seen(t0, Pending, lookup(Err(Lookup::NotFound))), Action::WaitConnector);
    assert_eq!(
        s.seen(t0 + CONNECTOR_WAIT_MS - 1, Pending, lookup(Err(Lookup::NotFound))),
        Action::WaitConnector
    );
    assert_eq!(s.seen(t0 + CONNECTOR_WAIT_MS, Pending, lookup(Err(Lookup::NotFound))), Action::Register);
    // Registering failed: the next scan tries again at once.
    assert_eq!(
        s.seen(t0 + CONNECTOR_WAIT_MS + 5_000, Pending, lookup(Err(Lookup::NotFound))),
        Action::Register
    );
    // Registered without connector info: kept while there is none ...
    for l in [Lookup::NotFound, Lookup::NoDevice, Lookup::Ambiguous] {
        assert_eq!(s.seen(t0 + 30_000, WithoutConnector, lookup(Err(l))), Action::Keep);
    }
    // ... and registered again once it shows up.
    assert_eq!(s.seen(t0 + 35_000, WithoutConnector, lookup(Ok(CONN))), Action::Reregister);
}

#[test]
fn display_gone_while_waiting_forgets_it() {
    let mut s = Slot::default();
    assert_eq!(s.seen(0, Pending, lookup(Err(Lookup::NotFound))), Action::WaitConnector);
    // Gone before its connector appeared: forgotten at once, nothing registered.
    assert!(s.missing(3_000, Pending));
    // Back later as a new display: a full wait again, not an expired one.
    let mut s = Slot::default();
    assert_eq!(s.seen(12_000, Pending, lookup(Err(Lookup::NotFound))), Action::WaitConnector);
    assert_eq!(s.seen(21_999, Pending, lookup(Err(Lookup::NotFound))), Action::WaitConnector);
    assert_eq!(s.seen(22_000, Pending, lookup(Ok(CONN))), Action::Register);
}

#[test]
fn no_drm_device_waits_without_running_the_connector_clock() {
    let mut s = Slot::default();
    assert_eq!(s.seen(0, Pending, lookup(Err(Lookup::NoDevice))), Action::WaitDevice);
    assert_eq!(s.seen(60_000, Pending, lookup(Err(Lookup::NoDevice))), Action::WaitDevice);
    // The DRM card is there but still probing its connectors.
    assert_eq!(s.seen(65_000, Pending, lookup(Err(Lookup::NotFound))), Action::WaitConnector);
    assert_eq!(s.seen(74_999, Pending, lookup(Err(Lookup::NotFound))), Action::WaitConnector);
    assert_eq!(s.seen(75_000, Pending, lookup(Err(Lookup::NotFound))), Action::Register);
}

#[test]
fn several_matching_connectors_register_without_waiting() {
    let mut s = Slot::default();
    assert_eq!(s.seen(0, Pending, lookup(Err(Lookup::Ambiguous))), Action::Register);
}
