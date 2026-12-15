// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Userspace GPU access (`gpu_access=userspace`, Decision 6): the control device
//! `/dev/nvidia-dp-cec` (`include/uapi`, v2) for the helper, which does the RM access (scan, AUX
//! I/O) through `/dev/nvidiactl` (closed driver, open drivers before 565, kCFI kernels). The module
//! keeps the display registration ([`DisplayRegistry`], design §4.7 and §5.2.1, D24); the protocol
//! rules are in [`crate::logic::ctl`], the file operations in the shim.
//!
//! - One opener; requests wait in a [`RequestQueue`] of 64 that refuses them with `ENODEV`
//!   without a helper and `EBUSY` when full.
//! - Everything but HELLO fails with `EPROTO` until HELLO succeeds; event records for unknown
//!   adapter ids are ignored.
//! - `IOC_DISPLAY` feeds one display of the helper's scan into the registry (EDID copied from
//!   the helper into a buffer allocated once) and answers with its adapter id, 0 while the module
//!   waits; `IOC_SCAN_DONE` ends the scan and answers with the relative `rescan_ms`.
//! - An unregistered adapter's [`UserspaceLink`] queues `NVDPCEC_REQ_RELEASE` (with `idle` when
//!   its display is still there), before any request for a successor's fresh id.
//! - A transmit is pending from its request until the helper's TX_DONE; pending transmits fail
//!   when the helper closes the device.
//! - When the helper closes the device its displays are orphaned and their adapters removed after
//!   `NVDPCEC_ORPHAN_GRACE_MS`, unless a restarted helper reports the same (PCI, display id)
//!   again: that keeps the id and replays the last enable, monitor-all and mask requests.
//!
//! # Locking
//!
//! `state` (mutex) → `queue` (spinlock). The registry, and with it every [`Cec`] call and
//! drop, runs under `state`. The CEC callbacks run under the framework's adapter lock and take
//! only `queue`. [`nvdpcec_rs_ctl_readable`] takes no lock (it runs as a wait condition).
//!
//! [`Cec`]: crate::shim::Cec

use core::ffi::c_void;
use core::ptr::{self, addr_of_mut, NonNull};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU16, AtomicU32, Ordering};
use kernel::ffi::{c_int, c_long};
use kernel::prelude::*;
use kernel::sync::{Mutex, SpinLock};
use kernel::time::{Instant, Monotonic};
use kernel::workqueue::{impl_has_delayed_work, new_delayed_work, DelayedWork, WorkItem};
use kernel::{new_mutex, new_spinlock};

use crate::logic::ctl::{self, Event, QueueError, RequestQueue};
use crate::logic::discover::unregister_delay_ms;
use crate::logic::registry::{rescan_ms, DisplayRegistry};
use crate::registry::{Link, ShimAdapter, ShimRegistrar};
use crate::shared::engine::{AdapterId, Request};
use crate::shared::uapi::*;
use crate::shim::{self, CtlDevice, EPROTO, EPROTONOSUPPORT};
use crate::wq::{Borrowed, Queue};

/// The running userspace GPU access, for the `nvdpcec_rs_ctl_*` entry points. Set before the
/// control device is registered, cleared after it is unregistered and every adapter removed.
static ACCESS: AtomicPtr<UserspaceGpuAccess> = AtomicPtr::new(ptr::null_mut());

#[pin_data]
pub(crate) struct UserspaceGpuAccess {
    /// The registry and the device state; the `KBox` keeps the registry off the stack.
    #[pin]
    state: Mutex<KBox<UserspaceState>>,
    #[pin]
    queue: SpinLock<RequestQueue>,
    /// `queue.len()`, for [`nvdpcec_rs_ctl_readable`].
    queued: AtomicU32,
    #[pin]
    orphan_work: DelayedWork<UserspaceGpuAccess>,
    wq: Queue,
    /// The registry's clock (ms since start).
    t0: Instant<Monotonic>,
    stopping: AtomicBool,
}

impl_has_delayed_work! {
    impl HasDelayedWork<Self> for UserspaceGpuAccess { self.orphan_work }
}

impl WorkItem for UserspaceGpuAccess {
    type Pointer = Borrowed<Self>;

    /// The grace period after the helper closed the device ended.
    fn run(this: Borrowed<Self>) {
        if this.stopping.load(Ordering::Acquire) {
            return;
        }
        this.state.lock().registry.remove_orphans();
    }
}

