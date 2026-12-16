// SPDX-License-Identifier: GPL-2.0-or-later
//! A temporary `/sys/class/drm` tree for the DRM connector lookup (`daemon/src/drm.rs`), empty
//! until the test adds cards and connectors.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A temporary sysfs DRM tree, removed on drop.
pub(crate) struct DrmTree(PathBuf);

impl DrmTree {
    /// An empty tree with the `version` file, its own per test.
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("nvdpcec-test-drm-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("version"), "drm 1.1.0 20060810\n").unwrap();
        DrmTree(root)
    }

    pub(crate) fn root(&self) -> &Path {
        &self.0
    }

    /// `cardN`, whose `device` links to the PCI device `pci` (dangling, as only its name counts).
    pub(crate) fn card(&self, n: u32, pci: &str) {
        let dir = self.0.join(format!("card{n}"));
        fs::create_dir(&dir).unwrap();
        symlink(format!("../../devices/pci0000:00/0000:00:01.0/{pci}"), dir.join("device")).unwrap();
    }

    /// A connector directory (`card0-DP-1`) with its `edid` and, when given, `connector_id`; its
    /// `device` links to its card, as in sysfs.
    pub(crate) fn connector(&self, name: &str, edid: &[u8], id: Option<&str>) {
        let dir = self.0.join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("edid"), edid).unwrap();
        if let Some(id) = id {
            fs::write(dir.join("connector_id"), id).unwrap();
        }
        let card = name.split('-').next().unwrap();
        symlink(format!("../{card}"), dir.join("device")).unwrap();
    }
}

impl Drop for DrmTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
