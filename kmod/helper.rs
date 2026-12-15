// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Helper backend: the control device `/dev/nvidia-dp-cec` (`include/uapi`, v1) for the
//! userspace helper in `src/`, which does the AUX I/O through the RM ioctls (closed driver, or
//! open drivers before 565). Port of the C module at commit 66794f5 (`kmod/nvidia-dp-cec.c`);
//! the protocol rules are in [`crate::logic::ctl`], the file operations in the shim.
//!
//! - One opener; requests wait in a [`RequestQueue`] of 64 that refuses them with `ENODEV`
//!   without a helper and `EBUSY` when full.
//! - Everything but HELLO fails with `EPROTO` until HELLO succeeds; event records for unknown
//!   adapter ids are ignored.
//! - A transmit is pending from its request until the helper's TX_DONE; pending transmits fail
//!   when the helper closes the device.
//! - When the helper closes the device its adapters are orphaned and removed after
//!   `NVDPCEC_ORPHAN_GRACE_MS` unless a restarted helper adds them again by key; re-adding
//!   replays the last enable, monitor-all and mask requests.
//!
//! # Locking
//!
//! `state` (mutex) → `queue` (spinlock). The CEC callbacks run under the framework's adapter
//! lock and take only `queue`, so [`Cec`] calls and drops are made with at most `state` held.
//! [`nvdpcec_rs_ctl_readable`] takes no lock (it runs as a wait condition).

use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU16, AtomicU32, Ordering};
use kernel::ffi::{c_int, c_long};
use kernel::prelude::*;
use kernel::sync::{Mutex, SpinLock};
use kernel::workqueue::{impl_has_delayed_work, new_delayed_work, DelayedWork, WorkItem};
use kernel::{new_mutex, new_spinlock};

use crate::logic::ctl::{self, Event, RequestQueue};
use crate::shared::uapi::*;
use crate::shim::{self, Cec, CecDesc, CtlDevice, EPROTO, EPROTONOSUPPORT};
use crate::wq::{Borrowed, Queue};

/// The running helper backend, for the `nvdpcec_rs_ctl_*` entry points and the CEC callbacks.
/// Set before the control device is registered, cleared after it is unregistered and every
/// adapter removed.
static HELPER: AtomicPtr<Helper> = AtomicPtr::new(ptr::null_mut());

#[pin_data]
pub(crate) struct Helper {
    #[pin]
    state: Mutex<HState>,
    #[pin]
    queue: SpinLock<RequestQueue>,
    /// `queue.len()`, for [`nvdpcec_rs_ctl_readable`].
    queued: AtomicU32,
    #[pin]
    orphan_work: DelayedWork<Helper>,
    wq: Queue,
    stopping: AtomicBool,
}

impl_has_delayed_work! {
    impl HasDelayedWork<Self> for Helper { self.orphan_work }
}

impl WorkItem for Helper {
    type Pointer = Borrowed<Self>;

    fn run(this: Borrowed<Self>) {
        if this.stopping.load(Ordering::Acquire) {
            return;
        }
        this.state.lock().entries.retain(|e| {
            if e.orphaned {
                pr_info!("adapter {}: helper did not come back, removing\n", e.id);
            }
            !e.orphaned
        });
    }
}

struct HState {
    entries: KVec<HEntry>,
    next_id: u32,
    open: bool,
    hello: bool,
}

struct HEntry {
    // Dropped first: the adapter is unregistered before its callback data is freed.
    cec: Cec,
    adapter: KBox<HAdapter>,
    id: u32,
    key: [u8; 64],
    /// The helper closed the device; removed unless re-added within the grace period.
    orphaned: bool,
}

/// The `priv` of a helper adapter's CEC callbacks: what the framework last asked for.
struct HAdapter {
    id: u32,
    /// Set together with queueing a transmit (under `queue`), cleared by its TX_DONE.
    tx_pending: AtomicBool,
    enabled: AtomicBool,
    monitor_all: AtomicBool,
    log_addr_mask: AtomicU16,
}

/// The running backend; see [`HELPER`].
fn helper<'a>() -> Option<&'a Helper> {
    // SAFETY: a non-null `HELPER` points to the pinned `Helper`, which stays allocated until
    // after `HELPER` is cleared in `Helper::stop`, after which no entry point runs.
    unsafe { HELPER.load(Ordering::Acquire).as_ref() }
}

