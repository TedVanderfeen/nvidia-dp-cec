// SPDX-License-Identifier: MIT
//! Port of tests/test_version.c: the driver version in `/proc/driver/nvidia/version`
//! (`helper/src/version.rs`) and the system control ids its major selects (F64).

use crate::shared::rm::abi::SystemCtrl;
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

#[test]
fn system_control_ids_were_renumbered_in_555() {
    let r535 = SystemCtrl { get_supported: 0x0073_0120, get_connect_state: 0x0073_0122 };
    let r555 = SystemCtrl { get_supported: 0x0073_0107, get_connect_state: 0x0073_0108 };
    for major in [535, 550, 554] {
        assert_eq!(SystemCtrl::for_major(major), r535, "{major}");
    }
    for major in [555, 620] {
        assert_eq!(SystemCtrl::for_major(major), r555, "{major}");
    }
}
