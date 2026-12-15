// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Adapter bookkeeping of the helper's display registration: the adapter name
//! and physical address, when an adapter is registered relative to its DRM
//! connector ([`Slot::seen`]), when an adapter whose display went away is
//! unregistered (`drm_dp_cec.c` `drm_dp_cec_unset_edid()`, [`Slot::missing`]),
//! the adapter's debugfs status ([`adapter_status`]) and the uapi 0.3 record
//! that registers it ([`adapter_add`]).
//!
//! # Connector info
//!
//! The CEC framework fixes an adapter's name and capabilities (with or without
//! `CEC_CAP_CONNECTOR_INFO`) when it is allocated; `cec_s_conn_info()` can only
//! fill in the connector of an adapter allocated with that capability, and the
//! name would stay wrong. So the connector has to be known at registration.
//! The RM reports a replugged display about 0.6 s before nvidia-drm has read
//! its EDID, and at boot the DRM card may still be probing its connectors.
//! Hence:
//! - a new display's adapter waits up to [`CONNECTOR_WAIT_MS`] for a DRM
//!   connector with its EDID (the scan runs every [`CONNECTOR_RESCAN_MS`]
//!   meanwhile), then is registered without connector info;
//! - except when the module still holds the adapter a stopped helper
//!   registered without connector info: when the wait starts, the helper
//!   takes that one over at once ([`Action::TryReattach`], uapi
//!   `NVDPCEC_ADD_REATTACH_ONLY`), because the module's orphan grace is no
//!   longer than the wait;
//! - an adapter registered without connector info is registered again, with
//!   it, as soon as a later scan finds the connector;
//! - while the GPU has no DRM card at all, registration waits for it;
//! - on kernels without the `connector_id` sysfs attribute (before 6.5) the
//!   connector can't be reported, so the adapter is registered at once
//!   without connector info ([`Lookup::NoConnectorId`]).

use core::fmt::{self, Write};

use crate::shared::dpcd::{DP_CEC_MULTIPLE_LA_CAPABLE, DP_CEC_SNOOPING_CAPABLE};
use crate::shared::edid;
use crate::shared::engine::DisplayFacts;
use crate::shared::uapi::{
    NvdpcecAdapterAdd, NVDPCEC_ADD_HAS_CONNECTOR, NVDPCEC_ADD_REATTACH_ONLY, NVDPCEC_CAP_MULTIPLE_LA,
    NVDPCEC_CAP_SNOOPING, NVDPCEC_KEY_LEN, NVDPCEC_NAME_LEN, NVDPCEC_PHYS_ADDR_INVALID, NVDPCEC_STATUS_LEN,
};

/// Size of a CEC adapter name buffer, NUL included (`struct cec_adapter`
/// `name`, uapi `NVDPCEC_NAME_LEN`).
pub(crate) const NAME_LEN: usize = NVDPCEC_NAME_LEN;

/// No physical address: `CEC_PHYS_ADDR_INVALID`, which the module passes
/// through to `cec_s_phys_addr()`.
pub(crate) const PHYS_ADDR_INVALID: u16 = NVDPCEC_PHYS_ADDR_INVALID;

/// How long an adapter's display must stay missing before the adapter is
/// unregistered, by default: `run --unregister-delay`'s default (in
/// seconds, [`unregister_delay_ms`]). It rides out the HPD drops of HDMI mode
/// switches, HDCP and TV power-up (tracker F32, F45, F47) without
/// unregistering and registering `/dev/cecN` again. drm's default is 1 s;
/// a shorter delay gains nothing here, since `CEC_CAP_NEEDS_HPD` already stops
/// transmits while HDMI is down.
pub(crate) const UNREGISTER_DELAY_MS: u64 = 5_000;

/// An unregister delay of this many seconds or more never unregisters an
/// adapter whose display went away (`drm_dp_cec.c` `NEVER_UNREG_DELAY`).
pub(crate) const NEVER_UNREGISTER_S: u32 = 1000;

/// The unregister delay in ms for `run --unregister-delay` of `secs` seconds,
/// with `drm_dp_cec_unregister_delay`'s meaning: 0 = at the first scan that
/// misses the display, below [`NEVER_UNREGISTER_S`] that many seconds, else
/// None (never). Every value is valid, as in drm.
pub(crate) fn unregister_delay_ms(secs: u32) -> Option<u64> {
    (secs < NEVER_UNREGISTER_S).then(|| u64::from(secs) * 1000)
}

/// The CEC physical address in `edid`, or invalid if there is no EDID or no
/// HDMI Vendor-Specific Data Block.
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

