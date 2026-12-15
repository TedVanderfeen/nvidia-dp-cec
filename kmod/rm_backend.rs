// SPDX-License-Identifier: GPL-2.0 OR MIT

//! In-kernel RM backend: the module does the DP AUX I/O itself through [`crate::rm`], with the
//! helper's behaviour (`src/service.c`, `src/discover.c`) and `drm_dp_cec.c`'s CEC callbacks.
//!
//! # Discovery
//!
//! At start, on RM hotplug notifications and every [`pump::RESCAN_MS`] the pump work scans.
//! First it sets up the GPUs RM newly attached ([`Session::attach`], [`crate::shared::attach`]): at
//! boot the module can load before nvidia-drm has opened the GPU, and then it waits, logging
//! once that it waits and once when a GPU appears. Then the connected DP displays of every GPU
//! are listed and probed ([`tunnel::probe`]), each only when [`crate::shared::scan`] says so:
//! when it is new, after a hotplug notification or a connect mask change, or when RM's cached
//! EDID changed; known displays, CEC-capable or not, get no AUX traffic from the scan. A
//! CEC-capable one gets an adapter, keyed
//! by (GPU, display id) like the helper's key. Its DRM connector is looked up from the RM EDID;
//! when the adapter is registered relative to it is [`discover::Slot::seen`]'s decision (wait for
//! the connector up to [`discover::CONNECTOR_WAIT_MS`], rescanning every
//! [`discover::CONNECTOR_RESCAN_MS`]; register again once a late connector shows up). The
//! physical address comes from the RM EDID and is invalid while the display is gone or has no
//! EDID. An adapter whose display stays missing (disconnected, no longer CEC-capable, unreadable)
//! for [`discover::UNREGISTER_DELAY_MS`] is unregistered; one whose CEC capabilities change is
//! registered again (`drm_dp_cec_attach()`).
//!
//! # Event flow
//!
//! RM's DP IRQ and hotplug callbacks ([`RmBackend::on_dp_irq`], [`RmBackend::on_hotplug`])
//! record the event in atomics and pull the
//! pump work forward: at once for hotplug, [`pump::IRQ_COALESCE_MS`] later for a DP IRQ, so that
//! its duplicate (F16) lands in the same run. The pump work ([`RmBackend::pump`]) runs
//! [`Pump::begin`], then scans, polls the enabled adapters [`Pump::polls`] picks (an IRQ polls
//! only the adapter whose display it names; [`tunnel::service`]: received messages and
//! transmit results go to the CEC framework, and at the state check adapters that lost their
//! state are re-armed), fails expired or aborted transmits, reports the poll to
//! [`Pump::polled`] (IRQ filter off, or fallback to polling) and schedules itself at
//! [`Pump::next_wake`]. CEC callbacks that change the pump's activity (enable, transmit) run it
//! at once; a run before any deadline polls nothing. Scheduling goes through [`NextRun`], so
//! that no request pushes back a run that is due earlier.
//!
//! # Locking
//!
//! Lock order: `State` (pump work only) → [`Adapter::io`] → the GPU's RM stack mutex (inside
//! [`crate::rm`]). The CEC framework calls the `nvdpcec_rs_adap_*` callbacks with its adapter
//! lock held; they take only `io` (then the RM stack). Hence:
//! - [`Cec`] methods (which take the framework's adapter lock) and dropping a [`Cec`] are called
//!   with at most `State` held, never `io`;
//! - the CEC callbacks never take `State`;
//! - the RM event callbacks ([`RmBackend::on_dp_irq`], [`RmBackend::on_hotplug`]) run in RM's
//!   event dispatch with RM's GPU lock held, possibly on a thread
//!   inside one of our own RM calls: it takes no lock at all, only atomics,
//!   `mod_delayed_work()` and a dynamic-debug message.
//!
//! # Teardown
//!
//! [`RmBackend::stop`]: stop and cancel the pump work, unregister every adapter and idle it,
//! drop the [`Session`] (frees the RM client, after which no callback runs), cancel once more.

use core::cell::UnsafeCell;
use core::fmt;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, Ordering};
use kernel::new_mutex;
use kernel::prelude::*;
use kernel::sync::{Arc, Mutex};
use kernel::time::{delay::fsleep, Delta, Instant, Monotonic};
use kernel::workqueue::{impl_has_delayed_work, new_delayed_work, DelayedWork, WorkItem};