struct UserspaceState {
    registry: DisplayRegistry<ShimRegistrar>,
    /// The EDID of the `IOC_DISPLAY` being handled.
    edid: [u8; NVDPCEC_EDID_MAX],
    open: bool,
    hello: bool,
}

/// [`Link::Userspace`]'s payload: what the framework last asked of the adapter, for a replay;
/// requests are queued for the helper under the adapter's uapi id.
pub(crate) struct UserspaceLink {
    access: NonNull<UserspaceGpuAccess>,
    id: u32,
    /// Set together with queueing a transmit (under `queue`), cleared by its TX_DONE.
    tx_pending: AtomicBool,
    enabled: AtomicBool,
    monitor_all: AtomicBool,
    log_addr_mask: AtomicU16,
}

// SAFETY: `access` points to the pinned `UserspaceGpuAccess` whose registry owns the adapter (it
// outlives every link) and is only used as `&UserspaceGpuAccess`, which is `Sync`; the rest are
// atomics.
unsafe impl Send for UserspaceLink {}
// SAFETY: as above.
unsafe impl Sync for UserspaceLink {}

/// The running access; see [`ACCESS`].
fn access<'a>() -> Option<&'a UserspaceGpuAccess> {
    // SAFETY: a non-null `ACCESS` points to the pinned `UserspaceGpuAccess`, which stays
    // allocated until after `ACCESS` is cleared in `UserspaceGpuAccess::stop`, after which no
    // entry point runs.
    unsafe { ACCESS.load(Ordering::Acquire).as_ref() }
}

/// The adapter's [`Link::Userspace`] payload; this path registers no other.
fn userspace_link(a: &ShimAdapter) -> Option<&UserspaceLink> {
    match a.link() {
        Link::Userspace(l) => Some(l),
        Link::Kernel(_) => None,
    }
}

impl UserspaceGpuAccess {
    /// Creates the state and registers the control device. Owns the device until
    /// [`UserspaceGpuAccess::stop`].
    pub(crate) fn start() -> Result<(Pin<KBox<Self>>, CtlDevice)> {
        let wq = Queue::new()?;
        let mut state = KBox::<UserspaceState>::new_uninit(GFP_KERNEL)?;
        let st = state.as_mut_ptr();
        // SAFETY: `st` points to a fresh allocation for one `UserspaceState`; these fields are
        // written in place, the registry below.
        unsafe {
            addr_of_mut!((*st).edid).write_bytes(0, 1);
            addr_of_mut!((*st).open).write(false);
            addr_of_mut!((*st).hello).write(false);
        }
        let this = KBox::pin_init(
            pin_init!(&this in UserspaceGpuAccess {
                state <- new_mutex!({
                    // SAFETY: the registry field of the allocation above, built in place; the
                    // registrar's `this` is the address of the access being built, which outlives
                    // the registry (it owns it).
                    unsafe {
                        DisplayRegistry::init_at(
                            addr_of_mut!((*st).registry),
                            ShimRegistrar::userspace(this),
                            unregister_delay_ms(shim::unregister_delay_param()),
                        )
                    };
                    // SAFETY: every field is initialised.
                    unsafe { state.assume_init() }
                }),
                queue <- new_spinlock!(RequestQueue::new()),
                queued: AtomicU32::new(0),
                orphan_work <- new_delayed_work!("nvidia_dp_cec_orphans"),
                wq,
                t0: Instant::now(),
                stopping: AtomicBool::new(false),
            }),
            GFP_KERNEL,
        )?;
        ACCESS.store(ptr::from_ref::<UserspaceGpuAccess>(&this).cast_mut(), Ordering::Release);
        match CtlDevice::register() {
            Ok(dev) => {
                pr_info!(
                    "using userspace GPU access: /dev/{} waits for nvidia-dp-cec-helper (uapi v{})\n",
                    NVDPCEC_DEVICE_NAME,
                    NVDPCEC_UAPI_VERSION
                );
                Ok((this, dev))
            }
            Err(e) => {
                pr_err!("cannot register /dev/{} ({:?})\n", NVDPCEC_DEVICE_NAME, e);
                ACCESS.store(ptr::null_mut(), Ordering::Release);
                Err(e)
            }
        }
    }

