// SPDX-License-Identifier: MIT
//! The helper's `EINTR` rule at stop and its resume detection (`helper/src/sys.rs`, design §5.2).

use std::time::Duration;

use crate::sys::{boot_offset_ms, eintr_action, slept_ms, Eintr, RESUME_GAP_MS};

#[test]
fn eintr_is_retried_only_without_a_stop_request() {
    // The freezer at suspend entry: retry, the ioctl runs once the system resumed.
    assert_eq!(eintr_action(false, false), Eintr::Retry);
    // SIGTERM while an RM ioctl waits for the resume: fail and latch, so that the stop path's
    // calls fail fast.
    assert_eq!(eintr_action(true, false), Eintr::FailAndLatch);
    // Already latched: fail, whatever the flag.
    assert_eq!(eintr_action(true, true), Eintr::Fail);
    assert_eq!(eintr_action(false, true), Eintr::Fail);
}

#[test]
fn a_boot_offset_growth_of_a_second_is_a_sleep() {
    assert_eq!(slept_ms(5_000, 5_000), None);
    assert_eq!(slept_ms(5_000, 5_000 + RESUME_GAP_MS - 1), None);
    assert_eq!(slept_ms(5_000, 5_000 + RESUME_GAP_MS), Some(RESUME_GAP_MS));
    assert_eq!(slept_ms(5_000, 65_000), Some(60_000));
    // The offset never shrinks; if it read lower, that is no sleep.
    assert_eq!(slept_ms(5_000, 1_000), None);
}

#[test]
fn the_boot_offset_stands_still_while_the_system_is_awake() {
    // CLOCK_BOOTTIME and CLOCK_MONOTONIC advance together while awake, so their difference
    // barely moves over 100 ms (only the ms rounding of the two readings).
    let before = boot_offset_ms();
    std::thread::sleep(Duration::from_millis(100));
    let after = boot_offset_ms();
    assert!(after.abs_diff(before) <= 2, "{before} -> {after}");
}
