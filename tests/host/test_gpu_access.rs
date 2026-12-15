// SPDX-License-Identifier: MIT
//! The `gpu_access` parameter and the `nvidia_branches` modinfo formatter (tracker D21). The
//! module's own list, `ALLOWED_BRANCHES` in `kmod/rm/abi.rs`, is kernel-only code; the module
//! build formats it in a `static`, where a length mismatch fails the build.

use crate::logic::gpu_access::*;

#[test]
fn parameter_values() {
    assert_eq!(GpuAccess::parse(b"kernel"), Some(GpuAccess::Kernel));
    assert_eq!(GpuAccess::parse(b"userspace"), Some(GpuAccess::Userspace));
    // "rm", "helper", integers and "auto" are errors, as is anything inexact.
    for bad in [
        &b"rm"[..], b"helper", b"0", b"1", b"2", b"auto", b"", b"KERNEL", b"kernel\n", b" kernel",
        b"user", b"userspaces",
    ] {
        assert_eq!(GpuAccess::parse(bad), None, "{:?}", core::str::from_utf8(bad));
    }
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
