// SPDX-License-Identifier: GPL-2.0-or-later
//! What the engine's display scan remembers per GPU (review E2b, E2d).

use crate::shared::scan::*;

const TV: &[u8] = b"\x00\xff\xff\xff\xff\xff\xff\x00 tv";
const MONITOR: &[u8] = b"\x00\xff\xff\xff\xff\xff\xff\x00 monitor";

#[test]
fn edid_hash_tells_edids_apart() {
    assert_eq!(edid_hash(TV), edid_hash(TV));
    assert_ne!(edid_hash(TV), edid_hash(MONITOR));
    // a different length with the same leading bytes, and no EDID at all
    assert_ne!(edid_hash(TV), edid_hash(&TV[..TV.len() - 1]));
    assert_ne!(edid_hash(&[]), edid_hash(&[0]));
}

#[test]
fn display_list_is_kept_for_the_same_connect_mask() {
    let mut g = GpuDisplays::new();
    assert_eq!(g.supported(), None);
    g.set_supported(0x0f00);
    assert_eq!(g.dp_displays(0x0300), None);
    g.set_list(0x0300, 0x0200);
    assert_eq!(g.supported(), Some(0x0f00));
    assert_eq!(g.dp_displays(0x0300), Some(0x0200));
    assert_eq!(g.dp_displays(0x0300), Some(0x0200));
}

#[test]
fn connect_mask_change_forgets_list_supported_and_probes() {
    let mut g = GpuDisplays::new();
    g.set_supported(0x0f00);
    g.set_list(0x0300, 0x0200);
    g.probed(0x0200, edid_hash(TV));
    g.probed(0x0100, edid_hash(MONITOR));
    assert_eq!(g.dp_displays(0x0700), None);
    assert_eq!(g.supported(), None);
    assert!(g.needs_probe(0x0200, edid_hash(TV)));
    assert!(g.needs_probe(0x0100, edid_hash(MONITOR)));
}

#[test]
fn hotplug_forgets_everything() {
    let mut g = GpuDisplays::new();
    g.set_supported(0x0f00);
    g.set_list(0x0300, 0x0200);
    g.probed(0x0200, edid_hash(TV));
    g.hotplug();
    assert_eq!(g.supported(), None);
    assert_eq!(g.dp_displays(0x0300), None);
    assert!(g.needs_probe(0x0200, edid_hash(TV)));
}

/// A GPU with display 0x0200 of mask 0x0300 listed and probed, the hotplug notification
/// `armed` or not.
fn listed(armed: bool) -> GpuDisplays {
    let mut g = GpuDisplays::new();
    g.set_hotplug(armed);
    g.set_supported(0x0f00);
    assert_eq!(g.dp_displays(0x0300), None);
    g.set_list(0x0300, 0x0200);
    g.probed(0x0200, edid_hash(TV));
    g
}

#[test]
fn edid_is_unchanged_only_with_a_working_hotplug_notification_and_no_change() {
    let mut g = listed(true);
    assert!(g.edid_unchanged(0x0200));
    // not probed
    assert!(!g.edid_unchanged(0x0100));
    // same connect mask: still unchanged
    assert_eq!(g.dp_displays(0x0300), Some(0x0200));
    assert!(g.edid_unchanged(0x0200));
    // a notification, a resume, a connect change: read it again
    g.hotplug();
    assert!(!g.edid_unchanged(0x0200));
    let mut g = listed(true);
    g.resumed();
    assert!(!g.edid_unchanged(0x0200));
    let mut g = listed(true);
    assert_eq!(g.dp_displays(0x0100), None);
    assert!(!g.edid_unchanged(0x0200));
    // no notification armed: every scan reads it
    assert!(!listed(false).edid_unchanged(0x0200));
}

#[test]
fn connect_changes_without_a_notification_stop_trusting_it() {
    let mut g = listed(true);
    // a change after a notification is what it should be
    g.hotplug();
    g.dp_displays(0x0100);
    assert!(g.hotplug_works());
    // a change without one: a miss, which a notified change resets
    g.dp_displays(0x0300);
    assert!(g.hotplug_works());
    g.hotplug();
    g.dp_displays(0x0100);
    g.dp_displays(0x0300);
    assert!(g.hotplug_works());
    // a change across a resume counts neither way: not a second miss, and no reset either
    g.resumed();
    g.dp_displays(0x0100);
    assert!(g.hotplug_works());
    // HOTPLUG_MAX_MISSES in a row: for good
    g.dp_displays(0x0300);
    assert!(!g.hotplug_works());
    g.set_list(0x0300, 0x0200);
    g.probed(0x0200, edid_hash(TV));
    g.hotplug();
    g.dp_displays(0x0100);
    assert!(!g.hotplug_works() && !g.edid_unchanged(0x0200));
}

#[test]
fn a_scan_ahead_of_the_notification_is_forgiven_by_it() {
    // The scan reads the new connect mask a few ms before RM's notification arrives: a miss,
    // which the notification takes back; the scan after it sees no change.
    let mut g = listed(true);
    for mask in [0x0100, 0x0300] {
        g.dp_displays(mask);
        g.hotplug();
        g.dp_displays(mask);
        assert!(g.hotplug_works(), "{mask:#x}");
    }
    // the daemon's own rescan is no notification
    g.dp_displays(0x0100);
    g.forget();
    g.dp_displays(0x0300);
    assert!(!g.hotplug_works());
}

#[test]
fn known_displays_are_probed_again_only_on_an_edid_change() {
    let mut g = GpuDisplays::new();
    assert!(g.needs_probe(0x0100, edid_hash(MONITOR)));
    g.probed(0x0100, edid_hash(MONITOR));
    assert!(!g.needs_probe(0x0100, edid_hash(MONITOR)));
    // another display on the same GPU is still new
    assert!(g.needs_probe(0x0200, edid_hash(MONITOR)));
    // cable swap without a notification: different EDID, or none
    assert!(g.needs_probe(0x0100, edid_hash(TV)));
    assert!(g.needs_probe(0x0100, edid_hash(&[])));
    g.probed(0x0100, edid_hash(TV));
    assert!(!g.needs_probe(0x0100, edid_hash(TV)));
}

#[test]
fn failed_probe_is_retried() {
    let mut g = GpuDisplays::new();
    g.probed(0x0100, edid_hash(MONITOR));
    g.unprobed(0x0100);
    assert!(g.needs_probe(0x0100, edid_hash(MONITOR)));
}

#[test]
fn incomplete_list_is_not_kept() {
    // set_list is only called when every OR_GET_INFO worked; without a
    // GET_SUPPORTED mask nothing is kept either
    let mut g = GpuDisplays::new();
    g.set_list(0x0300, 0x0200);
    assert_eq!(g.dp_displays(0x0300), None);
}