    /// Unregisters the control device and removes every adapter. No helper has the device open
    /// (it pins the module).
    pub(crate) fn stop(&self, dev: CtlDevice) {
        drop(dev);
        self.stopping.store(true, Ordering::SeqCst);
        self.wq.cancel(&self.orphan_work);
        self.state.lock().registry.clear(false);
        ACCESS.store(ptr::null_mut(), Ordering::Release);
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.t0.elapsed().as_millis()).unwrap_or(0)
    }

    /// Queues a request for the helper and wakes it; `tx` is marked pending in the same critical
    /// section, so a concurrent close either sees it or refuses the request.
    fn queue_request(&self, req: &NvdpcecRequest, tx: Option<&AtomicBool>) -> Result<(), QueueError> {
        {
            let mut q = self.queue.lock();
            q.push(req)?;
            if let Some(tx) = tx {
                tx.store(true, Ordering::Release);
            }
            self.queued.store(q.len() as u32, Ordering::Release);
        }
        shim::ctl_wake();
        Ok(())
    }

    /// `NVDPCEC_IOC_DISPLAY`: one display of the helper's scan.
    fn display(&self, st: &mut UserspaceState, rec: &mut NvdpcecDisplay) -> c_int {
        let Some(facts) = ctl::display(rec) else {
            return EINVAL.to_errno();
        };
        let UserspaceState { registry, edid, .. } = st;
        let edid = &mut edid[..rec.edid_len as usize];
        if !edid.is_empty() {
            if let Err(e) = shim::copy_from_user(edid, rec.edid_ptr) {
                return e.to_errno();
            }
        }
        if let Some(id) = registry.reattach(facts.pci, facts.display_id) {
            // A restarted helper reattaching: bring the adapter back to the state the framework
            // last asked for.
            if let Some(l) = registry.adapter(id).and_then(userspace_link) {
                for req in ctl::replay(
                    id.get(),
                    l.enabled.load(Ordering::Acquire),
                    l.monitor_all.load(Ordering::Acquire),
                    l.log_addr_mask.load(Ordering::Acquire),
                ) {
                    // Refused only without a helper or with a full queue, as any request.
                    let _ = self.queue_request(&req, None);
                }
            }
        }
        rec.id = registry.display_seen(self.now_ms(), None, &facts, edid).map_or(0, AdapterId::get);
        0
    }
}

impl UserspaceLink {
    /// The link of adapter `id`, registered in `access`'s registry: nothing asked for yet.
    pub(crate) fn new(access: NonNull<UserspaceGpuAccess>, id: AdapterId) -> Self {
        UserspaceLink {
            access,
            id: id.get(),
            tx_pending: AtomicBool::new(false),
            enabled: AtomicBool::new(false),
            monitor_all: AtomicBool::new(false),
            log_addr_mask: AtomicU16::new(0),
        }
    }

    fn access(&self) -> &UserspaceGpuAccess {
        // SAFETY: the access owns the registry that owns this link, so it outlives it.
        unsafe { self.access.as_ref() }
    }

    /// Queues `req`; `ENODEV` without a helper attached, `EBUSY` when the queue is full.
    fn queue(&self, req: &NvdpcecRequest, tx: Option<&AtomicBool>) -> Result {
        self.access().queue_request(req, tx).map_err(|e| Error::from_errno(e.to_errno()))
    }

    /// One request of the CEC framework ([`Link::Userspace`]): remember it for a replay and
    /// queue it for the helper. The dispatch in [`crate::registry`] decides which errors the
    /// framework sees (disabling without a helper is fine).
    pub(crate) fn request(&self, req: Request<'_>) -> Result {
        match req {
            Request::Enable(on) => {
                self.enabled.store(on, Ordering::Release);
                self.queue(&ctl::request(NVDPCEC_REQ_ENABLE, self.id, u32::from(on)), None)
            }
            Request::MonitorAll(on) => {
                self.monitor_all.store(on, Ordering::Release);
                self.queue(&ctl::request(NVDPCEC_REQ_MONITOR_ALL, self.id, u32::from(on)), None)
            }
            Request::LogAddrMask(mask) => {
                self.log_addr_mask.store(mask, Ordering::Release);
                self.queue(&ctl::request(NVDPCEC_REQ_LOG_ADDR_MASK, self.id, u32::from(mask)), None)
            }
            Request::Transmit { attempts, msg } => match ctl::transmit(self.id, attempts, msg) {
                Some(req) => self.queue(&req, Some(&self.tx_pending)),
                None => Err(EINVAL),
            },
        }
    }

    /// The adapter was unregistered: tell the helper to forget the id (`idle`: its display is
    /// still there, leave the hardware idle). Nothing to do without a helper.
    pub(crate) fn release(&self, idle: bool) {
        let _ = self.queue(&ctl::release(self.id, idle), None);
    }
}

// ------------------------------------------------------------------ control device (shim.h)

