// SPDX-License-Identifier: MIT

//! The DRM connector that shows a display, found through sysfs (design
//! `docs/reports/userspace-only-option.md` §2.3, the pre-D18 C helper's `src/drm.c`): the cards
//! `cardN` whose `device` link names the GPU's PCI address, their connectors `cardN-<type>-<index>`
//! whose `edid` equals RM's EDID byte for byte, and that connector's `connector_id` (a sysfs
//! attribute since Linux 6.5). The CEC adapter needs the connector at registration
//! (`crate::discover`, "Connector info").

use std::fs;
use std::path::Path;

use crate::discover::{Connector, Lookup};
use crate::shared::host::PciAddr;

/// Where the kernel lists DRM cards and connectors.
pub(crate) const SYSFS_DRM: &str = "/sys/class/drm";

/// N of a card directory `cardN`.
fn card_no(name: &str) -> Option<u32> {
    let n = name.strip_prefix("card")?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

/// N and `<type>-<index>` of a connector directory `cardN-<type>-<index>`.
fn connector_dir(name: &str) -> Option<(u32, &str)> {
    let (card, conn) = name.split_once('-')?;
    Some((card_no(card)?, conn)).filter(|_| !conn.is_empty())
}

/// Whether `root/cardN/device` links to the PCI device named `pci` (`0000:01:00.0`).
fn card_on_pci(root: &Path, card: &str, pci: &str) -> bool {
    fs::read_link(root.join(card).join("device")).is_ok_and(|t| t.file_name().is_some_and(|f| f == pci))
}

/// The DRM connector under `root` (normally [`SYSFS_DRM`]) of GPU `pci` that shows `edid`
/// (module documentation). Errors: [`Lookup::NoDevice`] when no card belongs to the GPU,
/// [`Lookup::NotFound`] when no connector has the EDID (always for an empty one),
/// [`Lookup::Ambiguous`] when several have it, [`Lookup::NoConnectorId`] when the one that has it
/// has no readable `connector_id` (kernels before 6.5).
pub(crate) fn find_connector(root: &Path, pci: PciAddr, edid: &[u8]) -> Result<Connector, Lookup> {
    let Ok(dir) = fs::read_dir(root) else {
        return Err(Lookup::NoDevice);
    };
    let names: Vec<String> = dir.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect();
    let pci = pci.to_string();
    let cards: Vec<u32> = names.iter().filter_map(|n| card_no(n).filter(|_| card_on_pci(root, n, &pci))).collect();
    if cards.is_empty() {
        return Err(Lookup::NoDevice);
    }
    if edid.is_empty() {
        return Err(Lookup::NotFound);
    }
    let mut found = None;
    for n in &names {
        let Some((card, conn)) = connector_dir(n) else {
            continue;
        };
        if !cards.contains(&card) || fs::read(root.join(n).join("edid")).map_or(true, |e| e != edid) {
            continue;
        }
        if found.is_some() {
            return Err(Lookup::Ambiguous);
        }
        found = Some((n, card, conn));
    }
    let (dir, card_no, conn) = found.ok_or(Lookup::NotFound)?;
    let id = fs::read_to_string(root.join(dir).join("connector_id"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .ok_or(Lookup::NoConnectorId)?;
    let mut name = [0; 32];
    // One byte stays free for the NUL.
    let len = conn.len().min(name.len() - 1);
    name[..len].copy_from_slice(&conn.as_bytes()[..len]);
    Ok(Connector { card_no, id, name })
}
