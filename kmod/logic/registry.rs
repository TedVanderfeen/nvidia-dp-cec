// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Display registration in the module, for both backends (D24, design
//! `docs/reports/oo-design-76859d7.md` §4.7): the kernel effects behind [`Registrar`].
//!
//! The RM backend reports displays through the engine's `CecPort`, the helper backend through
//! uapi v2's `IOC_DISPLAY`/`IOC_SCAN_DONE`; both end in one registry over a [`Registrar`].

use super::discover::{Connector, Lookup, NAME_LEN};
use crate::shared::engine::{AdapterId, DisplayFacts};
use crate::shared::host::{Level, PciAddr};

/// The kernel effects of registration. Kernel: ShimRegistrar<L> (kmod/registry.rs). Tests:
/// FakeRegistrar.
pub(crate) trait Registrar {
    /// A registered `/dev/cecN` with its callback data.
    type Adapter;
    /// nvdpcec_shim_drm_find_connector (D11, F23): the one connector lookup in the project.
    fn find_connector(&self, pci: PciAddr, edid: &[u8]) -> Result<Connector, Lookup>;
    /// nvdpcec_shim_cec_add with the CEC caps derived from `cec_cap` (as drm_dp_cec_attach()).
    /// Err: a negative errno.
    fn register(
        &mut self,
        id: AdapterId,
        d: &DisplayFacts,
        name: &[u8; NAME_LEN],
        conn: Option<&Connector>,
    ) -> Result<Self::Adapter, i32>;
    /// Unregister (no callback after it returns), then tell the backend's link: `idle` = the
    /// display is still there, leave the hardware idle.
    fn unregister(&mut self, a: Self::Adapter, idle: bool);
    /// `cec_s_phys_addr()`; `pa` may be `CEC_PHYS_ADDR_INVALID`.
    fn set_phys_addr(&mut self, a: &Self::Adapter, pa: u16);
    /// A received CEC message for the framework.
    fn received(&mut self, a: &Self::Adapter, msg: &[u8]);
    /// The result of the adapter's pending transmit, `NVDPCEC_TX_*`.
    fn tx_done(&mut self, a: &Self::Adapter, status: u32);
    /// One log message, without a trailing newline.
    fn log(&self, level: Level, msg: core::fmt::Arguments<'_>);
}