#[no_mangle]
extern "C" fn nvdpcec_rs_ctl_open() -> c_int {
    let Some(a) = access() else {
        return ENODEV.to_errno();
    };
    let mut st = a.state.lock();
    if st.open {
        return EBUSY.to_errno();
    }
    st.open = true;
    st.hello = false;
    a.queue.lock().open();
    a.queued.store(0, Ordering::Release);
    0
}

#[no_mangle]
extern "C" fn nvdpcec_rs_ctl_release() {
    let Some(a) = access() else {
        return;
    };
    let mut st = a.state.lock();
    a.queue.lock().close();
    a.queued.store(0, Ordering::Release);
    for adapter in st.registry.adapters() {
        if userspace_link(adapter).is_some_and(|l| l.tx_pending.swap(false, Ordering::AcqRel)) {
            adapter.cec().tx_done(NVDPCEC_TX_ERROR);
        }
    }
    st.registry.orphan_all();
    st.open = false;
    drop(st);
    if !a.stopping.load(Ordering::Acquire) {
        a.wq.modify(&a.orphan_work, u64::from(NVDPCEC_ORPHAN_GRACE_MS));
    }
}

#[no_mangle]
extern "C" fn nvdpcec_rs_ctl_pop(out: *mut NvdpcecRequest, max: u32) -> u32 {
    let Some(a) = access() else {
        return 0;
    };
    // SAFETY: the shim passes a buffer of `max` records.
    let out = unsafe { core::slice::from_raw_parts_mut(out, max as usize) };
    let mut q = a.queue.lock();
    let n = q.pop(out);
    a.queued.store(q.len() as u32, Ordering::Release);
    n as u32
}

#[no_mangle]
extern "C" fn nvdpcec_rs_ctl_readable() -> bool {
    access().is_some_and(|a| a.queued.load(Ordering::Acquire) != 0)
}

#[no_mangle]
extern "C" fn nvdpcec_rs_ctl_event(ev: *const NvdpcecEvent) -> c_int {
    let Some(a) = access() else {
        return ENODEV.to_errno();
    };
    // SAFETY: the shim passes a kernel copy of one record.
    let ev = unsafe { &*ev };
    let mut st = a.state.lock();
    if !st.hello {
        return EPROTO;
    }
    // Unknown ids (removed meanwhile, or 0) are ignored by the registry.
    let Some(id) = AdapterId::new(ev.id) else {
        return 0;
    };
    match ctl::event(ev) {
        Event::Rx(msg) => st.registry.received(id, msg),
        Event::TxDone(status) => {
            let pending = st
                .registry
                .adapter(id)
                .and_then(userspace_link)
                .is_some_and(|l| l.tx_pending.swap(false, Ordering::AcqRel));
            if pending {
                st.registry.tx_done(id, status);
            }
        }
        Event::Ignored => {}
    }
    0
}

#[no_mangle]
extern "C" fn nvdpcec_rs_ctl_ioctl(cmd: u32, arg: *mut c_void) -> c_long {
    let Some(a) = access() else {
        return ENODEV.to_errno() as c_long;
    };
    let mut st = a.state.lock();
    if cmd != NVDPCEC_IOC_HELLO && !st.hello {
        return EPROTO as c_long;
    }
    // For the commands below the shim passes a zero-initialised kernel copy of `_IOC_SIZE(cmd)`
    // bytes (encoded in `cmd`: the size of the command's struct), aligned for every uapi struct,
    // and copies it back to userspace on success.
    let ret = match cmd {
        NVDPCEC_IOC_HELLO => {
            // SAFETY: a `struct nvdpcec_hello` (see above).
            let hello = unsafe { &*arg.cast::<NvdpcecHello>() };
            if hello.version == NVDPCEC_UAPI_VERSION {
                st.hello = true;
                0
            } else {
                EPROTONOSUPPORT
            }
        }
        NVDPCEC_IOC_DISPLAY => {
            // SAFETY: a `struct nvdpcec_display` (see above).
            let rec = unsafe { &mut *arg.cast::<NvdpcecDisplay>() };
            a.display(&mut st, rec)
        }
        NVDPCEC_IOC_SCAN_DONE => {
            // SAFETY: a `struct nvdpcec_scan_done` (see above).
            let rec = unsafe { &mut *arg.cast::<NvdpcecScanDone>() };
            if ctl::scan_done(rec) {
                let now = a.now_ms();
                rec.rescan_ms = rescan_ms(now, st.registry.scan_done(now));
                0
            } else {
                EINVAL.to_errno()
            }
        }
        _ => ENOTTY.to_errno(),
    };
    ret as c_long
}
