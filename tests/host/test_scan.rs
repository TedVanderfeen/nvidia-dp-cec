// SPDX-License-Identifier: MIT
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
    g.forget();
    assert_eq!(g.supported(), None);
    assert_eq!(g.dp_displays(0x0300), None);
    assert!(g.needs_probe(0x0200, edid_hash(TV)));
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
