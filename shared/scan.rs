// SPDX-License-Identifier: GPL-2.0 OR MIT

//! What the in-kernel RM backend's display scan remembers per GPU between
//! scans (review E2b, E2d), so that steady-state scans cost no AUX traffic and
//! few RM calls.
//!
//! - The connected DP displays: `GET_SUPPORTED` and the `OR_GET_INFO` of each
//!   connected display are kept for the connect mask they were computed for;
//!   `GET_CONNECT_STATE` (RM's cached state, no DDC) runs every scan. A
//!   hotplug notification (of any GPU: the caller forgets every GPU) or a
//!   different connect mask re-queries all of them.
//!   This makes no claim about MST: whatever changes a display's OR info is
//!   assumed to come with one of the two, and then everything is re-queried.
//! - Which displays were probed ([`super::tunnel::probe`], CEC-capable or
//!   not), each with a hash of the EDID RM had cached at the time. A display
//!   is probed again when it is new, after a hotplug notification or a connect
//!   mask change ([`GpuDisplays::forget`]), or when its EDID changed: a cable
//!   swap that somehow came without a notification. Reading RM's cached EDID
//!   (`GET_EDID_V2`, `COPY_CACHE_YES`) costs an RM call but no AUX traffic, so
//!   known non-CEC monitors stay off the AUX bus between real changes.
//! - Registered adapters are not probed periodically either: the pump's read
//!   every second already shows they are there.

/// Display ids are one bit each of a `u32`.
pub(crate) const DISPLAY_BITS: usize = u32::BITS as usize;

/// FNV-1a over the length and bytes of an EDID: tells EDID changes apart
/// without keeping the EDID. An empty EDID (none cached) has its own value.
pub(crate) fn edid_hash(edid: &[u8]) -> u64 {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in (edid.len() as u64).to_le_bytes().iter().chain(edid) {
        h = (h ^ u64::from(b)).wrapping_mul(PRIME);
    }
    h
}

/// The cached display list of one GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct List {
    /// `GET_SUPPORTED`'s display mask.
    supported: u32,
    /// The connect mask `dp` was computed for.
    connected: u32,
    /// Connected displays driven by a DP SOR.
    dp: u32,
}

/// One GPU's scan knowledge (module documentation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GpuDisplays {
    list: Option<List>,
    /// `GET_SUPPORTED`'s mask, kept until [`GpuDisplays::forget`].
    supported: Option<u32>,
    /// Displays probed since the last [`GpuDisplays::forget`].
    probed: u32,
    /// EDID hash per display bit at its probe; valid for bits in `probed`.
    edid: [u64; DISPLAY_BITS],
}

impl Default for GpuDisplays {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuDisplays {
    pub(crate) const fn new() -> Self {
        GpuDisplays { list: None, supported: None, probed: 0, edid: [0; DISPLAY_BITS] }
    }

    /// Hotplug notification for this GPU, or a connect mask change: query the
    /// display list again and probe every display again.
    pub(crate) fn forget(&mut self) {
        self.list = None;
        self.supported = None;
        self.probed = 0;
    }

    /// The `GET_SUPPORTED` mask, if known; else query it and call
    /// [`GpuDisplays::set_supported`].
    pub(crate) const fn supported(&self) -> Option<u32> {
        self.supported
    }

    pub(crate) fn set_supported(&mut self, supported: u32) {
        self.supported = Some(supported);
    }

    /// The connected DP displays for this `GET_CONNECT_STATE` mask, if known
    /// for exactly this mask. A different mask than the cached one
    /// [`forget`](GpuDisplays::forget)s everything: query `GET_SUPPORTED`
    /// again (a different mask then needs `GET_CONNECT_STATE` again), then
    /// `OR_GET_INFO` per connected display, and call
    /// [`GpuDisplays::set_list`].
    pub(crate) fn dp_displays(&mut self, connected: u32) -> Option<u32> {
        match self.list {
            Some(l) if l.connected == connected && Some(l.supported) == self.supported => Some(l.dp),
            Some(_) => {
                self.forget();
                None
            }
            None => None,
        }
    }

    /// Keep the display list computed for `connected`; only call it when
    /// every `OR_GET_INFO` succeeded, so that a failed one is retried.
    pub(crate) fn set_list(&mut self, connected: u32, dp: u32) {
        if let Some(supported) = self.supported {
            self.list = Some(List { supported, connected, dp });
        }
    }

    /// Whether `display_id` has to be probed: new since the last
    /// [`GpuDisplays::forget`], or its EDID hash changed since its probe.
    pub(crate) fn needs_probe(&self, display_id: u32, edid_hash: u64) -> bool {
        match bit(display_id) {
            Some(b) => self.probed & display_id == 0 || self.edid[b] != edid_hash,
            None => true,
        }
    }

    /// `display_id` was probed (successfully) with this EDID hash.
    pub(crate) fn probed(&mut self, display_id: u32, edid_hash: u64) {
        if let Some(b) = bit(display_id) {
            self.probed |= display_id;
            self.edid[b] = edid_hash;
        }
    }

    /// Probe `display_id` again at the next scan (its probe failed, or its
    /// result could not be kept).
    pub(crate) fn unprobed(&mut self, display_id: u32) {
        self.probed &= !display_id;
    }
}

/// The bit number of a one-bit display id.
fn bit(display_id: u32) -> Option<usize> {
    display_id.is_power_of_two().then(|| display_id.trailing_zeros() as usize)
}
