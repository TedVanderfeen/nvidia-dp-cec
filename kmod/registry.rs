// SPDX-License-Identifier: GPL-2.0 OR MIT

//! The kernel side of display registration (D24, design `docs/reports/oo-design-76859d7.md`
//! §4.7): the CEC callback data of every adapter, the one `nvdpcec_rs_adap_*` dispatch, and
//! [`ShimRegistrar`], the kernel [`Registrar`] for [`crate::logic::registry::DisplayRegistry`].
//!
//! - **[`KAdapter`]:** the `priv` of every `nvdpcec_rs_adap_*` call, for both backends. Its
//!   [`Link`] says which backend's adapter it is; the callbacks match on it (a static dispatch:
//!   no function pointers, no global backend switch).
//! - **[`ShimAdapter`]:** a registered `/dev/cecN` ([`Cec`]) together with its boxed
//!   [`KAdapter`], unregistered before the box is freed. It is the only place that registers a
//!   `priv` with the shim.
//! - **Errno mapping**, once, in the `nvdpcec_rs_adap_*` functions: `adap_enable` and
//!   `adap_monitor_all_enable` report errors only when enabling, `adap_log_addr` only for a valid
//!   logical address, `adap_transmit` always (as `drm_dp_cec.c`). Disabling, and setting the
//!   broadcast-only mask, return 0 even when the backend failed or is gone.
//! - **[`ShimRegistrar`]:** `nvdpcec_shim_drm_find_connector` (errors as [`Lookup`]),
//!   `nvdpcec_shim_cec_add` with the caps from DPCD `0x3000`, the phys addr, RX and TX results,
//!   and `pr_*` logging.
//!
//! Interim (steps 4b and 5 finish it): the backends still keep their own registration tables and
//! only register their callback data as a [`KAdapter`] through [`ShimAdapter::add`]. The
//! [`Link`] variants carry today's per-backend adapter types (RM: [`rm_backend::Adapter`],
//! helper: [`HAdapter`]); 4b replaces the first with `KernelLink`, 5 the second with
//! `UserspaceLink`, and both register through [`ShimRegistrar`].
//!
//! # Locking
//!
//! The CEC framework calls the callbacks with its adapter lock held; they take only the link's
//! own lock (RM: the adapter's `io`) or the helper's queue spinlock. [`Cec`] calls and
//! [`ShimAdapter::unregister`] take the adapter lock, so they run with at most the backend's
//! state mutex held.

use core::ffi::c_void;
use core::ptr::{self, NonNull};
use kernel::ffi::c_int;
use kernel::prelude::*;

use crate::helper::HAdapter;
use crate::logic::discover::{Connector, Lookup, NAME_LEN};
use crate::logic::registry::Registrar;
use crate::rm_backend::{self, RmBackend};
use crate::shared::dpcd::{DP_CEC_MULTIPLE_LA_CAPABLE, DP_CEC_SNOOPING_CAPABLE};
use crate::shared::engine::{AdapterId, DisplayFacts, Request};
use crate::shared::host::{Level, PciAddr};
use crate::shared::uapi::NVDPCEC_MAX_MSG;
use crate::shim::{self, Cec, CecDesc};

/// What a registered adapter's CEC callbacks drive. A concrete enum: the shim's
/// `nvdpcec_rs_adap_*(priv, …)` entry points are fixed C functions, so `priv` points to one
/// concrete type ([`KAdapter`]) and the variant says which backend owns it.
pub(crate) enum Link {
    /// RM backend: the adapter's tunneling state behind its `io` mutex, AUX done synchronously
    /// as `drm_dp_cec.c`. Boxed because the mutex is pinned. Step 4b: `KernelLink`.
    Kernel(Pin<KBox<rm_backend::Adapter>>),
    /// Helper backend: what the framework last asked for; requests are queued for the helper.
    /// Step 5: `UserspaceLink`.
    Userspace(HAdapter),
}

impl Link {
    /// One request of the framework; the caller applies the errno rules (module documentation).
    fn request(&self, req: Request<'_>) -> Result {
        match self {
            Link::Kernel(l) => l.request(req),
            Link::Userspace(l) => l.request(req),
        }
    }

    /// The adapter was unregistered (no callback runs any more); `idle`: its display is still
    /// there, leave the hardware idle.
    fn release(&self, idle: bool) {
        match self {
            Link::Kernel(l) => l.release(idle),
            // uapi v1 has no release request: the helper removes its adapters itself
            // (REMOVE_ADAPTER), or it is gone. Step 5 queues `NVDPCEC_REQ_RELEASE` here.
            Link::Userspace(_) => {}
        }
    }
}

