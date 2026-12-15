// SPDX-License-Identifier: MIT

//! The driver version in `/proc/driver/nvidia/version` (`src/rm.c` `rm_parse_driver_version`).
//! Uses only `crate::shared` and `std`: the host tests include this file (design §3.1).

use crate::shared::rm::parse_major;

/// The first whitespace-separated token of `text` of the form `N.N[.N…]` (digits and dots, a digit
/// first, not ending in a dot), with its major: `620.85.02` and 620 from `NVRM version: NVIDIA
/// UNIX Open Kernel Module for x86_64  620.85.02  Release Build …`. None if there is no such
/// token.
pub(crate) fn driver_version(text: &str) -> Option<(&str, u32)> {
    text.split_ascii_whitespace()
        .filter(|t| !t.ends_with('.'))
        .find_map(|t| parse_major(t.as_bytes()).map(|major| (t, major)))
}
