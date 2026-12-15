// SPDX-License-Identifier: MIT
//! The `gpu_access` parameter and the `nvidia_branches` modinfo string (tracker D21).

use crate::logic::gpu_access::*;

#[test]
fn parameter_values() {
    assert_eq!(GpuAccess::parse(b"kernel"), Some(GpuAccess::Kernel));
    assert_eq!(GpuAccess::parse(b"userspace"), Some(GpuAccess::Userspace));
    // The old `backend` values (no alias), the removed integer values and "auto" are errors, as
    // is anything inexact.
    for bad in [
        &b"rm"[..], b"helper", b"0", b"1", b"2", b"auto", b"", b"KERNEL", b"kernel\n", b" kernel",
        b"user", b"userspaces",
    ] {
        assert_eq!(GpuAccess::parse(bad), None, "{:?}", core::str::from_utf8(bad));
    }
}

#[test]
fn modinfo_string_matches_module_info() {
    const BRANCHES: [u32; 10] = [565, 570, 575, 580, 590, 595, 610, 615, 620, 621];
    const LEN: usize = modinfo_len(b"nvidia_branches", &BRANCHES);
    static ENTRY: [u8; LEN] = modinfo_entry(b"nvidia_branches", &BRANCHES);
    assert_eq!(&ENTRY[..], b"nvidia_branches=565,570,575,580,590,595,610,615,620,621\0");
}

#[test]
fn modinfo_string_digit_counts() {
    const V: [u32; 5] = [0, 9, 10, 1000, u32::MAX];
    let e: [u8; modinfo_len(b"k", &V)] = modinfo_entry(b"k", &V);
    assert_eq!(&e[..], b"k=0,9,10,1000,4294967295\0");
    let e: [u8; modinfo_len(b"k", &[])] = modinfo_entry(b"k", &[]);
    assert_eq!(&e[..], b"k=\0");
}

#[test]
#[should_panic]
fn modinfo_string_wrong_length_panics() {
    let _: [u8; 8] = modinfo_entry(b"k", &[565, 570]);
}
