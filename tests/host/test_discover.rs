// SPDX-License-Identifier: GPL-2.0-or-later
//! Adapter names, the holder's port key, physical addresses and the unregister debounce of the
//! display registration.

use crate::discover::*;
use crate::shared::edid::EDID_BLOCK;
use crate::shared::engine::DisplayFacts;
use crate::shared::host::PciAddr;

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
fn adapter_key_names_the_gpu_and_the_display() {
    let d = DisplayFacts {
        pci: PciAddr { domain: 0x1a, bus: 0x41, devfn: 0x0b },
        display_id: 0x200,
        cec_cap: 0x01,
        dpcd_rev: 0x14,
        hdmi_branch: true,
        ident: [0; 12],
    };
    assert_eq!(adapter_key(&d), "001a:41:01.3/0x00000200");
    // The capabilities and identity are not part of it: the same port across re-probes.
    assert_eq!(adapter_key(&DisplayFacts { cec_cap: 0x07, ident: [1; 12], ..d }), adapter_key(&d));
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

#[test]
fn adapters_are_unregistered_after_the_delay_missing() {
    let mut s = Slot::default();
    assert_eq!(s.unregister_at(DELAY), None);
    assert!(!s.missing(10_000, true, DELAY));
    assert_eq!(s.unregister_at(DELAY), Some(10_000 + UNREGISTER_DELAY_MS));
    assert!(!s.missing(10_000 + UNREGISTER_DELAY_MS - 1, true, DELAY));
    assert!(s.missing(10_000 + UNREGISTER_DELAY_MS, true, DELAY));
}

#[test]
fn a_display_without_an_adapter_is_forgotten_at_once() {
    assert!(Slot::default().missing(3_000, false, DELAY));
    assert!(Slot::default().missing(3_000, false, None));
}

#[test]
fn reappearing_restarts_the_debounce() {
    let mut s = Slot::default();
    assert!(!s.missing(0, true, DELAY));
    s.seen();
    assert_eq!(s.unregister_at(DELAY), None);
    assert!(!s.missing(5_000, true, DELAY), "a short HPD cycle keeps the adapter");
    assert!(!s.missing(5_000 + UNREGISTER_DELAY_MS - 1, true, DELAY));
    assert!(s.missing(5_000 + UNREGISTER_DELAY_MS, true, DELAY));
}

#[test]
fn delay_zero_unregisters_at_once_and_none_never() {
    let mut s = Slot::default();
    assert!(s.missing(7_000, true, Some(0)));
    let mut s = Slot::default();
    assert!(!s.missing(0, true, None));
    assert!(!s.missing(u64::MAX, true, None));
    assert_eq!(s.unregister_at(None), None);
}

#[test]
fn unregister_delay_parameter_has_drm_semantics() {
    assert_eq!(unregister_delay_ms(0), Some(0));
    assert_eq!(unregister_delay_ms(60), Some(UNREGISTER_DELAY_MS));
    assert_eq!(unregister_delay_ms(999), Some(999_000));
    assert_eq!(unregister_delay_ms(NEVER_UNREGISTER_S), None);
    assert_eq!(unregister_delay_ms(u32::MAX), None);
}