/// The adapter name the helper registers: `"NVIDIA <connector>"` (connector
/// name cut to 20 bytes) when the DRM connector is known, else
/// `"NVIDIA DP 0x<display id>"`. `connector` is the connector name such as
/// `b"DP-1"`, up to its first NUL. Returns a NUL-terminated buffer.
pub(crate) fn adapter_name(connector: Option<&[u8]>, display_id: u32) -> [u8; NAME_LEN] {
    let mut buf = [0; NAME_LEN];
    // One byte stays free for the NUL.
    let mut n = SliceBuf { buf: &mut buf[..NAME_LEN - 1], len: 0 };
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
    buf
}

/// The adapter's lines in its debugfs status (`/sys/kernel/debug/cec/cecN/status`, the
/// `adap_status` callback), from the facts it was registered with, without AUX: written to
/// `out`, truncated to fit; returns the length. As `drm_dp_cec_adap_status()`: OUI, ID (non-
/// printable bytes as `\ooo`), HW revision, and the FW/SW revision in decimal and hex ("at least
/// one vendor always reports this in hex"); then the DPCD revision, the CEC capabilities
/// (`0x3000`) and whether the identity is a DP-HDMI branch's or the sink's.
pub(crate) fn adapter_status(d: &DisplayFacts, out: &mut [u8]) -> usize {
    let mut w = SliceBuf { buf: out, len: 0 };
    let id = &d.ident;
    // Writing to a SliceBuf never fails.
    let _ = write!(w, "OUI: {:02x}-{:02x}-{:02x}\nID: ", id[0], id[1], id[2]);
    let dev = &id[3..9];
    for &b in &dev[..dev.iter().position(|&b| b == 0).unwrap_or(dev.len())] {
        let _ = if (b.is_ascii_graphic() && b != b'\\') || b == b' ' {
            w.write_char(char::from(b))
        } else {
            write!(w, "\\{:03o}", b)
        };
    }
    let _ = write!(
        w,
        "\nHW Rev: {}.{}\nFW/SW Rev: {}.{} ({:#04x}.{:#04x})\nDPCD Rev: {}.{}\nCEC Caps: {:#04x}\nDevice: {}\n",
        id[9] >> 4,
        id[9] & 0xf,
        id[10],
        id[11],
        id[10],
        id[11],
        d.dpcd_rev >> 4,
        d.dpcd_rev & 0xf,
        d.cec_cap,
        if d.hdmi_branch { "DP-HDMI branch" } else { "sink" }
    );
    w.len
}

/// The uapi 0.3 key of a display's adapter: `"DDDD:BB:SS.F/dp-0xXXXXXXXX"` (PCI
/// address, RM display id), NUL-terminated. The module re-attaches a closed
/// helper's adapter by it.
pub(crate) fn adapter_key(d: &DisplayFacts) -> [u8; NVDPCEC_KEY_LEN] {
    let mut key = [0; NVDPCEC_KEY_LEN];
    // One byte stays free for the NUL; the key is 26 bytes.
    let mut w = SliceBuf { buf: &mut key[..NVDPCEC_KEY_LEN - 1], len: 0 };
    let _ = write!(w, "{}/dp-{:#010x}", d.pci, d.display_id);
    key
}

/// The `NVDPCEC_IOC_ADD_ADAPTER` record that registers display `d`'s adapter
/// under `name` (from [`adapter_name`]), with connector info when `conn` is
/// known: [`adapter_key`], the [`adapter_status`] text, the CEC capabilities
/// from DPCD `0x3000` (as `drm_dp_cec_attach()`) and the GPU's PCI address.
pub(crate) fn adapter_add(d: &DisplayFacts, name: &[u8; NAME_LEN], conn: Option<&Connector>) -> NvdpcecAdapterAdd {
    let mut a = NvdpcecAdapterAdd {
        key: adapter_key(d),
        name: *name,
        status: [0; NVDPCEC_STATUS_LEN],
        caps: 0,
        flags: 0,
        drm_card_no: 0,
        drm_connector_id: 0,
        pci_domain: d.pci.domain,
        pci_bus: d.pci.bus,
        pci_devfn: d.pci.devfn,
        id: 0,
    };
    // One byte stays free for the NUL.
    adapter_status(d, &mut a.status[..NVDPCEC_STATUS_LEN - 1]);
    if d.cec_cap & DP_CEC_SNOOPING_CAPABLE != 0 {
        a.caps |= NVDPCEC_CAP_SNOOPING;
    }
    if d.cec_cap & DP_CEC_MULTIPLE_LA_CAPABLE != 0 {
        a.caps |= NVDPCEC_CAP_MULTIPLE_LA;
    }
    if let Some(c) = conn {
        a.flags = NVDPCEC_ADD_HAS_CONNECTOR;
        a.drm_card_no = c.card_no;
        a.drm_connector_id = c.id;
    }
    a
}

/// The `NVDPCEC_IOC_ADD_ADAPTER` record that only re-attaches the module's
/// orphaned adapter of display `d`, registered without connector info:
/// [`adapter_add`] without a connector, plus `NVDPCEC_ADD_REATTACH_ONLY`. The
/// module answers `ENOENT` and changes nothing when it holds no such orphan.
pub(crate) fn adapter_reattach(d: &DisplayFacts, name: &[u8; NAME_LEN]) -> NvdpcecAdapterAdd {
    NvdpcecAdapterAdd { flags: NVDPCEC_ADD_REATTACH_ONLY, ..adapter_add(d, name, None) }
}