use crate::logic::discover::{self, name_str, Action, Connector, Registration, Slot};
use crate::registry::{self, KAdapter, Link, ShimAdapter};
use crate::rm::{KernelRm, OpenError};
use crate::shared::attach::{GpuWatch, Note, MAX_GPUS};
use crate::shared::engine::Request;
use crate::shared::host::{Clock, Host, Level, PhysAddr};
use crate::shared::rm::abi::Nv0073CtrlSpecificGetEdidV2Params;
use crate::shared::rm::gpu::Gpu;
use crate::shared::rm::session::Session;
use crate::shared::pump::{
    self, Activity, AdapterClock, AdapterIrq, IrqLog, NextRun, Pump, Verdict,
};
use crate::shared::scan::{self, GpuDisplays};
use crate::shared::tunnel::{self, BlockOff, BlockReads, Control, Probe};
use crate::shared::uapi::{
    NVDPCEC_CAP_MULTIPLE_LA, NVDPCEC_CAP_SNOOPING, NVDPCEC_PHYS_ADDR_INVALID, NVDPCEC_TX_ERROR,
};
use crate::shared::{aux::AuxError, edid};
use crate::shim::{self, CecDesc};
use crate::wq::{Borrowed, Queue};

fn aux_err(e: AuxError) -> Error {
    Error::from_errno(e.to_errno())
}

/// The backend: RM session, adapters and the pump work.
#[pin_data]
pub(crate) struct RmBackend {
    #[pin]
    work: DelayedWork<RmBackend>,
    #[pin]
    state: Mutex<State>,
    /// Written only while no reader can exist: in [`RmBackend::start`] before `ready`, and in
    /// [`RmBackend::stop`] after `stopping` is set, the work cancelled and every adapter
    /// unregistered. Read by the pump work (after checking both flags) and by the CEC callbacks
    /// of registered adapters.
    session: UnsafeCell<Option<KBox<Session<KernelRm>>>>,
    wq: Queue,
    t0: Instant<Monotonic>,
    /// When the pump work is scheduled to run ([`RmBackend::run_by`]).
    next_run: NextRun,
    /// Displays the DP IRQ callbacks named since the pump last polled.
    irqs: IrqLog,
    hotplug: AtomicBool,
    ready: AtomicBool,
    stopping: AtomicBool,
}

// SAFETY: `session` is only written when no other thread can access it (see the field); every
// other field is `Sync`.
unsafe impl Sync for RmBackend {}
// SAFETY: as above; `Session<KernelRm>` is `Send`.
unsafe impl Send for RmBackend {}

impl_has_delayed_work! {
    impl HasDelayedWork<Self> for RmBackend { self.work }
}

impl WorkItem for RmBackend {
    type Pointer = Borrowed<Self>;

    fn run(this: Borrowed<Self>) {
        this.pump();
    }
}

/// The kernel's [`Clock`]: milliseconds since the backend started, `fsleep`.
impl Clock for RmBackend {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.t0.elapsed().as_millis()).unwrap_or(0)
    }

    fn sleep_us(&self, us: u32) {
        fsleep(Delta::from_micros(i64::from(us)));
    }
}

/// The kernel's [`Host`]: `pr_*!` (debug messages through dynamic debug, never formatted for
/// the shared code's `log_enabled` check).
impl Host for RmBackend {
    fn log(&self, level: Level, msg: fmt::Arguments<'_>) {
        match level {
            Level::Err => pr_err!("{}\n", msg),
            Level::Warn => pr_warn!("{}\n", msg),
            Level::Info => pr_info!("{}\n", msg),
            Level::Debug => pr_debug!("{}\n", msg),
        }
    }

    fn log_enabled(&self, level: Level) -> bool {
        level != Level::Debug
    }
}

/// Pump state and adapters; owned by the pump work.
struct State {
    pump: Pump,
    /// GPUs tried so far ([`Session::attach`]); the state lock serialises the attaches.
    watch: GpuWatch,
    entries: KVec<Entry>,
    /// What the scan knows per GPU index ([`crate::shared::scan`]); one per [`Session::gpus`].
    gpus: KVec<GpuDisplays>,
    /// The scan's `GET_EDID_V2` buffer (about 2 KiB, off the stack).
    edid: KBox<Nv0073CtrlSpecificGetEdidV2Params>,
}

/// A zeroed `GET_EDID_V2` buffer, built in place.
fn edid_buf() -> Result<KBox<Nv0073CtrlSpecificGetEdidV2Params>> {
    let mut b = KBox::<Nv0073CtrlSpecificGetEdidV2Params>::new_uninit(GFP_KERNEL)?;
    // SAFETY: `b` owns room for one value; zeroing it in place keeps 2 KiB off the stack.
    unsafe { core::ptr::write_bytes(b.as_mut_ptr(), 0, 1) };
    // SAFETY: all-zero bytes are a valid value of an `RmParams` struct (integers only).
    Ok(unsafe { b.assume_init() })
}

/// A CEC-capable display, registered or waiting to be.
struct Entry {
    gpu: usize,
    display_id: u32,
    /// The display's last probe.
    probe: Probe,
    /// `NVDPCEC_CAP_*` of the registered adapter.
    caps: u32,
    irq: AdapterIrq,
    reg: Option<Registered>,
    /// Physical address last given to the framework.
    pa: u16,
    slot: Slot,
    seen: bool,
    /// Last registration error logged, so that a retry every scan logs it once.
    last_err: Option<Error>,
}

