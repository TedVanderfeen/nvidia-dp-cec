// SPDX-License-Identifier: GPL-2.0-or-later

//! The DRM connector that shows a display, found through sysfs (as the pre-D18 C helper's
//! `src/drm.c` did): the cards `cardN` whose `device` link names the GPU's PCI address, their
//! connectors `cardN-<type>-<index>` whose `edid` shows RM's EDID ([`shows_edid`]). Its card
//! number and name (`DP-1`) name the display
//! in `probe` and the logs only: `pulse8-cec` carries no connector info, so the connector's
//! `connector_id` (a sysfs attribute only since Linux 6.5) is not read, and the lookup works on
//! older kernels too.
//!
//! Also the CEC adapters an NVIDIA driver registers itself ([`driver_cec_adapter`]): a driver
//! built with a patch that gives `nvidia-drm` a `drm_dp_aux` (negativo17's `nvidia-kmod`, which
//! Bazzite ships) runs the kernel's DisplayPort CEC helpers (`drm_dp_cec.c`) on the GPU's
//! adapters, through the same tunnelling registers the daemon uses.

use std::fs;
use std::path::Path;

use crate::discover::{Connector, Lookup};
use crate::host::PciAddr;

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
    if conn.is_empty() {
        return None;
    }
    Some((card_no(card)?, conn))
}

/// Whether `root/cardN/device` links to the PCI device named `pci` (`0000:01:00.0`).
fn card_on_pci(root: &Path, card: &str, pci: &str) -> bool {
    fs::read_link(root.join(card).join("device")).is_ok_and(|t| t.file_name().is_some_and(|f| f == pci))
}

/// The size of an EDID block.
const EDID_BLOCK: usize = 128;

/// Whether a connector's `edid` shows RM's EDID `rm`: equal, or one is the other's leading whole
/// blocks. `nvidia-drm` can show fewer blocks than RM caches (256 bytes against RM's 512 for an
/// LG C2).
fn shows_edid(conn: &[u8], rm: &[u8]) -> bool {
    let n = conn.len().min(rm.len());
    conn == rm || (n >= EDID_BLOCK && n % EDID_BLOCK == 0 && conn[..n] == rm[..n])
}

/// Where the kernel lists its CEC adapters: the CEC core puts them on a bus, not in a class.
pub(crate) const SYSFS_CEC: &str = "/sys/bus/cec/devices";

/// A CEC adapter under `root` (normally [`SYSFS_CEC`]) that the NVIDIA driver registered on GPU
/// `pci` (module documentation). Each `cecN` there links to the adapter's directory under its
/// parent device: `…/0000:01:00.0/cec0` for the GPU, as `drm_dp_cec.c` registers an adapter
/// with the DRM device's parent, `…/serio19/cec0` for the holder's. Any directory below the GPU
/// counts, should a driver register it under the connector (`…/0000:01:00.0/drm/card0/…`). Its
/// node name (`cec0`), the lowest if several; None without one.
pub(crate) fn driver_cec_adapter(root: &Path, pci: PciAddr) -> Option<String> {
    let pci = pci.to_string();
    let pci = pci.as_str();
    fs::read_dir(root)
        .ok()?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter_map(|name| {
            let n: u32 = name.strip_prefix("cec")?.parse().ok()?;
            let dir = fs::read_link(root.join(&name)).ok()?;
            dir.parent()?.ancestors().any(|a| a.file_name().is_some_and(|f| f == pci)).then_some((n, name))
        })
        .min()
        .map(|(_, name)| name)
}

/// [`driver_cec_adapter`] in [`SYSFS_CEC`], for the one-shot commands.
pub(crate) fn driver_cec(pci: PciAddr) -> Option<String> {
    driver_cec_adapter(Path::new(SYSFS_CEC), pci)
}

/// The DRM connector under `root` (normally [`SYSFS_DRM`]) of GPU `pci` that shows `edid`
/// (module documentation). Errors: [`Lookup::NoDevice`] when no card belongs to the GPU,
/// [`Lookup::NotFound`] when no connector has the EDID (always for an empty one),
/// [`Lookup::Ambiguous`] when several have it.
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
        if !cards.contains(&card) || fs::read(root.join(n).join("edid")).map_or(true, |e| !shows_edid(&e, edid)) {
            continue;
        }
        if found.is_some() {
            return Err(Lookup::Ambiguous);
        }
        found = Some((card, conn));
    }
    let (card_no, conn) = found.ok_or(Lookup::NotFound)?;
    let mut name = [0; 32];
    // One byte stays free for the NUL.
    let len = conn.len().min(name.len() - 1);
    name[..len].copy_from_slice(&conn.as_bytes()[..len]);
    Ok(Connector { card_no, name })
}
