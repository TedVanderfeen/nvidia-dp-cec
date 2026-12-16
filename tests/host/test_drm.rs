// SPDX-License-Identifier: GPL-2.0-or-later
//! The sysfs DRM connector lookup (`daemon/src/drm.rs`, design §2.3) over temporary
//! `/sys/class/drm` trees: the match, with and without `connector_id` (Linux 6.5), and each
//! `Lookup` reason.

use std::fs;

use crate::discover::{name_str, Lookup};
use crate::drm::find_connector;
use crate::fake_drm::DrmTree;
use crate::host::PciAddr;

const GPU1: PciAddr = PciAddr { domain: 0, bus: 1, devfn: 0 };
const GPU2: PciAddr = PciAddr { domain: 0, bus: 2, devfn: 0 };
const TV: &[u8] = b"\x00\xff\xff\xff\xff\xff\xff\x00tv edid, block 0 and 1";
const MONITOR: &[u8] = b"\x00\xff\xff\xff\xff\xff\xff\x00monitor edid";

/// `card0` on GPU 0000:01:00.0 with `card0-DP-1` (the TV, connector id 95) and `card0-HDMI-A-1`
/// (a monitor, 96); `card1` on GPU 0000:02:00.0 with `card1-DP-2` (another TV of the same
/// model, 7) and a disconnected `card1-DP-3` (no EDID); a render node.
fn tree() -> DrmTree {
    let t = DrmTree::new();
    t.card(0, "0000:01:00.0");
    t.card(1, "0000:02:00.0");
    t.connector("card0-DP-1", TV, Some("95\n"));
    t.connector("card0-HDMI-A-1", MONITOR, Some("96\n"));
    t.connector("card1-DP-2", TV, Some("7\n"));
    t.connector("card1-DP-3", b"", Some("8\n"));
    fs::create_dir(t.root().join("renderD128")).unwrap();
    t
}

#[test]
fn finds_the_one_connector_of_the_gpu_with_the_edid() {
    let t = tree();
    // card1-DP-2 shows the same EDID, but on the other GPU.
    let c = find_connector(t.root(), GPU1, TV).unwrap();
    assert_eq!((c.card_no, name_str(&c.name)), (0, "DP-1"));
    let c = find_connector(t.root(), GPU1, MONITOR).unwrap();
    assert_eq!((c.card_no, name_str(&c.name)), (0, "HDMI-A-1"));
    let c = find_connector(t.root(), GPU2, TV).unwrap();
    assert_eq!((c.card_no, name_str(&c.name)), (1, "DP-2"));
}

#[test]
fn a_kernel_without_connector_id_still_names_the_connector() {
    // Before Linux 6.5 (Ubuntu 22.04's 5.15, Debian 12's 6.1) sysfs has no `connector_id`.
    let t = tree();
    for c in ["card0-DP-1", "card0-HDMI-A-1", "card1-DP-2", "card1-DP-3"] {
        fs::remove_file(t.root().join(c).join("connector_id")).unwrap();
    }
    let c = find_connector(t.root(), GPU1, TV).unwrap();
    assert_eq!((c.card_no, name_str(&c.name)), (0, "DP-1"));
    let c = find_connector(t.root(), GPU2, TV).unwrap();
    assert_eq!((c.card_no, name_str(&c.name)), (1, "DP-2"));
    t.connector("card0-DP-4", TV, None);
    assert_eq!(find_connector(t.root(), GPU1, TV), Err(Lookup::Ambiguous));
}

#[test]
fn no_card_of_the_gpu_is_no_device() {
    let t = tree();
    assert_eq!(find_connector(t.root(), PciAddr { domain: 0, bus: 3, devfn: 0 }, TV), Err(Lookup::NoDevice));
    // The function counts: 0000:01:00.1 is another device.
    assert_eq!(find_connector(t.root(), PciAddr { devfn: 1, ..GPU1 }, TV), Err(Lookup::NoDevice));
    assert_eq!(find_connector(&t.root().join("missing"), GPU1, TV), Err(Lookup::NoDevice));
}

#[test]
fn no_connector_with_the_edid_is_not_found() {
    let t = tree();
    assert_eq!(find_connector(t.root(), GPU1, b""), Err(Lookup::NotFound), "no RM EDID");
    assert_eq!(find_connector(t.root(), GPU2, MONITOR), Err(Lookup::NotFound), "on the other GPU only");
    // Byte for byte: a prefix of the connector's EDID, or the EDID plus more, is no match.
    assert_eq!(find_connector(t.root(), GPU1, &TV[..TV.len() - 1]), Err(Lookup::NotFound));
    assert_eq!(find_connector(t.root(), GPU1, &[TV, b"!"].concat()), Err(Lookup::NotFound));
}

#[test]
fn several_connectors_with_the_edid_are_ambiguous() {
    let t = tree();
    t.connector("card0-DP-4", TV, Some("97\n"));
    assert_eq!(find_connector(t.root(), GPU1, TV), Err(Lookup::Ambiguous));
    // A second card of the same GPU counts too.
    let t = tree();
    t.card(2, "0000:01:00.0");
    t.connector("card2-DP-1", MONITOR, Some("5\n"));
    assert_eq!(find_connector(t.root(), GPU1, MONITOR), Err(Lookup::Ambiguous));
}