impl Entry {
    fn registration(&self) -> Registration {
        match &self.reg {
            None => Registration::Pending,
            Some(r) if r.connector => Registration::WithConnector,
            Some(_) => Registration::WithoutConnector,
        }
    }
}

struct Registered {
    /// Its callback data is a [`Link::Kernel`] (step 4b: the registry's `ShimAdapter`).
    adapter: ShimAdapter,
    /// Registered with DRM connector info.
    connector: bool,
}

impl Registered {
    /// The adapter's [`Link::Kernel`] payload; this backend registers no other.
    fn rm(&self) -> Option<&Adapter> {
        match self.adapter.link() {
            Link::Kernel(a) => Some(a),
            Link::Userspace(_) => None,
        }
    }
}

/// What a registered adapter's CEC callbacks drive ([`Link::Kernel`]; step 4b: `KernelLink`).
#[pin_data]
pub(crate) struct Adapter {
    backend: NonNull<RmBackend>,
    gpu: usize,
    display_id: u32,
    #[pin]
    io: Mutex<Io>,
}

// SAFETY: `backend` outlives every adapter (they are unregistered in `RmBackend::stop` before the
// backend is freed) and is only used through `&RmBackend`, which is `Sync`.
unsafe impl Send for Adapter {}
// SAFETY: as above; `io` is a mutex.
unsafe impl Sync for Adapter {}

/// Tunneling state the framework asked for, and its timing (`src/service.c` `struct adapter`).
struct Io {
    ctl: Control,
    clock: AdapterClock,
    block: BlockReads,
    /// Tunneling was disabled with a transmit pending: report it as failed (from the pump work,
    /// since a callback must not report synchronously).
    tx_abort: bool,
    poll_errors: u32,
}

/// What one adapter's turn in the pump produced, delivered after `io` is released.
struct Serviced {
    rx: Option<tunnel::Event>,
    tx: Option<u32>,
    found: bool,
}

impl RmBackend {
    /// RM's `NV2080_NOTIFIERS_DP_IRQ` callback (`crate::rm`, atomic context: atomics and
    /// `mod_delayed_work()` only). `gpu` indexes [`Session::gpus`]; `display_id` is the RM
    /// display id from the event data, or 0 if RM sent none: a hint ([`IrqLog`]).
    pub(crate) fn on_dp_irq(&self, gpu: usize, display_id: u32) {
        shim::debug_dp_irq(gpu, display_id);
        self.run_by(self.irqs.record(gpu, display_id, self.now_ms()));
    }

    /// RM's `NV2080_NOTIFIERS_HOTPLUG` callback (atomic context, as [`RmBackend::on_dp_irq`]):
    /// rescan at once.
    pub(crate) fn on_hotplug(&self, _gpu: usize) {
        self.hotplug.store(true, Ordering::SeqCst);
        self.kick();
    }

    /// Opens RM and starts the pump, whose first run sets up the GPUs. The caller explains an
    /// error (see [`OpenError`]).
    pub(crate) fn start() -> Result<Arc<Self>, OpenError> {
        let wq = Queue::new().map_err(OpenError::Rm)?;
        let edid = edid_buf().map_err(OpenError::Rm)?;
        let gpus = KVec::with_capacity(MAX_GPUS, GFP_KERNEL).map_err(|e| OpenError::Rm(e.into()))?;
        let this = Arc::pin_init(
            pin_init!(RmBackend {
                work <- new_delayed_work!("nvidia_dp_cec_pump"),
                // Events armed until a GPU without DP IRQ events shows up (`attach_gpus`).
                state <- new_mutex!(State {
                    pump: Pump::new(true),
                    watch: GpuWatch::new(),
                    entries: KVec::new(),
                    gpus,
                    edid,
                }),
                session: UnsafeCell::new(None),
                wq,
                t0: Instant::now(),
                next_run: NextRun::new(),
                irqs: IrqLog::new(),
                hotplug: AtomicBool::new(false),
                ready: AtomicBool::new(false),
                stopping: AtomicBool::new(false),
            }),
            GFP_KERNEL,
        )
        .map_err(OpenError::Rm)?;

        // Allocated before the RM client, so that no failure leaves a client without a session
        // to free it.
        let mut slot = KBox::<Session<KernelRm>>::new_uninit(GFP_KERNEL)
            .map_err(|e| OpenError::Rm(e.into()))?;
        // No event callback can arrive before the session exists: GPUs (and so event objects)
        // are set up only by the pump work, which waits for `ready`.
        let rm = KernelRm::open(NonNull::from(&*this))?;
        // SAFETY: `slot` is a fresh allocation for one `Session<KernelRm>`.
        unsafe { Session::init_at(slot.as_mut_ptr(), rm) };
        // SAFETY: `init_at` initialised it.
        let session = unsafe { slot.assume_init() };
        pr_info!(
            "using the in-kernel RM backend (NVIDIA driver {})\n",
            session.rm().driver_version()
        );
        // SAFETY: not ready yet: the pump work returns before reading `session`, and no adapter
        // (so no CEC callback) exists.
        unsafe { *this.session.get() = Some(session) };
        this.ready.store(true, Ordering::Release);
        this.kick();
        Ok(this)
    }