impl Helper {
    /// Creates the state and registers the control device. Owns the device until [`Helper::stop`].
    pub(crate) fn start() -> Result<(Pin<KBox<Self>>, CtlDevice)> {
        let wq = Queue::new()?;
        let this = KBox::pin_init(
            pin_init!(Helper {
                state <- new_mutex!(HState { entries: KVec::new(), next_id: 0, open: false, hello: false }),
                queue <- new_spinlock!(RequestQueue::new()),
                queued: AtomicU32::new(0),
                orphan_work <- new_delayed_work!("nvidia_dp_cec_orphans"),
                wq,
                stopping: AtomicBool::new(false),
            }),
            GFP_KERNEL,
        )?;
        HELPER.store(ptr::from_ref::<Helper>(&this).cast_mut(), Ordering::Release);
        match CtlDevice::register() {
            Ok(dev) => {
                pr_info!(
                    "using the helper backend: /dev/{} waits for nvidia-dp-cec-helper (uapi v{})\n",
                    NVDPCEC_DEVICE_NAME,
                    NVDPCEC_UAPI_VERSION
                );
                Ok((this, dev))
            }
            Err(e) => {
                pr_err!("cannot register /dev/{} ({:?})\n", NVDPCEC_DEVICE_NAME, e);
                HELPER.store(ptr::null_mut(), Ordering::Release);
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
        let entries = core::mem::replace(&mut self.state.lock().entries, KVec::new());
        drop(entries);
        HELPER.store(ptr::null_mut(), Ordering::Release);
    }

    /// Queues a request for the helper and wakes it; `tx` is marked pending in the same critical
    /// section, so a concurrent close either sees it or refuses the request.
    fn queue_request(&self, req: &NvdpcecRequest, tx: Option<&AtomicBool>) -> c_int {
        let res = {
            let mut q = self.queue.lock();
            let res = q.push(req);
            if res.is_ok() {
                if let Some(tx) = tx {
                    tx.store(true, Ordering::Release);
                }
                self.queued.store(q.len() as u32, Ordering::Release);
            }
            res
        };
        match res {
            Ok(()) => {
                shim::ctl_wake();
                0
            }
            Err(e) => e.to_errno(),
        }
    }

    fn add(&self, st: &mut HState, add: &mut NvdpcecAdapterAdd) -> c_int {
        let Some(key) = ctl::add_key(add) else {
            return EINVAL.to_errno();
        };
        if let Some(e) = st.entries.iter_mut().find(|e| ctl::key_eq(&e.key, key)) {
            // A restarted helper reattaching: bring the adapter back to the state the framework
            // last asked for.
            e.orphaned = false;
            add.id = e.id;
            let a = &e.adapter;
            for req in ctl::replay(
                e.id,
                a.enabled.load(Ordering::Acquire),
                a.monitor_all.load(Ordering::Acquire),
                a.log_addr_mask.load(Ordering::Acquire),
            ) {
                self.queue_request(&req, None);
            }
            return 0;
        }

        let mut stored_key = [0u8; 64];
        stored_key[..key.len()].copy_from_slice(key);
        st.next_id = st.next_id.wrapping_add(1);
        let id = st.next_id;
        let name = ctl::add_name(add);
        let Ok(adapter) = KBox::new(
            HAdapter {
                id,
                tx_pending: AtomicBool::new(false),
                enabled: AtomicBool::new(false),
                monitor_all: AtomicBool::new(false),
                log_addr_mask: AtomicU16::new(0),
            },
            GFP_KERNEL,
        ) else {
            return ENOMEM.to_errno();
        };
        let desc = CecDesc {
            name: name.as_ptr().cast(),
            monitor_all: add.caps & NVDPCEC_CAP_SNOOPING != 0,
            multiple_la: add.caps & NVDPCEC_CAP_MULTIPLE_LA != 0,
            has_connector: add.flags & NVDPCEC_ADD_HAS_CONNECTOR != 0,
            drm_card_no: add.drm_card_no,
            drm_connector_id: add.drm_connector_id,
            has_pci: add.flags & NVDPCEC_ADD_HAS_PCI != 0,
            pci_domain: add.pci_domain,
            pci_bus: add.pci_bus,
            pci_devfn: add.pci_devfn,
        };
        let priv_ = ptr::from_ref::<HAdapter>(&adapter).cast::<c_void>();
        // SAFETY: the box lives in `HEntry` next to its `Cec`, which is dropped (unregistered)
        // first; the callbacks read `priv_` as an `HAdapter` (`adapter_from`).
        let cec = match unsafe { Cec::add(&desc, priv_) } {
            Ok(cec) => cec,
            Err(e) => return e.to_errno(),
        };
        let entry = HEntry {
            cec,
            adapter,
            id,
            key: stored_key,
            orphaned: false,
        };
        if st.entries.push(entry, GFP_KERNEL).is_err() {
            return ENOMEM.to_errno();
        }
        add.id = id;
        0
    }
}

// ------------------------------------------------------------------------- CEC callbacks

/// # Safety
///
/// `priv_` is the `priv` a helper adapter was registered with, still registered.
unsafe fn adapter_from<'a>(priv_: *mut c_void) -> &'a HAdapter {
    // SAFETY: the caller guarantees `priv_` points to a registered `HAdapter`.
    unsafe { &*priv_.cast::<HAdapter>() }
}

fn queue(req: &NvdpcecRequest, tx: Option<&AtomicBool>) -> c_int {
    helper().map_or(ENODEV.to_errno(), |h| h.queue_request(req, tx))
}

/// `nvdpcec_rs_adap_enable` for this backend; disabling without a helper is fine.
///
/// # Safety
///
/// See [`adapter_from`].
pub(crate) unsafe fn adap_enable(priv_: *mut c_void, enable: bool) -> c_int {
    // SAFETY: forwarded from the caller.
    let a = unsafe { adapter_from(priv_) };
    a.enabled.store(enable, Ordering::Release);
    let ret = queue(&ctl::request(NVDPCEC_REQ_ENABLE, a.id, u32::from(enable)), None);
    if enable {
        ret
    } else {
        0
    }
}

/// `nvdpcec_rs_adap_monitor_all` for this backend.
///
/// # Safety
///
/// See [`adapter_from`].
pub(crate) unsafe fn adap_monitor_all(priv_: *mut c_void, enable: bool) -> c_int {
    // SAFETY: forwarded from the caller.
    let a = unsafe { adapter_from(priv_) };
    a.monitor_all.store(enable, Ordering::Release);
    let ret = queue(&ctl::request(NVDPCEC_REQ_MONITOR_ALL, a.id, u32::from(enable)), None);
    if enable {
        ret
    } else {
        0
    }
}

/// `nvdpcec_rs_adap_log_addr` for this backend.
///
/// # Safety
///
/// See [`adapter_from`].
pub(crate) unsafe fn adap_log_addr(priv_: *mut c_void, mask: u16, addr_valid: bool) -> c_int {
    // SAFETY: forwarded from the caller.
    let a = unsafe { adapter_from(priv_) };
    a.log_addr_mask.store(mask, Ordering::Release);
    let ret = queue(&ctl::request(NVDPCEC_REQ_LOG_ADDR_MASK, a.id, u32::from(mask)), None);
    if addr_valid {
        ret
    } else {
        0
    }
}

/// `nvdpcec_rs_adap_transmit` for this backend.
///
/// # Safety
///
/// See [`adapter_from`].
pub(crate) unsafe fn adap_transmit(priv_: *mut c_void, attempts: u8, msg: &[u8]) -> c_int {
    // SAFETY: forwarded from the caller.
    let a = unsafe { adapter_from(priv_) };
    match ctl::transmit(a.id, attempts, msg) {
        Some(req) => queue(&req, Some(&a.tx_pending)),
        None => EINVAL.to_errno(),
    }
}

// ------------------------------------------------------------------ control device (shim.h)

#[no_mangle]
extern "C" fn nvdpcec_rs_ctl_open() -> c_int {
    let Some(h) = helper() else {
        return ENODEV.to_errno();
    };
    let mut st = h.state.lock();
    if st.open {
        return EBUSY.to_errno();
    }
    st.open = true;
    st.hello = false;
    h.queue.lock().open();
    h.queued.store(0, Ordering::Release);
    0
}

#[no_mangle]
extern "C" fn nvdpcec_rs_ctl_release() {
    let Some(h) = helper() else {
        return;
    };
    let mut st = h.state.lock();
    h.queue.lock().close();
    h.queued.store(0, Ordering::Release);
    for e in st.entries.iter_mut() {
        e.orphaned = true;
        if e.adapter.tx_pending.swap(false, Ordering::AcqRel) {
            e.cec.tx_done(NVDPCEC_TX_ERROR);
        }
    }
    st.open = false;
    let any = !st.entries.is_empty();
    drop(st);
    if any && !h.stopping.load(Ordering::Acquire) {
        h.wq.modify(&h.orphan_work, u64::from(NVDPCEC_ORPHAN_GRACE_MS));
    }
}

#[no_mangle]
extern "C" fn nvdpcec_rs_ctl_pop(out: *mut NvdpcecRequest, max: u32) -> u32 {
    let Some(h) = helper() else {
        return 0;
    };
    // SAFETY: the shim passes a buffer of `max` records.
    let out = unsafe { core::slice::from_raw_parts_mut(out, max as usize) };
    let mut q = h.queue.lock();
    let n = q.pop(out);
    h.queued.store(q.len() as u32, Ordering::Release);
    n as u32
}

#[no_mangle]
extern "C" fn nvdpcec_rs_ctl_readable() -> bool {
    helper().is_some_and(|h| h.queued.load(Ordering::Acquire) != 0)
}

#[no_mangle]
extern "C" fn nvdpcec_rs_ctl_event(ev: *const NvdpcecEvent) -> c_int {
    let Some(h) = helper() else {
        return ENODEV.to_errno();
    };
    // SAFETY: the shim passes a kernel copy of one record.
    let ev = unsafe { &*ev };
    let st = h.state.lock();
    if !st.hello {
        return EPROTO;
    }
    // Unknown ids: removed meanwhile.
    let Some(e) = st.entries.iter().find(|e| e.id == ev.id) else {
        return 0;
    };
    match ctl::event(ev) {
        Event::Rx(msg) => e.cec.received(msg),
        Event::TxDone(status) => {
            if e.adapter.tx_pending.swap(false, Ordering::AcqRel) {
                e.cec.tx_done(status);
            }
        }
        Event::Ignored => {}
    }
    0
}

#[no_mangle]
extern "C" fn nvdpcec_rs_ctl_ioctl(cmd: u32, arg: *mut c_void) -> c_long {
    let Some(h) = helper() else {
        return ENODEV.to_errno() as c_long;
    };
    let mut st = h.state.lock();
    if cmd != NVDPCEC_IOC_HELLO && !st.hello {
        return EPROTO as c_long;
    }
    // For the commands below the shim passes a zero-initialised kernel copy of `_IOC_SIZE(cmd)`
    // bytes (encoded in `cmd`: the size of the command's struct), aligned for every uapi struct.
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
        NVDPCEC_IOC_ADD_ADAPTER => {
            // SAFETY: a `struct nvdpcec_adapter_add`, copied back to userspace on success.
            let add = unsafe { &mut *arg.cast::<NvdpcecAdapterAdd>() };
            h.add(&mut st, add)
        }
        NVDPCEC_IOC_REMOVE_ADAPTER => {
            // SAFETY: a `struct nvdpcec_adapter_ref`.
            let r = unsafe { &*arg.cast::<NvdpcecAdapterRef>() };
            match st.entries.iter().position(|e| e.id == r.id) {
                Some(i) => {
                    drop(st.entries.remove(i));
                    0
                }
                None => ENOENT.to_errno(),
            }
        }
        NVDPCEC_IOC_SET_PHYS_ADDR => {
            // SAFETY: a `struct nvdpcec_phys_addr`.
            let pa = unsafe { &*arg.cast::<NvdpcecPhysAddr>() };
            match st.entries.iter().find(|e| e.id == pa.id) {
                Some(e) => {
                    e.cec.set_phys_addr(pa.phys_addr);
                    0
                }
                None => ENOENT.to_errno(),
            }
        }
        _ => ENOTTY.to_errno(),
    };
    ret as c_long
}