/// The callback data of a registered adapter: the `priv` of every `nvdpcec_rs_adap_*` call.
pub(crate) struct KAdapter {
    link: Link,
    /// The adapter's name (`/dev/cecN`'s adapter name), NUL-terminated.
    name: [u8; NAME_LEN],
}

impl KAdapter {
    pub(crate) fn new(link: Link, name: [u8; NAME_LEN]) -> Self {
        KAdapter { link, name }
    }
}

/// A registered kernel CEC adapter and its callback data ([`Registrar::Adapter`] of
/// [`ShimRegistrar`]). Dropping it unregisters the adapter, then frees the data; it does not
/// tell the link ([`ShimAdapter::unregister`] does).
pub(crate) struct ShimAdapter {
    // Dropped first: the adapter is unregistered before its callback data is freed.
    cec: Cec,
    adapter: KBox<KAdapter>,
}

impl ShimAdapter {
    /// Registers the adapter `desc` describes (the shim copies its name); the CEC callbacks get
    /// `adapter` as `priv`.
    pub(crate) fn add(desc: &CecDesc, adapter: KBox<KAdapter>) -> Result<Self> {
        let priv_ = ptr::from_ref::<KAdapter>(&adapter).cast::<c_void>();
        // SAFETY: the box is kept next to the `Cec`, which is dropped (unregistered) before it;
        // the callbacks read `priv_` as a `KAdapter` (`kadapter`).
        let cec = unsafe { Cec::add(desc, priv_) }?;
        Ok(ShimAdapter { cec, adapter })
    }

    pub(crate) fn cec(&self) -> &Cec {
        &self.cec
    }

    pub(crate) fn link(&self) -> &Link {
        &self.adapter.link
    }

    pub(crate) fn name(&self) -> &[u8; NAME_LEN] {
        &self.adapter.name
    }

    /// Unregisters the adapter (no callback after this), then releases its link (`idle`: the
    /// display is still there, leave the hardware idle; the framework does not disable an
    /// unregistered adapter, `shim.h`).
    pub(crate) fn unregister(self, idle: bool) {
        let ShimAdapter { cec, adapter } = self;
        drop(cec);
        adapter.link.release(idle);
    }
}

/// `nvdpcec_shim_drm_find_connector`'s errno as the registry's [`Lookup`].
pub(crate) fn lookup(err: Error) -> Lookup {
    if err == ENODEV {
        Lookup::NoDevice
    } else if err == EEXIST {
        Lookup::Ambiguous
    } else {
        Lookup::NotFound
    }
}

/// Which [`Link`] [`ShimRegistrar::register`] builds.
// Steps 4b and 5 register through `ShimRegistrar` and remove this `allow`.
#[allow(dead_code)]
enum LinkKind {
    /// RM backend, for [`rm_backend::Adapter::new`]. Step 4b: `NonNull<KernelGpuAccess>`.
    Kernel(NonNull<RmBackend>),
    /// Helper backend; today's [`HAdapter`] reaches it through the backend's global. Step 5:
    /// `NonNull<UserspaceGpuAccess>`.
    Userspace,
}

/// The kernel [`Registrar`], one type for both backends (design §4.7).
pub(crate) struct ShimRegistrar {
    kind: LinkKind,
}

// SAFETY: the backend behind `LinkKind::Kernel` owns the registry this registrar lives in, so it
// outlives the registrar, and it is only used as `&RmBackend`, which is `Sync`.
unsafe impl Send for ShimRegistrar {}

// Steps 4b and 5 register through it and remove this `allow`.
#[allow(dead_code)]
impl ShimRegistrar {
    /// For the RM backend's registry; `backend` outlives it.
    pub(crate) fn kernel(backend: NonNull<RmBackend>) -> Self {
        ShimRegistrar { kind: LinkKind::Kernel(backend) }
    }

    /// For the helper backend's registry.
    pub(crate) fn userspace() -> Self {
        ShimRegistrar { kind: LinkKind::Userspace }
    }
}

impl Registrar for ShimRegistrar {
    type Adapter = ShimAdapter;

    fn find_connector(&self, pci: PciAddr, edid: &[u8]) -> Result<Connector, Lookup> {
        shim::drm_find_connector(pci, edid).map_err(lookup)
    }

