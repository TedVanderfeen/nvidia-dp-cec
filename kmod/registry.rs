// SPDX-License-Identifier: GPL-2.0 OR MIT

//! The kernel side of display registration (D24, design `docs/reports/oo-design-76859d7.md`
//! §4.7): the CEC callback data of every adapter, the one `nvdpcec_rs_adap_*` dispatch, and
//! [`ShimRegistrar`], the kernel [`Registrar`] for [`crate::logic::registry::DisplayRegistry`].
//!
//! - **[`KAdapter`]:** the `priv` of every `nvdpcec_rs_adap_*` call, for both GPU access paths.
//!   Its [`Link`] says which path's adapter it is ([`KernelLink`] or [`UserspaceLink`]); the
//!   callbacks match on it (a static dispatch: no function pointers, no global switch). It keeps
//!   the display facts the adapter was registered with, for the debugfs status
//!   (`nvdpcec_rs_adap_status`, [`discover::adapter_status`]).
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
//! # Locking
//!
//! The CEC framework calls the callbacks with its adapter lock held; they take only the link's
//! own lock (kernel: the adapter's `io`) or the userspace GPU access's queue spinlock, and
//! `adap_status` takes none (it reads [`KAdapter`]'s facts, which never change). [`Cec`]
//! calls and [`ShimAdapter::unregister`] take the adapter lock, so they run with at most the
//! path's state mutex held.

use core::ffi::c_void;
use core::ptr::{self, NonNull};
use kernel::ffi::c_int;
use kernel::prelude::*;

use crate::kernel_gpu::{KernelGpuAccess, KernelLink};
use crate::logic::discover::{self, Connector, Lookup, NAME_LEN};
use crate::logic::registry::Registrar;
use crate::shared::dpcd::{DP_CEC_MULTIPLE_LA_CAPABLE, DP_CEC_SNOOPING_CAPABLE};
use crate::shared::engine::{AdapterId, DisplayFacts, Request};
use crate::shared::host::{Level, PciAddr};
use crate::shared::uapi::NVDPCEC_MAX_MSG;
use crate::shim::{self, Cec, CecDesc};
use crate::userspace_gpu::{UserspaceGpuAccess, UserspaceLink};

/// What a registered adapter's CEC callbacks drive. A concrete enum: the shim's
/// `nvdpcec_rs_adap_*(priv, …)` entry points are fixed C functions, so `priv` points to one
/// concrete type ([`KAdapter`]) and the variant says which backend owns it.
pub(crate) enum Link {
    /// Kernel GPU access: the adapter's tunneling state behind its `io` mutex, AUX done
    /// synchronously as `drm_dp_cec.c`. Boxed because the mutex is pinned.
    Kernel(Pin<KBox<KernelLink>>),
    /// Userspace GPU access: what the framework last asked for; requests are queued for the
    /// helper, release queues `NVDPCEC_REQ_RELEASE`.
    Userspace(UserspaceLink),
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
            Link::Userspace(l) => l.release(idle),
        }
    }
}

/// The callback data of a registered adapter: the `priv` of every `nvdpcec_rs_adap_*` call.
pub(crate) struct KAdapter {
    link: Link,
    /// The adapter's name (`/dev/cecN`'s adapter name), NUL-terminated.
    name: [u8; NAME_LEN],
    /// The display facts it was registered with (a change of CEC caps registers it again).
    facts: DisplayFacts,
}

impl KAdapter {
    pub(crate) fn new(link: Link, name: [u8; NAME_LEN], facts: DisplayFacts) -> Self {
        KAdapter { link, name, facts }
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
enum LinkKind {
    /// Kernel GPU access, for [`KernelLink::new`].
    Kernel(NonNull<KernelGpuAccess>),
    /// Userspace GPU access, for [`UserspaceLink::new`].
    Userspace(NonNull<UserspaceGpuAccess>),
}

/// The kernel [`Registrar`], one type for both backends (design §4.7).
pub(crate) struct ShimRegistrar {
    kind: LinkKind,
}

// SAFETY: the access behind `LinkKind` owns the registry this registrar lives in, so it outlives
// the registrar, and it is only used as `&KernelGpuAccess` or `&UserspaceGpuAccess`, which are
// `Sync`.
unsafe impl Send for ShimRegistrar {}

impl ShimRegistrar {
    /// For the kernel GPU access's registry; `access` outlives it.
    pub(crate) fn kernel(access: NonNull<KernelGpuAccess>) -> Self {
        ShimRegistrar { kind: LinkKind::Kernel(access) }
    }

    /// For the userspace GPU access's registry; `access` outlives it.
    pub(crate) fn userspace(access: NonNull<UserspaceGpuAccess>) -> Self {
        ShimRegistrar { kind: LinkKind::Userspace(access) }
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
            LinkKind::Kernel(access) => {
                // The kernel GPU access's registry always names the GPU.
                let gpu = gpu.ok_or(EINVAL.to_errno())?;
                Link::Kernel(KernelLink::new(access, gpu, d.display_id).map_err(|e| e.to_errno())?)
            }
            LinkKind::Userspace(access) => Link::Userspace(UserspaceLink::new(access, id)),
        };
        let adapter =
            KBox::new(KAdapter::new(link, *name, *d), GFP_KERNEL).map_err(|_| ENOMEM.to_errno())?;
        // As drm_dp_cec_attach().
        let desc = CecDesc {
            name: adapter.name.as_ptr().cast(),
            monitor_all: d.cec_cap & DP_CEC_SNOOPING_CAPABLE != 0,
            multiple_la: d.cec_cap & DP_CEC_MULTIPLE_LA_CAPABLE != 0,
            has_connector: conn.is_some(),
            drm_card_no: conn.map_or(0, |c| c.card_no),
            drm_connector_id: conn.map_or(0, |c| c.id),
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
        pr_log(level, msg);
    }
}

/// One message of the shared code at `level` through `pr_*!` (the registrar and the kernel GPU
/// access's `Host`).
pub(crate) fn pr_log(level: Level, msg: core::fmt::Arguments<'_>) {
    match level {
        Level::Err => pr_err!("{}\n", msg),
        Level::Warn => pr_warn!("{}\n", msg),
        Level::Info => pr_info!("{}\n", msg),
        Level::Debug => pr_debug!("{}\n", msg),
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

#[no_mangle]
extern "C" fn nvdpcec_rs_adap_status(priv_: *mut c_void, buf: *mut u8, len: usize) -> usize {
    if buf.is_null() {
        return 0;
    }
    // SAFETY: the shim passes a buffer of `len` bytes that it owns for the call.
    let out = unsafe { core::slice::from_raw_parts_mut(buf, len) };
    // SAFETY: the shim passes the adapter's `priv` (see above).
    let a = unsafe { kadapter(priv_) };
    discover::adapter_status(&a.facts, out)
}