    /// Stops the pump, unregisters every adapter and closes RM.
    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.wq.cancel(&self.work);
        let entries = core::mem::replace(&mut self.state.lock().entries, KVec::new());
        for e in entries {
            if let Some(reg) = e.reg {
                reg.adapter.unregister(true);
            }
        }
        self.ready.store(false, Ordering::SeqCst);
        // SAFETY: `stopping` is set and the work cancelled (a run queued since returns early), and
        // no adapter is registered, so nothing else reads `session`.
        let session = unsafe { (*self.session.get()).take() };
        // Frees the RM client: no event callback runs after this.
        drop(session);
        self.wq.cancel(&self.work);
    }

    /// The RM session, while ready (see the `session` field).
    fn session(&self) -> Option<&Session<KernelRm>> {
        // SAFETY: callers are the pump work after its flag checks, CEC callbacks of registered
        // adapters and `stop` before it takes `session`; no write happens concurrently (see the
        // field).
        unsafe { (*self.session.get()).as_deref() }
    }

    /// Runs the pump work now. Lock-free: safe from RM's callbacks and the CEC callbacks.
    fn kick(&self) {
        self.run_by(self.now_ms());
    }

    /// Runs the pump work at `at` (absolute ms) at the latest, keeping a run scheduled earlier
    /// ([`NextRun`]). Lock-free, as [`RmBackend::kick`].
    fn run_by(&self, at: u64) {
        if self.stopping.load(Ordering::Acquire) || !self.next_run.pull(at) {
            return;
        }
        let mut at = at;
        loop {
            self.wq.modify(&self.work, at.saturating_sub(self.now_ms()));
            match self.next_run.rearmed(at) {
                Some(earlier) => at = earlier,
                None => break,
            }
        }
    }

    /// The pump work (module documentation, "Event flow").
    fn pump(&self) {
        // Before reading any input: a request from now on schedules another run.
        self.next_run.running();
        if self.stopping.load(Ordering::Acquire) || !self.ready.load(Ordering::Acquire) {
            return;
        }
        let Some(s) = self.session() else {
            return;
        };
        let mut guard = self.state.lock();
        let st = &mut *guard;
        let now = self.now_ms();
        if self.hotplug.swap(false, Ordering::SeqCst) {
            st.pump.request_scan();
            for g in st.gpus.iter_mut() {
                g.forget();
            }
        }
        let act = activity(&st.entries);
        let due = st.pump.begin(now, act, self.irqs.pending());
        if due.scan {
            self.scan(s, st, now);
        }

        // Only a run that polls consumes the IRQs: until then they stay pending.
        let irqs = due.poll.then(|| self.irqs.take());
        let (mut found, mut misrouted) = (false, false);
        let State { pump, entries, .. } = st;
        for e in entries.iter_mut() {
            let Some((reg, a)) = e.reg.as_ref().and_then(|r| Some((r, r.rm()?))) else {
                continue;
            };
            let signalled = irqs.is_some_and(|i| i.names(e.gpu, e.display_id));
            let poll = pump.polls(due, signalled, &mut e.irq);
            let out = a.service(s, name_str(reg.adapter.name()), now, poll, due.check);
            if poll {
                misrouted |= pump.adapter_polled(signalled, out.found, &mut e.irq);
            }
            found |= out.found;
            // `io` is released: the framework's adapter lock may be taken now.
            if let Some(msg) = out.rx.as_ref().and_then(|ev| ev.rx()) {
                reg.adapter.cec().received(msg);
            }
            if let Some(status) = out.tx {
                reg.adapter.cec().tx_done(status);
            }
        }
        if due.poll {
            match pump.polled(found, misrouted, self.irqs.pending()) {
                Verdict::Fine => {}
                Verdict::FilterOff => pr_warn!(
                    "an adapter had CEC events that DisplayPort IRQs for other displays may have \
                     announced; every IRQ polls every adapter from now on\n"
                ),
                Verdict::Polling => pr_warn!(
                    "DisplayPort IRQ events are not arriving; polling every {} ms\n",
                    pump::POLL_MS
                ),
            }
        }
        let wake = pump.next_wake(now, activity(entries));
        drop(guard);
        // The delay counts from this run's start, so that a slow run (AUX retries) still leaves
        // a gap before the next one (review M2).
        self.run_by(self.now_ms() + (wake - now));
    }

    /// Sets up the GPUs RM newly attached and logs them (module documentation, "Discovery").
    fn attach_gpus(&self, s: &Session<KernelRm>, st: &mut State) {
        let att = s.attach(&mut st.watch, self);
        while st.gpus.len() < s.gpus().len() {
            // Never allocates: the capacity is `MAX_GPUS`.
            if st.gpus.push(GpuDisplays::new(), GFP_KERNEL).is_err() {
                break;
            }
        }
        for gpu in &s.gpus()[att.added] {
            let (irq, hotplug) = gpu.events_armed();
            if !irq {
                st.pump.events_unavailable();
            }
            pr_info!(
                "GPU {} (RM id {:#x}): DP IRQ events {}, hotplug events {}\n",
                format_args!("{}", gpu.pci()),
                gpu.gpu_id(),
                if irq { "armed" } else { "unavailable" },
                if hotplug { "armed" } else { "unavailable" }
            );
        }
        let mode = if st.pump.irq_mode() {
            "waking on DisplayPort IRQ events"
        } else {
            "polling every 20 ms while tunneling is enabled"
        };
        match att.note {
            Some(Note::Ready) => pr_info!("{} GPU(s) with a display; {}\n", s.gpus().len(), mode),
            Some(Note::Appeared) => pr_info!(
                "a GPU with a display was attached; {} GPU(s), {}\n",
                s.gpus().len(),
                mode
            ),
            Some(Note::Waiting) => pr_info!(
                "no GPU with a display is attached yet (nvidia-drm not loaded or still probing); \
                 checking again every {} s\n",
                pump::RESCAN_MS / 1000
            ),
            Some(Note::CheckFailed) | None => {}
        }
    }

    /// Rescan (module documentation, "Discovery").
    fn scan(&self, s: &Session<KernelRm>, st: &mut State, now: u64) {
        self.attach_gpus(s, st);
        for e in st.entries.iter_mut() {
            e.seen = false;
        }
        let mut connector_wait = false;
        let State { pump, entries, gpus, edid: edid_buf, .. } = st;
        for (gi, gpu) in s.gpus().iter().enumerate() {
            if !gpu.owns_display() {
                continue;
            }
            let Some(known) = gpus.get_mut(gi) else {
                continue;
            };
            let Ok(dp) = gpu.connected_dp_displays(known, self) else {
                continue;
            };
            for bit in 0..scan::DISPLAY_BITS {
                let display_id = 1u32 << bit;
                if dp & display_id == 0 {
                    continue;
                }
                // RM's cache: no AUX, no DDC traffic.
                let edid = gpu.edid(display_id, edid_buf);
                let hash = scan::edid_hash(edid);
                let pos = entries
                    .iter()
                    .position(|e| e.gpu == gi && e.display_id == display_id);
                let probe = if known.needs_probe(display_id, hash) {
                    let Ok(p) = tunnel::probe(&mut gpu.aux(display_id, self), false) else {
                        known.unprobed(display_id);
                        continue;
                    };
                    known.probed(display_id, hash);
                    if let Some(i) = pos {
                        entries[i].probe = p;
                    }
                    p
                } else if let Some(i) = pos {
                    entries[i].probe
                } else {
                    // A known display without CEC tunneling.
                    continue;
                };
                if !probe.cec_capable() {
                    continue;
                }
                let pa = discover::phys_addr(edid);
                let caps = probe.uapi_caps();

                let i = match pos {
                    Some(i) => i,
                    None => {
                        let e = Entry {
                            gpu: gi,
                            display_id,
                            probe,
                            caps,
                            irq: AdapterIrq::default(),
                            reg: None,
                            pa: NVDPCEC_PHYS_ADDR_INVALID,
                            slot: Slot::default(),
                            seen: false,
                            last_err: None,
                        };
                        if entries.push(e, GFP_KERNEL).is_err() {
                            // Probe it again, so that the next scan retries.
                            known.unprobed(display_id);
                            continue;
                        }
                        entries.len() - 1
                    }
                };
                let e = &mut entries[i];
                e.seen = true;
                if e.caps != caps {
                    if let Some(reg) = e.reg.take() {
                        pr_info!(
                            "{}: CEC capabilities changed, registering again\n",
                            name_str(reg.adapter.name())
                        );
                        reg.adapter.unregister(true);
                    }
                    e.caps = caps;
                }
                let pci = gpu.pci();
                let reg = e.registration();
                // Set by the lookup, which `seen` runs for every action that registers.
                let mut found = Err(ENOENT);
                let action = e.slot.seen(now, reg, || {
                    found = shim::drm_find_connector(pci, edid);
                    match &found {
                        Ok(c) => Ok(*c),
                        Err(err) => Err(registry::lookup(*err)),
                    }
                });
                match action {
                    Action::Keep => {}
                    Action::WaitDevice | Action::WaitConnector => {
                        connector_wait |= action == Action::WaitConnector;
                        if let Err(err) = found {
                            if e.last_err != Some(err) {
                                if err == ENODEV {
                                    pr_info!(
                                        "GPU {} display {:#x}: no DRM device yet; registering at a later scan\n",
                                        format_args!("{}", pci),
                                        e.display_id
                                    );
                                } else {
                                    pr_info!(
                                        "GPU {} display {:#x}: no DRM connector has its EDID yet; waiting up to {} s for it\n",
                                        format_args!("{}", pci),
                                        e.display_id,
                                        discover::CONNECTOR_WAIT_MS / 1000
                                    );
                                }
                                e.last_err = Some(err);
                            }
                        }
                    }
                    Action::Register | Action::Reregister => {
                        if let Some(reg) = e.reg.take() {
                            pr_info!(
                                "{}: DRM connector found, registering again with connector info\n",
                                name_str(reg.adapter.name())
                            );
                            reg.adapter.unregister(true);
                        }
                        e.reg = self.register(gpu, e, found);
                        e.pa = NVDPCEC_PHYS_ADDR_INVALID;
                    }
                }
                if let Some(reg) = &e.reg {
                    if e.pa != pa {
                        reg.adapter.cec().set_phys_addr(pa);
                        e.pa = pa;
                        log_phys_addr(reg.adapter.name(), pa, edid);
                    }
                }
            }
        }

        let mut i = 0;
        while i < entries.len() {
            let e = &mut entries[i];
            if e.seen {
                i += 1;
                continue;
            }
            if let Some(reg) = &e.reg {
                if e.pa != NVDPCEC_PHYS_ADDR_INVALID {
                    reg.adapter.cec().set_phys_addr(NVDPCEC_PHYS_ADDR_INVALID);
                    e.pa = NVDPCEC_PHYS_ADDR_INVALID;
                    log_phys_addr(reg.adapter.name(), NVDPCEC_PHYS_ADDR_INVALID, &[]);
                }
            }
            let reg = e.registration();
            if !e.slot.missing(now, reg) {
                i += 1;
                continue;
            }
            if let Ok(e) = entries.remove(i) {
                if let Some(reg) = e.reg {
                    pr_info!(
                        "{}: display gone, unregistering the adapter\n",
                        name_str(reg.adapter.name())
                    );
                    reg.adapter.unregister(false);
                }
            }
        }
        if connector_wait {
            pump.scan_by(now + discover::CONNECTOR_RESCAN_MS);
        }
    }

    /// Registers the adapter of `e` (on `gpu`) with the result of its DRM connector lookup
    /// (without connector info on an error); `None` to retry at the next scan.
    fn register(
        &self,
        gpu: &Gpu<KernelRm>,
        e: &mut Entry,
        found: Result<Connector>,
    ) -> Option<Registered> {
        let probe = e.probe;
        let pci = gpu.pci();
        let (conn, no_conn_why) = match found {
            Ok(c) => (Some(c), ""),
            Err(err) if err == EEXIST => (None, "several DRM connectors have its EDID"),
            Err(_) => (None, "no DRM connector has its EDID"),
        };
        let name = discover::adapter_name(conn.as_ref().map(|c| &c.name[..]), e.display_id);
        let link = Link::Kernel(Adapter::new(NonNull::from(self), e.gpu, e.display_id).ok()?);
        let adapter = KBox::new(KAdapter::new(link, name), GFP_KERNEL).ok()?;
        let desc = CecDesc {
            name: name.as_ptr().cast(),
            monitor_all: e.caps & NVDPCEC_CAP_SNOOPING != 0,
            multiple_la: e.caps & NVDPCEC_CAP_MULTIPLE_LA != 0,
            has_connector: conn.is_some(),
            drm_card_no: conn.as_ref().map_or(0, |c| c.card_no),
            drm_connector_id: conn.as_ref().map_or(0, |c| c.id),
            has_pci: true,
            pci_domain: pci.domain,
            pci_bus: pci.bus,
            pci_devfn: pci.devfn,
        };
        let adapter = match ShimAdapter::add(&desc, adapter) {
            Ok(adapter) => adapter,
            Err(err) => {
                if e.last_err != Some(err) {
                    pr_warn!(
                        "GPU {} display {:#x}: registering the CEC adapter failed ({:?})\n",
                        format_args!("{}", pci),
                        e.display_id,
                        err
                    );
                    e.last_err = Some(err);
                }
                return None;
            }
        };
        e.last_err = None;
        let id = &probe.ident;
        let rev = probe.caps[0];
        match &conn {
            Some(c) => pr_info!(
                "{}: GPU {} display {:#x}, DRM card{} connector {}\n",
                name_str(&name),
                format_args!("{}", pci),
                e.display_id,
                c.card_no,
                c.id
            ),
            None => pr_info!(
                "{}: GPU {} display {:#x}, {}; registered without connector info\n",
                name_str(&name),
                format_args!("{}", pci),
                e.display_id,
                no_conn_why
            ),
        }
        pr_info!(
            "{}: {} OUI {:02x}{:02x}{:02x} id \"{}\" hw {:#x} fw {:#x}.{:#x}, DPCD rev {:#x}, CEC caps {:#x}\n",
            name_str(&name),
            if probe.hdmi_branch() { "DP-HDMI branch" } else { "sink" },
            id[0],
            id[1],
            id[2],
            name_str(&id[3..9]),
            id[9],
            id[10],
            id[11],
            rev,
            probe.cec_cap
        );
        let connector = conn.is_some();
        Some(Registered { adapter, connector })
    }
}

