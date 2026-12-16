// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Adapter bookkeeping of the daemon's display registration: the adapter name (for logs) and the
//! holder's port key, the physical address, and when an adapter whose display went away is
//! unregistered (`drm_dp_cec.c` `drm_dp_cec_unset_edid()`, [`Slot::missing`]).
//!
//! `pulse8-cec` carries no connector info, so an adapter is registered as soon as RM reports its
//! CEC-capable display (serio design R1); the DRM connector, when one shows the display's EDID,
//! only names the adapter in the logs (Decision 9).

use core::fmt::{self, Write};

use crate::shared::edid;
use crate::shared::engine::DisplayFacts;

/// Size of an adapter name buffer, NUL included.
pub(crate) const NAME_LEN: usize = 32;

/// No physical address: `CEC_PHYS_ADDR_INVALID`, which the holder passes to
/// `CEC_ADAP_S_PHYS_ADDR`.
pub(crate) const PHYS_ADDR_INVALID: u16 = 0xffff;

/// How long an adapter's display must stay missing before the adapter is unregistered, by
/// default: `run --unregister-delay`'s default (in seconds, [`unregister_delay_ms`]). Its
/// `/dev/cecN` goes with it, and a new one re-runs cecd's configuration, so it rides out the HPD
/// drops of HDMI mode switches, HDCP and TV power-up (tracker F32, F45, F47) and a TV cold boot
/// (F76: HPD down 12.5 s) without re-creating the node (serio design Decision 6). A real
/// Pulse-Eight dongle would stay too, with an invalid physical address.
pub(crate) const UNREGISTER_DELAY_MS: u64 = 60_000;

/// An unregister delay of this many seconds or more never unregisters an adapter whose display
/// went away (`drm_dp_cec.c` `NEVER_UNREG_DELAY`); `run --unregister-delay never` is the same.
pub(crate) const NEVER_UNREGISTER_S: u32 = 1000;

/// The unregister delay in ms for `run --unregister-delay` of `secs` seconds, with
/// `drm_dp_cec_unregister_delay`'s meaning: 0 = at the first scan that misses the display, below
/// [`NEVER_UNREGISTER_S`] that many seconds, else None (never). Every value is valid, as in drm.
pub(crate) fn unregister_delay_ms(secs: u32) -> Option<u64> {
    (secs < NEVER_UNREGISTER_S).then(|| u64::from(secs) * 1000)
}

/// The CEC physical address in `edid`, or invalid if there is no EDID or no HDMI Vendor-Specific
/// Data Block.
pub(crate) fn phys_addr(edid: &[u8]) -> u16 {
    edid::phys_addr(edid).unwrap_or(PHYS_ADDR_INVALID)
}

/// Writes into a byte buffer, silently truncating.
struct SliceBuf<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl Write for SliceBuf<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

/// The adapter's name in the daemon's logs: `"NVIDIA <connector>"` (connector name cut to 20
/// bytes) when the DRM connector is known, else `"NVIDIA DP 0x<display id>"`. `connector` is the
/// connector name such as `b"DP-1"`, up to its first NUL. Returns a NUL-terminated buffer.
pub(crate) fn adapter_name(connector: Option<&[u8]>, display_id: u32) -> [u8; NAME_LEN] {
    let mut buf = [0; NAME_LEN];
    // One byte stays free for the NUL.
    let mut n = SliceBuf { buf: &mut buf[..NAME_LEN - 1], len: 0 };
    let conn = connector.map(|c| {
        let end = c.iter().position(|&b| b == 0).unwrap_or(c.len()).min(20);
        &c[..end]
    });
    // Writing to a SliceBuf never fails.
    match conn {
        Some(c) if !c.is_empty() => {
            let _ = n.write_str("NVIDIA ");
            for &b in c {
                // Connector names are ASCII ("DP-1"); keep the name printable.
                let ch = if b.is_ascii_graphic() { b } else { b'?' };
                let _ = n.write_char(char::from(ch));
            }
        }
        _ => {
            let _ = write!(n, "NVIDIA DP {:#x}", display_id);
        }
    }
    buf
}

/// The holder's key of a display's port: `"DDDD:BB:SS.F/0xXXXXXXXX"` (PCI address, RM display id).
/// Stable across daemon restarts, so a restarted daemon re-opens the same port and `/dev/cecN`.
pub(crate) fn adapter_key(d: &DisplayFacts) -> String {
    format!("{}/{:#010x}", d.pci, d.display_id)
}

/// The name in a NUL-terminated buffer from [`adapter_name`], as text.
pub(crate) fn name_str(name: &[u8]) -> &str {
    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    core::str::from_utf8(&name[..end]).unwrap_or("?")
}

/// The DRM connector showing a display (`crate::drm::find_connector`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Connector {
    /// N of `/sys/class/drm/cardN`.
    pub(crate) card_no: u32,
    /// Its `connector_id`.
    pub(crate) id: u32,
    /// Connector name such as `"DP-1"`, NUL-terminated.
    pub(crate) name: [u8; 32],
}

/// Why looking up the DRM connector that shows a display's EDID found none: the error side of
/// `Result<Connector, Lookup>` (`crate::drm::find_connector`; `Ok` when exactly one connector has
/// the EDID).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lookup {
    /// The GPU has no DRM card (nvidia-drm not loaded or still probing).
    NoDevice,
    /// No connector of the GPU's cards has the EDID: nvidia-drm has not read it yet (a replug,
    /// F33), nvidia-drm runs without `modeset=1`, an EDID override or mismatch, or RM has no
    /// EDID.
    NotFound,
    /// Several connectors have it.
    Ambiguous,
    /// One connector has it, but the kernel has no `connector_id` sysfs attribute (before 6.5).
    NoConnectorId,
}

/// How long a registered display has been missing from the scans.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Slot {
    missing_since: Option<u64>,
}

impl Slot {
    /// The scan found the display, CEC-capable.
    pub(crate) fn seen(&mut self) {
        self.missing_since = None;
    }

    /// The scan at `now` did not find the display (disconnected, no longer CEC-capable, or its
    /// DPCD unreadable). Returns true when the display is to be forgotten (and its adapter
    /// unregistered): at once while it has no adapter (`registered` false: its registration
    /// failed), else once it has been missing for `delay` ms ([`unregister_delay_ms`]; None:
    /// never).
    pub(crate) fn missing(&mut self, now: u64, registered: bool, delay: Option<u64>) -> bool {
        if !registered {
            return true;
        }
        let since = *self.missing_since.get_or_insert(now);
        delay.is_some_and(|d| now.saturating_sub(since) >= d)
    }

    /// When [`Self::missing`] with `delay` will forget the display: None while the display is
    /// seen, or with no delay limit.
    pub(crate) fn unregister_at(&self, delay: Option<u64>) -> Option<u64> {
        Some(self.missing_since?.saturating_add(delay?))
    }
}