    fn register(
        &mut self,
        id: AdapterId,
        gpu: Option<usize>,
        d: &DisplayFacts,
        name: &[u8; NAME_LEN],
        conn: Option<&Connector>,
    ) -> Result<ShimAdapter, i32> {
        let link = match self.kind {
            LinkKind::Kernel(backend) => {
                // The RM backend's registry always names the GPU.
                let gpu = gpu.ok_or(EINVAL.to_errno())?;
                Link::Kernel(
                    rm_backend::Adapter::new(backend, gpu, d.display_id).map_err(|e| e.to_errno())?,
                )
            }
            LinkKind::Userspace => Link::Userspace(HAdapter::new(id.get())),
        };
        let adapter =
            KBox::new(KAdapter::new(link, *name), GFP_KERNEL).map_err(|_| ENOMEM.to_errno())?;
        // As drm_dp_cec_attach().
        let desc = CecDesc {
            name: adapter.name.as_ptr().cast(),
            monitor_all: d.cec_cap & DP_CEC_SNOOPING_CAPABLE != 0,
            multiple_la: d.cec_cap & DP_CEC_MULTIPLE_LA_CAPABLE != 0,
            has_connector: conn.is_some(),
            drm_card_no: conn.map_or(0, |c| c.card_no),
            drm_connector_id: conn.map_or(0, |c| c.id),
            has_pci: true,
            pci_domain: d.pci.domain,
            pci_bus: d.pci.bus,
            pci_devfn: d.pci.devfn,
        };
        ShimAdapter::add(&desc, adapter).map_err(|e| e.to_errno())
    }

    fn unregister(&mut self, a: ShimAdapter, idle: bool) {
        a.unregister(idle);
    }

    fn set_phys_addr(&mut self, a: &ShimAdapter, pa: u16) {
        a.cec.set_phys_addr(pa);
    }

    fn received(&mut self, a: &ShimAdapter, msg: &[u8]) {
        a.cec.received(msg);
    }

    fn tx_done(&mut self, a: &ShimAdapter, status: u32) {
        a.cec.tx_done(status);
    }

    fn log(&self, level: Level, msg: core::fmt::Arguments<'_>) {
        match level {
            Level::Err => pr_err!("{}\n", msg),
            Level::Warn => pr_warn!("{}\n", msg),
            Level::Info => pr_info!("{}\n", msg),
            Level::Debug => pr_debug!("{}\n", msg),
        }
    }
}

// --------------------------------------------------------------- CEC adapter callbacks (shim.h)
//
// The shim's cec_adap_ops call these with the framework's adapter lock held, in process context.
// `priv_` is the `KAdapter` of a `ShimAdapter`; it stays valid until `nvdpcec_shim_cec_remove()`
// for the adapter returns, after which no call happens.

/// # Safety
///
/// `priv_` is the `priv` of a registered [`ShimAdapter`] (see above).
unsafe fn kadapter<'a>(priv_: *mut c_void) -> &'a KAdapter {
    // SAFETY: the caller guarantees `priv_` points to a registered adapter's `KAdapter`.
    unsafe { &*priv_.cast::<KAdapter>() }
}

/// The framework sees `res`'s error only when it matters (module documentation).
fn errno(res: Result, matters: bool) -> c_int {
    match res {
        Err(e) if matters => e.to_errno(),
        _ => 0,
    }
}

#[no_mangle]
extern "C" fn nvdpcec_rs_adap_enable(priv_: *mut c_void, enable: bool) -> c_int {
    // SAFETY: the shim passes the adapter's `priv` (see above).
    let a = unsafe { kadapter(priv_) };
    errno(a.link.request(Request::Enable(enable)), enable)
}

#[no_mangle]
extern "C" fn nvdpcec_rs_adap_monitor_all(priv_: *mut c_void, enable: bool) -> c_int {
    // SAFETY: the shim passes the adapter's `priv` (see above).
    let a = unsafe { kadapter(priv_) };
    errno(a.link.request(Request::MonitorAll(enable)), enable)
}

#[no_mangle]
extern "C" fn nvdpcec_rs_adap_log_addr(priv_: *mut c_void, mask: u16, addr_valid: bool) -> c_int {
    // SAFETY: the shim passes the adapter's `priv` (see above).
    let a = unsafe { kadapter(priv_) };
    errno(a.link.request(Request::LogAddrMask(mask)), addr_valid)
}

#[no_mangle]
extern "C" fn nvdpcec_rs_adap_transmit(
    priv_: *mut c_void,
    attempts: u8,
    msg: *const u8,
    len: u8,
) -> c_int {
    if msg.is_null() || len == 0 || usize::from(len) > NVDPCEC_MAX_MSG {
        return EINVAL.to_errno();
    }
    // SAFETY: the shim passes the framework's message buffer, `len` bytes long.
    let msg = unsafe { core::slice::from_raw_parts(msg, usize::from(len)) };
    // SAFETY: the shim passes the adapter's `priv` (see above).
    let a = unsafe { kadapter(priv_) };
    errno(a.link.request(Request::Transmit { attempts, msg }), true)
}
