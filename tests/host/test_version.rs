// SPDX-License-Identifier: GPL-2.0-or-later
//! The driver version in `/proc/driver/nvidia/version` (`daemon/src/version.rs`). The system
//! control ids its major selects (F64) are `test_rm_gpu.rs`'s.

use crate::version::driver_version;

#[test]
fn version_token_of_open_and_closed_drivers() {
    assert_eq!(
        driver_version(
            "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  620.85.02  Release Build  (root@)  \n"
        ),
        Some(("620.85.02", 620))
    );
    assert_eq!(driver_version("NVRM version: NVIDIA UNIX x86_64 Kernel Module  535.98  Tue Aug"), Some(("535.98", 535)));
}

#[test]
fn tokens_that_are_not_versions() {
    assert_eq!(driver_version("no version here"), None);
    assert_eq!(driver_version(""), None);
    // A trailing dot, letters, or no dot: skipped, the next token wins.
    assert_eq!(driver_version("535. v1.2 x86_64 64 550.163.01"), Some(("550.163.01", 550)));
}