fn log_phys_addr(name: &[u8], pa: u16, edid: &[u8]) {
    if pa == NVDPCEC_PHYS_ADDR_INVALID {
        pr_info!(
            "{}: display disconnected or no physical address\n",
            name_str(name)
        );
        return;
    }
    let mfr = edid::manufacturer(edid).unwrap_or(*b"???");
    pr_info!(
        "{}: physical address {} ({})\n",
        name_str(name),
        format_args!("{}", PhysAddr(pa)),
        core::str::from_utf8(&mfr).unwrap_or("???")
    );
}

/// [`Activity`] over all registered adapters.
fn activity(entries: &[Entry]) -> Activity {
    let mut act = Activity::default();
    for a in entries.iter().filter_map(|e| e.reg.as_ref()?.rm()) {
        let io = a.io.lock();
        if io.ctl.enabled {
            act.any_enabled = true;
            if let Some(t) = io.clock.tx_since() {
                act.tx_since = Some(act.tx_since.map_or(t, |a| a.min(t)));
            }
        }
    }
    act
}

impl Adapter {
    /// A new adapter of display `display_id` on GPU index `gpu`: tunneling off, nothing pending.
    /// `backend` outlives it.
    pub(crate) fn new(
        backend: NonNull<RmBackend>,
        gpu: usize,
        display_id: u32,
    ) -> Result<Pin<KBox<Self>>> {
        KBox::pin_init(
            pin_init!(Adapter {
                backend,
                gpu,
                display_id,
                io <- new_mutex!(Io {
                    ctl: Control::default(),
                    clock: AdapterClock::default(),
                    block: BlockReads::default(),
                    tx_abort: false,
                    poll_errors: 0,
                }),
            }),
            GFP_KERNEL,
        )
    }

