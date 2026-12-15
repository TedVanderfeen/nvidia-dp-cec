// SPDX-License-Identifier: GPL-2.0 OR MIT

//! The engine's interfaces: what a scan reports about a display ([`DisplayFacts`]), where it
//! reports it ([`CecPort`]), the handle the module returns ([`AdapterId`]), an adapter's
//! tunnelling state ([`AdapterIo`]) and the requests the CEC framework makes ([`Request`]).
//!
//! The engine reports raw facts; everything about registering a CEC adapter is the module's
//! (`kmod/logic/registry.rs`, D24). One mode serves both backends.

use core::num::NonZeroU32;
use core::ops::DerefMut;

use super::host::PciAddr;
use super::pump::AdapterClock;
use super::tunnel::{BlockReads, Control};

/// The module's handle of a registered adapter (uapi `id`, never 0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AdapterId(pub(crate) NonZeroU32);

impl AdapterId {
    /// The handle a uapi `id` names; None for 0 ("no adapter").
    pub(crate) const fn new(id: u32) -> Option<Self> {
        match NonZeroU32::new(id) {
            Some(n) => Some(Self(n)),
            None => None,
        }
    }

    /// The uapi `id`.
    pub(crate) const fn get(self) -> u32 {
        self.0.get()
    }
}

/// What the scan knows about a CEC-capable display, exactly the non-EDID part of
/// uapi v2's `struct nvdpcec_display` (design §4.4.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DisplayFacts {
    /// The GPU, from `NV0000_CTRL_CMD_GPU_GET_PCI_INFO`.
    pub(crate) pci: PciAddr,
    /// RM display id, exactly one bit set.
    pub(crate) display_id: u32,
    /// DPCD `0x3000`; `DP_CEC_TUNNELING_CAPABLE` is set.
    pub(crate) cec_cap: u8,
    /// DPCD `0x0000`.
    pub(crate) dpcd_rev: u8,
    /// A DP→HDMI branch device (`Probe::hdmi_branch()`).
    pub(crate) hdmi_branch: bool,
    /// Branch or sink OUI\[3\], ID\[6\], HW rev, SW rev\[2\] (`Probe::ident`).
    pub(crate) ident: [u8; 12],
}

/// Tunnelling state the framework asked for and its timing; `src/service.c` `struct adapter`
/// and kmod's `Io`, once. Shared by the pump run and inbound requests (kernel: behind the
/// adapter mutex). `Default` is a new adapter: tunnelling off, nothing pending.
#[derive(Debug, Default)]
pub(crate) struct AdapterIo {
    ctl: Control,
    clock: AdapterClock,
    block: BlockReads,
    /// Tunnelling was disabled with a transmit pending: the next run reports it as failed
    /// (a callback must not report synchronously).
    tx_abort: bool,
    poll_errors: u32,
}

/// An inbound request of the CEC framework (kernel: an adapter callback; helper: a uapi
/// request record).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Request<'a> {
    /// `adap_enable`.
    Enable(bool),
    /// `adap_monitor_all_enable`.
    MonitorAll(bool),
    /// `adap_log_addr`, as a logical-address mask (broadcast bit included).
    LogAddrMask(u16),
    /// `adap_transmit`.
    Transmit {
        /// Attempts the framework asked for; at least 1 is used.
        attempts: u8,
        /// The message, 1..=16 bytes.
        msg: &'a [u8],
    },
}

/// Where the engine reports displays and CEC traffic. Kernel RM backend: `RmPort`, a borrow of
/// the module's `DisplayRegistry` (kmod/rm_backend.rs). Helper: `CtlDevice` (uapi v2,
/// helper/src/ctl_dev.rs). Tests: FakePort.
pub(crate) trait CecPort {
    /// The adapter's tunnelling state while the engine works on it: a lock guard (kernel) or a
    /// borrow (helper).
    type Io<'a>: DerefMut<Target = AdapterIo>
    where
        Self: 'a;
    /// The scan at `now` found this CEC-capable display with this RM-cached EDID (empty if none).
    /// Called for every such display in every scan. Returns the adapter to service, or None while
    /// the module waits (DRM connector or card, F33) or registration failed.
    fn display_seen(&mut self, now: u64, d: &DisplayFacts, edid: &[u8]) -> Option<AdapterId>;
    /// End of a scan. Displays not reported since the previous `scan_done` are missing; the module
    /// debounces and unregisters them (UNREGISTER_DELAY_MS). This is how "display gone" is
    /// expressed: the same per-scan rule for both backends, and the helper keeps no extra state for
    /// it. Returns the time the module wants the next scan by (connector wait, CONNECTOR_RESCAN_MS),
    /// if any.
    fn scan_done(&mut self, now: u64) -> Option<u64>;
    /// The adapter's tunnelling state: locked (kernel) or borrowed (helper). None: no such adapter
    /// any more.
    fn io(&self, id: AdapterId) -> Option<Self::Io<'_>>;
    /// A received CEC message (1..=16 bytes) for the framework.
    fn received(&mut self, id: AdapterId, msg: &[u8]);
    /// The result of the adapter's pending transmit, `NVDPCEC_TX_*`.
    fn tx_done(&mut self, id: AdapterId, status: u32);
}
