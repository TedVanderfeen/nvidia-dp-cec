// SPDX-License-Identifier: MIT
//! Adapter names, physical addresses, the wait for the DRM connector, the
//! unregister debounce of the display registration, and the uapi 0.3 record
//! that registers an adapter.

use crate::discover::*;
use Registration::{Pending, WithConnector, WithoutConnector};
use crate::shared::edid::EDID_BLOCK;
use crate::shared::engine::DisplayFacts;
use crate::shared::host::PciAddr;
use crate::shared::uapi::{
    NvdpcecAdapterAdd, NVDPCEC_ADD_HAS_CONNECTOR, NVDPCEC_ADD_REATTACH_ONLY, NVDPCEC_CAP_MULTIPLE_LA,
    NVDPCEC_CAP_SNOOPING,
};

const DELAY: Option<u64> = Some(UNREGISTER_DELAY_MS);

#[test]
fn adapter_names() {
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
fn adapters_are_unregistered_after_the_delay_missing() {
    for reg in [WithConnector, WithoutConnector] {
        let mut s = Slot::default();
        assert_eq!(s.unregister_at(DELAY), None);
        assert!(!s.missing(10_000, reg, DELAY));
        assert_eq!(s.unregister_at(DELAY), Some(10_000 + UNREGISTER_DELAY_MS));
        assert!(!s.missing(10_000 + UNREGISTER_DELAY_MS - 1, reg, DELAY));
        assert!(s.missing(10_000 + UNREGISTER_DELAY_MS, reg, DELAY));
    }
}

#[test]
fn reappearing_restarts_the_debounce() {
    let mut s = Slot::default();
    assert!(!s.missing(0, WithConnector, DELAY));
    assert_eq!(s.seen(4_000, WithConnector, no_lookup), Action::Keep);
    assert_eq!(s.unregister_at(DELAY), None);
    assert!(!s.missing(5_000, WithConnector, DELAY), "a short HPD cycle keeps the adapter");
    assert!(!s.missing(5_000 + UNREGISTER_DELAY_MS - 1, WithConnector, DELAY));
    assert!(s.missing(5_000 + UNREGISTER_DELAY_MS, WithConnector, DELAY));
}

#[test]
fn delay_zero_unregisters_at_once_and_none_never() {
    let mut s = Slot::default();
    assert!(s.missing(7_000, WithConnector, Some(0)));
    let mut s = Slot::default();
    assert!(!s.missing(0, WithConnector, None));
    assert!(!s.missing(u64::MAX, WithConnector, None));
    assert_eq!(s.unregister_at(None), None);
}

#[test]
fn unregister_delay_parameter_has_drm_semantics() {
    assert_eq!(unregister_delay_ms(0), Some(0));
    assert_eq!(unregister_delay_ms(5), Some(UNREGISTER_DELAY_MS));
    assert_eq!(unregister_delay_ms(999), Some(999_000));
    assert_eq!(unregister_delay_ms(NEVER_UNREGISTER_S), None);
    assert_eq!(unregister_delay_ms(u32::MAX), None);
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
    assert_eq!(s.seen(100_000, Pending, lookup(Err(Lookup::NotFound))), Action::TryReattach);
    let t = 100_000 + CONNECTOR_RESCAN_MS;
    assert_eq!(s.seen(t, Pending, lookup(Err(Lookup::NotFound))), Action::WaitConnector);
    let t = t + CONNECTOR_RESCAN_MS;
    assert_eq!(s.seen(t, Pending, lookup(Ok(CONN))), Action::Register);
}

#[test]
fn connector_never_found_registers_without_it_after_the_wait() {
    let mut s = Slot::default();
    let t0 = 50_000;
    // The wait starts with the one re-attach attempt; later scans only wait.
    assert_eq!(s.seen(t0, Pending, lookup(Err(Lookup::NotFound))), Action::TryReattach);
    assert_eq!(s.seen(t0 + CONNECTOR_RESCAN_MS, Pending, lookup(Err(Lookup::NotFound))), Action::WaitConnector);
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
    assert_eq!(s.seen(0, Pending, lookup(Err(Lookup::NotFound))), Action::TryReattach);
    // Gone before its connector appeared: forgotten at once, nothing registered.
    assert!(s.missing(3_000, Pending, DELAY));
    // Back later as a new display: a full wait again, not an expired one.
    let mut s = Slot::default();
    assert_eq!(s.seen(12_000, Pending, lookup(Err(Lookup::NotFound))), Action::TryReattach);
    assert_eq!(s.seen(21_999, Pending, lookup(Err(Lookup::NotFound))), Action::WaitConnector);
    assert_eq!(s.seen(22_000, Pending, lookup(Ok(CONN))), Action::Register);
}

#[test]
fn no_drm_device_waits_without_running_the_connector_clock() {
    let mut s = Slot::default();
    assert_eq!(s.seen(0, Pending, lookup(Err(Lookup::NoDevice))), Action::WaitDevice);
    assert_eq!(s.seen(60_000, Pending, lookup(Err(Lookup::NoDevice))), Action::WaitDevice);
    // The DRM card is there but still probing its connectors: the wait (and its re-attach
    // attempt) starts only now.
    assert_eq!(s.seen(65_000, Pending, lookup(Err(Lookup::NotFound))), Action::TryReattach);
    assert_eq!(s.seen(74_999, Pending, lookup(Err(Lookup::NotFound))), Action::WaitConnector);
    assert_eq!(s.seen(75_000, Pending, lookup(Err(Lookup::NotFound))), Action::Register);
}

#[test]
fn several_matching_connectors_register_without_waiting() {
    let mut s = Slot::default();
    assert_eq!(s.seen(0, Pending, lookup(Err(Lookup::Ambiguous))), Action::Register);
}

#[test]
fn kernel_without_connector_id_registers_without_waiting_and_keeps_it() {
    let mut s = Slot::default();
    assert_eq!(s.seen(0, Pending, lookup(Err(Lookup::NoConnectorId))), Action::Register);
    assert_eq!(s.seen(5_000, WithoutConnector, lookup(Err(Lookup::NoConnectorId))), Action::Keep);
}

fn branch() -> DisplayFacts {
    DisplayFacts {
        pci: PciAddr { domain: 0, bus: 1, devfn: 0 },
        display_id: 0x100,
        cec_cap: 0x07,
        dpcd_rev: 0x14,
        hdmi_branch: true,
        ident: [0x00, 0x1c, 0xf8, b'1', b'7', b'5', b'b', 0, 0, 0x21, 0x07, 0x10],
    }
}

#[test]
fn adapter_status_shows_the_identity_as_drm_does() {
    let mut buf = [0u8; 192];
    let n = adapter_status(&branch(), &mut buf);
    assert_eq!(
        std::str::from_utf8(&buf[..n]).unwrap(),
        "OUI: 00-1c-f8\nID: 175b\nHW Rev: 2.1\nFW/SW Rev: 7.16 (0x07.0x10)\nDPCD Rev: 1.4\n\
         CEC Caps: 0x07\nDevice: DP-HDMI branch\n"
    );

    // Non-printable ID bytes escaped; a sink's identity.
    let d = DisplayFacts {
        hdmi_branch: false,
        ident: [0xab, 0, 0, b'a', 0x01, b'\\', b' ', b'z', b'9', 0, 0, 0],
        ..branch()
    };
    let n = adapter_status(&d, &mut buf);
    let s = std::str::from_utf8(&buf[..n]).unwrap();
    assert!(s.starts_with("OUI: ab-00-00\nID: a\\001\\134 z9\nHW Rev: 0.0\n"), "{s}");
    assert!(s.ends_with("Device: sink\n"), "{s}");
}

/// A NUL-terminated text field as a string, checking the NUL.
fn text(field: &[u8]) -> &str {
    let end = field.iter().position(|&b| b == 0).expect("NUL-terminated");
    std::str::from_utf8(&field[..end]).unwrap()
}

#[test]
fn adapter_add_record_carries_key_name_status_caps_connector_and_pci() {
    let d = DisplayFacts { pci: PciAddr { domain: 0x1a, bus: 0x41, devfn: 0x0b }, display_id: 0x200, ..branch() };
    let name = adapter_name(Some(b"DP-3"), d.display_id);
    let a = adapter_add(&d, &name, Some(&Connector { card_no: 2, id: 117, ..CONN }));
    assert_eq!(text(&a.key), "001a:41:01.3/dp-0x00000200");
    assert_eq!(text(&a.name), "NVIDIA DP-3");
    let mut status = [0u8; 192];
    let n = adapter_status(&d, &mut status);
    assert_eq!(text(&a.status), std::str::from_utf8(&status[..n]).unwrap());
    // DPCD 0x07: tunneling, snooping, multiple LA.
    assert_eq!(a.caps, NVDPCEC_CAP_SNOOPING | NVDPCEC_CAP_MULTIPLE_LA);
    assert_eq!((a.flags, a.drm_card_no, a.drm_connector_id), (NVDPCEC_ADD_HAS_CONNECTOR, 2, 117));
    assert_eq!((a.pci_domain, a.pci_bus, a.pci_devfn, a.id), (0x1a, 0x41, 0x0b, 0));

    // Without connector and with tunneling only: no flags, no caps, no connector fields.
    let d = DisplayFacts { cec_cap: 0x01, ..branch() };
    let a = adapter_add(&d, &adapter_name(None, d.display_id), None);
    assert_eq!(text(&a.key), "0000:01:00.0/dp-0x00000100");
    assert_eq!(text(&a.name), "NVIDIA DP 0x100");
    assert_eq!((a.caps, a.flags, a.drm_card_no, a.drm_connector_id), (0, 0, 0, 0));
}

#[test]
fn reattach_record_is_the_connector_less_one_with_the_reattach_flag() {
    let d = branch();
    let name = adapter_name(None, d.display_id);
    let a = adapter_reattach(&d, &name);
    assert_eq!(a.flags, NVDPCEC_ADD_REATTACH_ONLY);
    assert_eq!((a.drm_card_no, a.drm_connector_id), (0, 0));
    assert_eq!(NvdpcecAdapterAdd { flags: 0, ..a }, adapter_add(&d, &name, None));
}

#[test]
fn adapter_add_status_is_cut_to_leave_its_nul() {
    // Six escaped ID bytes make the status longer than the 128-byte field.
    let d = DisplayFacts { ident: [0, 0, 0, 1, 2, 3, 4, 5, 6, 0, 0, 0], ..branch() };
    let mut long = [0u8; 256];
    assert!(adapter_status(&d, &mut long) > 127);
    let a = adapter_add(&d, &adapter_name(None, d.display_id), None);
    assert_eq!(text(&a.status).len(), 127);
    assert_eq!(a.status[127], 0);
}

#[test]
fn adapter_status_truncates_to_the_buffer() {
    let mut buf = [0xeeu8; 10];
    assert_eq!(adapter_status(&branch(), &mut buf[..8]), 8);
    assert_eq!(&buf[..8], b"OUI: 00-");
    assert_eq!(buf[8], 0xee);
}
