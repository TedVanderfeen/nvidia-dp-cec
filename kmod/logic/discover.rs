// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Adapter bookkeeping of the in-kernel RM backend's display scan: the
//! adapter name and physical address the helper derives (`src/service.c`
//! `add_adapter()`, `rescan()`), and when an adapter whose display went away
//! is unregistered (`drm_dp_cec.c` `drm_dp_cec_unset_edid()`).

use core::fmt::{self, Write};

use super::edid;
use super::uapi::NVDPCEC_PHYS_ADDR_INVALID;

/// Size of a CEC adapter name buffer, NUL included (`struct cec_adapter`
/// `name`, `nvdpcec_adapter_add.name`).
pub(crate) const NAME_LEN: usize = 32;

/// How long an adapter's display must stay missing before the adapter is
/// unregistered: `drm_dp_cec_unregister_delay`'s default (1 s), which
/// debounces short HPD off-and-on cycles.
pub(crate) const UNREGISTER_DELAY_MS: u64 = 1000;

/// The CEC physical address in `edid`, or invalid if there is no EDID or no
/// HDMI Vendor-Specific Data Block (`rescan()` in `src/service.c`).
pub(crate) fn phys_addr(edid: &[u8]) -> u16 {
    edid::phys_addr(edid).unwrap_or(NVDPCEC_PHYS_ADDR_INVALID)
}

/// Writes into a fixed buffer, silently truncating; one byte stays free for
/// the NUL.
struct NameBuf {
    buf: [u8; NAME_LEN],
    len: usize,
}

impl Write for NameBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes() {
            if self.len + 1 >= NAME_LEN {
                break;
            }
            self.buf[self.len] = b;
            self.len += 1;
        }
        Ok(())
    }
}

/// The adapter name the helper registers: `"NVIDIA <connector>"` (connector
/// name cut to 20 bytes) when the DRM connector is known, else
/// `"NVIDIA DP 0x<display id>"`. `connector` is the connector name such as
/// `b"DP-1"`, up to its first NUL. Returns a NUL-terminated buffer.
pub(crate) fn adapter_name(connector: Option<&[u8]>, display_id: u32) -> [u8; NAME_LEN] {
    let mut n = NameBuf { buf: [0; NAME_LEN], len: 0 };
    let conn = connector.map(|c| {
        let end = c.iter().position(|&b| b == 0).unwrap_or(c.len()).min(20);
        &c[..end]
    });
    // Writing to a NameBuf never fails.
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
    n.buf
}

/// The name in a NUL-terminated buffer from [`adapter_name`], as text.
pub(crate) fn name_str(name: &[u8]) -> &str {
    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    core::str::from_utf8(&name[..end]).unwrap_or("?")
}

/// Whether a registered adapter's display is still there, across scans.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Presence {
    missing_since: Option<u64>,
}

impl Presence {
    /// The scan found the display, CEC-capable.
    pub(crate) fn seen(&mut self) {
        self.missing_since = None;
    }

    /// The scan at `now` did not find the display (disconnected, no longer
    /// CEC-capable, or its DPCD unreadable). Returns true once it has been
    /// missing for at least [`UNREGISTER_DELAY_MS`]: unregister the adapter.
    pub(crate) fn missing(&mut self, now: u64) -> bool {
        let since = *self.missing_since.get_or_insert(now);
        now.saturating_sub(since) >= UNREGISTER_DELAY_MS
    }
}