    fn backend(&self) -> &RmBackend {
        // SAFETY: the backend outlives its adapters (see the `Send` impl).
        unsafe { self.backend.as_ref() }
    }

    fn gpu<'a>(&self, s: &'a Session<KernelRm>) -> Option<&'a Gpu<KernelRm>> {
        s.gpus().get(self.gpu)
    }

    /// One adapter's turn in the pump, with `io` held: abort, poll with the state check,
    /// expiry. `name` is the adapter's, for the log.
    fn service(
        &self,
        s: &Session<KernelRm>,
        name: &str,
        now: u64,
        poll: bool,
        check: bool,
    ) -> Serviced {
        let mut out = Serviced {
            rx: None,
            tx: None,
            found: false,
        };
        let Some(gpu) = self.gpu(s) else {
            return out;
        };
        let mut aux = gpu.aux(self.display_id, self.backend());
        let mut guard = self.io.lock();
        let io = &mut *guard;
        if core::mem::take(&mut io.tx_abort) {
            out.tx = Some(NVDPCEC_TX_ERROR);
        }
        if !io.ctl.enabled {
            return out;
        }
        if poll {
            let check = check && io.clock.check_due(now);
            match tunnel::service(&mut aux, &mut io.block, &io.ctl, check) {
                Ok(s) => {
                    match s.block_off {
                        Some(BlockOff::Refused) => pr_warn!(
                            "{}: the adapter refuses one-transaction reads of 0x3001..0x300f; \
                             using single-register reads\n",
                            name
                        ),
                        Some(BlockOff::Inconsistent) => pr_warn!(
                            "{}: one-transaction reads of 0x3001..0x300f disagree with \
                             single-register reads; using single-register reads\n",
                            name
                        ),
                        None => {}
                    }
                    if s.rearmed {
                        pr_info!(
                            "{}: adapter lost its CEC state, re-armed\n",
                            name
                        );
                        // The guard against stale readback applies to our own writes too.
                        io.clock.state_written(now);
                    }
                    let ev = s.ev;
                    if io.poll_errors != 0 {
                        pr_info!(
                            "{}: polling recovered after {} errors\n",
                            name,
                            io.poll_errors
                        );
                        io.poll_errors = 0;
                    }
                    if ev.rx_overflow {
                        pr_warn!(
                            "{}: received message dropped (overflow)\n",
                            name
                        );
                    }
                    if let Some(status) = ev.tx.status() {
                        if io.clock.tx_end() {
                            out.tx = Some(status);
                        }
                    }
                    out.found = ev.any();
                    out.rx = Some(ev);
                }
                Err(e) => {
                    if io.poll_errors == 0 {
                        pr_warn!(
                            "{}: poll failed ({:?})\n",
                            name,
                            aux_err(e)
                        );
                    }
                    io.poll_errors = io.poll_errors.saturating_add(1);
                }
            }
        }
        if io.clock.tx_expired(now) {
            io.clock.tx_end();
            pr_warn!(
                "{}: no transmit result from the adapter\n",
                name
            );
            out.tx = Some(NVDPCEC_TX_ERROR);
        }
        out
    }

    /// `adap_enable`: control register (and mask, F13) as `drm_dp_cec_adap_enable()`; errors only
    /// One request of the CEC framework ([`Link::Kernel`]); the dispatch in [`crate::registry`]
    /// decides which errors the framework sees. `ENODEV` once the session is gone.
    pub(crate) fn request(&self, req: Request<'_>) -> Result {
        match req {
            Request::Enable(on) => self.enable(on),
            Request::MonitorAll(on) => self.monitor_all(on),
            Request::LogAddrMask(mask) => self.log_addr(mask),
            Request::Transmit { attempts, msg } => self.transmit(attempts, msg),
        }
    }

    /// The adapter was unregistered: with `idle` (its display is still there) leave the
    /// hardware idle as `drm_dp_cec.c` does; the framework does not disable an unregistered
    /// adapter.
    pub(crate) fn release(&self, idle: bool) {
        let backend = self.backend();
        let io = self.io.lock();
        if idle && io.ctl.enabled {
            if let Some(gpu) = backend.session().and_then(|s| self.gpu(s)) {
                let _ = tunnel::idle(&mut gpu.aux(self.display_id, backend));
            }
        }
    }

    /// `adap_enable`: control register (and mask, F13) as `drm_dp_cec_adap_enable()`.
    fn enable(&self, enable: bool) -> Result {
        let backend = self.backend();
        let Some(gpu) = backend.session().and_then(|s| self.gpu(s)) else {
            return Err(ENODEV);
        };
        let mut io = self.io.lock();
        io.ctl.enabled = enable;
        io.clock.state_written(backend.now_ms());
        let res = tunnel::apply_control(&mut gpu.aux(self.display_id, backend), &io.ctl);
        if !enable && io.clock.tx_end() {
            io.tx_abort = true;
        }
        drop(io);
        backend.kick();
        res.map_err(aux_err)
    }

    /// `adap_monitor_all_enable`: snooping, applied while tunneling is enabled.
    fn monitor_all(&self, enable: bool) -> Result {
        let backend = self.backend();
        let Some(gpu) = backend.session().and_then(|s| self.gpu(s)) else {
            return Err(ENODEV);
        };
        let mut io = self.io.lock();
        io.ctl.snoop = enable;
        io.clock.state_written(backend.now_ms());
        if io.ctl.enabled {
            tunnel::apply_control(&mut gpu.aux(self.display_id, backend), &io.ctl).map_err(aux_err)
        } else {
            Ok(())
        }
    }

    /// `adap_log_addr`: the logical-address mask (broadcast bit always set, F11).
    fn log_addr(&self, mask: u16) -> Result {
        let backend = self.backend();
        let Some(gpu) = backend.session().and_then(|s| self.gpu(s)) else {
            return Err(ENODEV);
        };
        let mut io = self.io.lock();
        io.ctl.mask = mask;
        io.clock.state_written(backend.now_ms());
        tunnel::set_log_addr_mask(&mut gpu.aux(self.display_id, backend), mask).map_err(aux_err)
    }

    /// `adap_transmit`: start the transmit; its result arrives through the pump.
    fn transmit(&self, attempts: u8, msg: &[u8]) -> Result {
        let backend = self.backend();
        let Some(gpu) = backend.session().and_then(|s| self.gpu(s)) else {
            return Err(ENODEV);
        };
        let mut io = self.io.lock();
        // The framework transmits one message at a time: whatever was pending is over for it.
        io.clock.tx_end();
        io.tx_abort = false;
        tunnel::transmit(&mut gpu.aux(self.display_id, backend), msg, u32::from(attempts.max(1)))
            .map_err(aux_err)?;
        io.clock.tx_begin(backend.now_ms());
        drop(io);
        backend.kick();
        Ok(())
    }
}
