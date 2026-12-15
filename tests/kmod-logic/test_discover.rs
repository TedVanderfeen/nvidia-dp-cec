// SPDX-License-Identifier: MIT
//! Adapter names, physical addresses and the unregister debounce of the RM
//! backend's display scan.

use crate::logic::discover::*;
use crate::logic::edid::EDID_BLOCK;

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

#[test]
fn adapters_are_unregistered_after_a_second_missing() {
    let mut p = Presence::default();
    assert!(!p.missing(10_000));
    assert!(!p.missing(10_999));
    assert!(p.missing(11_000));
}

#[test]
fn reappearing_restarts_the_debounce() {
    let mut p = Presence::default();
    assert!(!p.missing(0));
    p.seen();
    assert!(!p.missing(5_000), "a short HPD cycle keeps the adapter");
    assert!(p.missing(6_000));
}