/// The name in a NUL-terminated buffer from [`adapter_name`], as text.
pub(crate) fn name_str(name: &[u8]) -> &str {
    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    core::str::from_utf8(&name[..end]).unwrap_or("?")
}

/// How long a new display's adapter waits for a DRM connector with its EDID
/// before it is registered without connector info (module documentation).
pub(crate) const CONNECTOR_WAIT_MS: u64 = 10_000;

/// Rescan interval while an adapter waits for its DRM connector.
pub(crate) const CONNECTOR_RESCAN_MS: u64 = 500;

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

/// Why looking up the DRM connector that shows a display's EDID found none:
/// the error side of `Result<Connector, Lookup>` (`crate::drm::find_connector`;
/// `Ok` when exactly one connector has the EDID).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lookup {
    /// The GPU has no DRM card yet (nvidia-drm not loaded or still probing).
    NoDevice,
    /// No connector of the GPU's cards has the EDID: nvidia-drm has not read
    /// it yet (a replug, F33), nvidia-drm runs without `modeset=1`, an EDID
    /// override or mismatch, or RM has no EDID.
    NotFound,
    /// Several connectors have it; waiting does not help.
    Ambiguous,
    /// One connector has it, but the kernel has no `connector_id` sysfs
    /// attribute (before 6.5); waiting does not help.
    NoConnectorId,
}

/// The display's adapter, as the scan sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Registration {
    /// Not registered (yet).
    Pending,
    /// Registered without connector info.
    WithoutConnector,
    /// Registered with connector info.
    WithConnector,
}

/// What to do with a display the scan found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// Nothing.
    Keep,
    /// Register the adapter, with the connector if the lookup found one.
    Register,
    /// The connector wait starts (the first [`Lookup::NotFound`]): take over
    /// the module's orphaned adapter of the display without connector info
    /// if it holds one, else as [`Action::WaitConnector`].
    TryReattach,
    /// The adapter has no connector info and the lookup found the connector:
    /// unregister it and register it again.
    Reregister,
    /// Do not register yet; scan again within [`CONNECTOR_RESCAN_MS`].
    WaitConnector,
    /// Do not register yet (no DRM card); scan again at the regular rescan.
    WaitDevice,
}

/// A CEC-capable display's state across scans: how long its adapter has
/// waited for the DRM connector, and how long the display has been missing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Slot {
    connector_wait_since: Option<u64>,
    missing_since: Option<u64>,
}

impl Slot {
    /// The scan at `now` found the display, CEC-capable, with its adapter in
    /// `reg`. `lookup` looks up the DRM connector; it is called only when the
    /// answer matters (not for an adapter that has its connector info).
    pub(crate) fn seen(
        &mut self,
        now: u64,
        reg: Registration,
        lookup: impl FnOnce() -> Result<Connector, Lookup>,
    ) -> Action {
        self.missing_since = None;
        match reg {
            Registration::WithConnector => Action::Keep,
            Registration::WithoutConnector => match lookup() {
                Ok(_) => Action::Reregister,
                Err(_) => Action::Keep,
            },
            Registration::Pending => match lookup() {
                Ok(_) | Err(Lookup::Ambiguous | Lookup::NoConnectorId) => Action::Register,
                Err(Lookup::NoDevice) => Action::WaitDevice,
                Err(Lookup::NotFound) => match self.connector_wait_since {
                    None => {
                        self.connector_wait_since = Some(now);
                        Action::TryReattach
                    }
                    Some(since) if now.saturating_sub(since) >= CONNECTOR_WAIT_MS => Action::Register,
                    Some(_) => Action::WaitConnector,
                },
            },
        }
    }

    /// The scan at `now` did not find the display (disconnected, no longer
    /// CEC-capable, or its DPCD unreadable). Returns true when the display is
    /// to be forgotten (and its adapter unregistered): at once while it is
    /// [`Registration::Pending`] (if it comes back, it waits for its connector
    /// afresh), else once it has been missing for `delay` ms
    /// ([`unregister_delay_ms`]; None: never).
    pub(crate) fn missing(&mut self, now: u64, reg: Registration, delay: Option<u64>) -> bool {
        if reg == Registration::Pending {
            return true;
        }
        let since = *self.missing_since.get_or_insert(now);
        delay.is_some_and(|d| now.saturating_sub(since) >= d)
    }

    /// When [`Self::missing`] with `delay` will forget the display: None
    /// while the display is seen, or with no delay limit.
    pub(crate) fn unregister_at(&self, delay: Option<u64>) -> Option<u64> {
        Some(self.missing_since?.saturating_add(delay?))
    }
}
