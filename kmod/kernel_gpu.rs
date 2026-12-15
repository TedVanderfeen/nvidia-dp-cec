// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Kernel GPU access (`gpu_access=kernel`, Decision 6): the module does the DP AUX I/O itself
//! through nvidia.ko's in-kernel RM ([`crate::rm`]). This file is only the shell (design
//! `docs/reports/oo-design-76859d7.md` §5.2): the work item, the locks, the RM event callbacks
//! and the CEC callbacks' link. What a run does is the shared engine's
//! ([`crate::shared::engine`]); what gets registered as `/dev/cecN`, the module's registry
//! ([`crate::logic::registry`], through [`ShimRegistrar`]).
//!
//! - [`KernelGpuAccess`]: the RM session, the [`Signals`] from RM's event callbacks, and the
//!   pump work, which runs [`Engine::run`] under the state mutex.
//! - `KernelState`: the [`Engine`] and the [`DisplayRegistry`], in one box (about 20 KiB, built in
//!   place, never on a stack).
//! - `KernelPort`: the engine's [`CecPort`] for one run, a borrow of the registry.
//! - [`KernelLink`]: [`Link::Kernel`]'s payload. The CEC callbacks do their AUX synchronously,
//!   as `drm_dp_cec.c` does, through [`adapter_request`]; [`KernelLink::release`] runs
//!   [`adapter_release`].
//! - `KernelHost`: the kernel's [`Clock`] and [`Host`].
//!
//! # Event flow
//!
//! RM's DP IRQ and hotplug callbacks ([`KernelGpuAccess::on_dp_irq`],
//! [`KernelGpuAccess::on_hotplug`]) record the event in [`Signals`] and pull the pump work
//! forward: at once for hotplug, [`IRQ_COALESCE_MS`] later for a DP IRQ, so that its
//! duplicate (F16) lands in the same run. CEC callbacks that change the pump's activity (enable,
//! a started transmit) run it at once; a run before any deadline polls nothing. Scheduling goes
//! through [`NextRun`], so that no request pushes back a run that is due earlier. The run's
//! delay counts from its start (review M2).
//!
//! [`IRQ_COALESCE_MS`]: crate::shared::pump::IRQ_COALESCE_MS
//! [`NextRun`]: crate::shared::pump::NextRun
//!
//! # Locking
//!
//! Lock order: the state mutex (engine and registry; pump work and teardown only) →
//! [`KernelLink`]'s `io` → the GPU's RM stack mutex (inside [`crate::rm`]). The CEC framework
//! calls the `nvdpcec_rs_adap_*` callbacks with its adapter lock held; they take only `io`
//! (then the RM stack). Hence:
//! - `Cec` calls (which take the framework's adapter lock) and unregistering run with at most
//!   the state mutex held, never `io` (the engine drops the `io` guard before reporting);
//! - the CEC callbacks never take the state mutex;
//! - the RM event callbacks run in RM's event dispatch with RM's GPU lock held, possibly on a
//!   thread inside one of our own RM calls: they take no lock at all, only atomics,
//!   `mod_delayed_work()` and a dynamic-debug message.
//!
//! # Teardown
//!
//! [`KernelGpuAccess::stop`]: stop and cancel the pump work, unregister every adapter and idle
//! it ([`DisplayRegistry::clear`]), drop the [`Session`] (frees the RM client, after which no
//! callback runs), cancel once more.

use core::cell::UnsafeCell;
use core::fmt;
use core::ptr::{addr_of_mut, NonNull};
use core::sync::atomic::{AtomicBool, Ordering};
use kernel::new_mutex;
use kernel::prelude::*;
use kernel::sync::{Arc, Mutex, MutexGuard};
use kernel::time::{delay::fsleep, Delta, Instant, Monotonic};
use kernel::workqueue::{impl_has_delayed_work, new_delayed_work, DelayedWork, WorkItem};

use crate::logic::registry::DisplayRegistry;
use crate::registry::{Link, ShimRegistrar};
use crate::rm::{KernelRm, OpenError};
use crate::shared::aux::AuxError;
use crate::shared::engine::{
    adapter_release, adapter_request, AdapterId, AdapterIo, CecPort, DisplayFacts, Engine,
    Request, Signals,
};
use crate::shared::host::{Clock, Host, Level};
use crate::shared::rm::session::Session;
use crate::shim;
use crate::wq::{Borrowed, Queue};

fn aux_err(e: AuxError) -> Error {
    Error::from_errno(e.to_errno())
}

/// The kernel GPU access: RM session, engine, registry and the pump work.
#[pin_data]
pub(crate) struct KernelGpuAccess {
    #[pin]
    work: DelayedWork<KernelGpuAccess>,
    /// Pump work and teardown only; the box keeps about 20 KiB off the stack (design §7.3).
    #[pin]
    state: Mutex<KBox<KernelState>>,
    /// Written only while no reader can exist: in [`KernelGpuAccess::start`] before `ready`, and
    /// in [`KernelGpuAccess::stop`] after `stopping` is set, the work cancelled and every adapter
    /// unregistered. Read by the pump work (after checking both flags) and by the CEC callbacks
    /// of registered adapters.
    session: UnsafeCell<Option<KBox<Session<KernelRm>>>>,
    /// RM's event callbacks and the CEC callbacks: atomics only (F25).
    signals: Signals,
    wq: Queue,
    t0: Instant<Monotonic>,
    ready: AtomicBool,
    stopping: AtomicBool,
}

// SAFETY: `session` is only written when no other thread can access it (see the field); every
// other field is `Sync`.
unsafe impl Sync for KernelGpuAccess {}
// SAFETY: as above; `Session<KernelRm>` is `Send`.
unsafe impl Send for KernelGpuAccess {}

impl_has_delayed_work! {
    impl HasDelayedWork<Self> for KernelGpuAccess { self.work }
}

impl WorkItem for KernelGpuAccess {
    type Pointer = Borrowed<Self>;

    fn run(this: Borrowed<Self>) {
        this.pump();
    }
}

/// The engine and the registry; owned by the pump work.
struct KernelState {
    engine: Engine<KernelRm>,
    /// The same registry type the userspace GPU access uses (design §4.7).
    registry: DisplayRegistry<ShimRegistrar>,
}

/// The engine's [`CecPort`] for one run: displays and traffic go straight into the registry;
/// an adapter's [`AdapterIo`] is its [`KernelLink`]'s `io`, locked.
struct KernelPort<'a> {
    registry: &'a mut DisplayRegistry<ShimRegistrar>,
}

impl CecPort for KernelPort<'_> {
    type Io<'a>
        = MutexGuard<'a, AdapterIo>
    where
        Self: 'a;

    fn display_seen(&mut self, now: u64, gpu: usize, d: &DisplayFacts, edid: &[u8]) -> Option<AdapterId> {
        self.registry.display_seen(now, Some(gpu), d, edid)
    }

    fn scan_done(&mut self, now: u64) -> Option<u64> {
        // One clock: the absolute time passes through.
        self.registry.scan_done(now)
    }

    fn io(&self, id: AdapterId) -> Option<MutexGuard<'_, AdapterIo>> {
        match self.registry.adapter(id)?.link() {
            Link::Kernel(l) => Some(l.io.lock()),
            Link::Userspace(_) => None,
        }
    }

    fn received(&mut self, id: AdapterId, msg: &[u8]) {
        self.registry.received(id, msg);
    }

    fn tx_done(&mut self, id: AdapterId, status: u32) {
        self.registry.tx_done(id, status);
    }
}

/// The kernel's [`Clock`] and [`Host`]: milliseconds since the access started, `fsleep`, and
/// `pr_*!` (debug messages through dynamic debug, never formatted for the shared code's
/// `log_enabled` check).
#[derive(Clone, Copy)]
struct KernelHost(Instant<Monotonic>);

impl Clock for KernelHost {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.0.elapsed().as_millis()).unwrap_or(0)
    }

    fn sleep_us(&self, us: u32) {
        fsleep(Delta::from_micros(i64::from(us)));
    }
}

impl Host for KernelHost {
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

/// [`Link::Kernel`]'s payload: what a registered adapter's CEC callbacks drive, synchronously,
/// as `drm_dp_cec.c`.
#[pin_data]
pub(crate) struct KernelLink {
    access: NonNull<KernelGpuAccess>,
    /// GPU index into [`Session::gpus`].
    gpu: usize,
    display_id: u32,
    #[pin]
    io: Mutex<AdapterIo>,
}

// SAFETY: `access` outlives every link (adapters are unregistered in `KernelGpuAccess::stop`
// before it is freed) and is only used through `&KernelGpuAccess`, which is `Sync`.
unsafe impl Send for KernelLink {}
// SAFETY: as above; `io` is a mutex.
unsafe impl Sync for KernelLink {}

impl KernelLink {
    /// The link of display `display_id` on GPU index `gpu`: tunneling off, nothing pending.
    /// `access` outlives it. Boxed because the `io` mutex is pinned.
    pub(crate) fn new(
        access: NonNull<KernelGpuAccess>,
        gpu: usize,
        display_id: u32,
    ) -> Result<Pin<KBox<Self>>> {
        KBox::pin_init(
            pin_init!(KernelLink {
                access,
                gpu,
                display_id,
                io <- new_mutex!(AdapterIo::default()),
            }),
            GFP_KERNEL,
        )
    }

    fn access(&self) -> &KernelGpuAccess {
        // SAFETY: the access outlives its links (see the `Send` impl).
        unsafe { self.access.as_ref() }
    }

    /// One request of the CEC framework ([`adapter_request`]); the dispatch in
    /// [`crate::registry`] decides which errors the framework sees. `ENODEV` once the session is
    /// gone. Enabling or disabling, and a started transmit, run the pump at once.
    pub(crate) fn request(&self, req: Request<'_>) -> Result {
        let access = self.access();
        let Some(s) = access.session() else {
            return Err(ENODEV);
        };
        let host = access.host();
        let res = adapter_request(s, self.gpu, self.display_id, &mut self.io.lock(), req, &host);
        let kick = match req {
            Request::Enable(_) => true,
            Request::Transmit { .. } => res.is_ok(),
            Request::MonitorAll(_) | Request::LogAddrMask(_) => false,
        };
        if kick {
            access.kick();
        }
        res.map_err(aux_err)
    }

    /// The adapter was unregistered ([`adapter_release`]): with `idle` (its display is still
    /// there) leave the hardware idle as `drm_dp_cec.c` does; the framework does not disable an
    /// unregistered adapter.
    pub(crate) fn release(&self, idle: bool) {
        let access = self.access();
        let mut io = self.io.lock();
        if let Some(s) = access.session() {
            adapter_release(s, self.gpu, self.display_id, &mut io, idle, &access.host());
        }
    }
}

impl KernelGpuAccess {
    /// RM's `NV2080_NOTIFIERS_DP_IRQ` callback (`crate::rm`, atomic context: atomics and
    /// `mod_delayed_work()` only). `gpu` indexes [`Session::gpus`]; `display_id` is the RM
    /// display id from the event data, or 0 if RM sent none: a hint ([`Signals::dp_irq`]).
    pub(crate) fn on_dp_irq(&self, gpu: usize, display_id: u32) {
        shim::debug_dp_irq(gpu, display_id);
        self.run_by(self.signals.dp_irq(gpu, display_id, self.host().now_ms()));
    }

    /// RM's `NV2080_NOTIFIERS_HOTPLUG` callback (atomic context, as
    /// [`KernelGpuAccess::on_dp_irq`]): rescan at once.
    pub(crate) fn on_hotplug(&self, _gpu: usize) {
        self.signals.hotplug();
        self.kick();
    }

    /// Opens RM and starts the pump, whose first run sets up the GPUs. The caller explains an
    /// error (see [`OpenError`]).
    pub(crate) fn start() -> Result<Arc<Self>, OpenError> {
        let wq = Queue::new().map_err(OpenError::Rm)?;
        let mut state = KBox::<KernelState>::new_uninit(GFP_KERNEL)
            .map_err(|e| OpenError::Rm(e.into()))?;
        let st = state.as_mut_ptr();
        // SAFETY: `st` points to a fresh allocation for one `KernelState`; the engine is built in
        // place in its field.
        unsafe { Engine::init_at(addr_of_mut!((*st).engine)) };
        let this = Arc::pin_init(
            pin_init!(&this in KernelGpuAccess {
                work <- new_delayed_work!("nvidia_dp_cec_pump"),
                state <- new_mutex!({
                    // SAFETY: the registry field of the allocation above, built in place; the
                    // registrar's `this` is the address of the access being built, which outlives
                    // the registry (it owns it).
                    unsafe {
                        DisplayRegistry::init_at(
                            addr_of_mut!((*st).registry),
                            ShimRegistrar::kernel(this),
                        )
                    };
                    // SAFETY: both fields are initialised.
                    unsafe { state.assume_init() }
                }),
                session: UnsafeCell::new(None),
                signals: Signals::new(),
                wq,
                t0: Instant::now(),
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
            "using kernel GPU access (NVIDIA driver {})\n",
            session.rm().driver_version()
        );
        // SAFETY: not ready yet: the pump work returns before reading `session`, and no adapter
        // (so no CEC callback) exists.
        unsafe { *this.session.get() = Some(session) };
        this.ready.store(true, Ordering::Release);
        this.kick();
        Ok(this)
    }

    /// Stops the pump, unregisters every adapter (idling it) and closes RM.
    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.wq.cancel(&self.work);
        self.state.lock().registry.clear(true);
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

    fn host(&self) -> KernelHost {
        KernelHost(self.t0)
    }

    /// Runs the pump work now. Lock-free: safe from RM's callbacks and the CEC callbacks.
    fn kick(&self) {
        self.run_by(self.host().now_ms());
    }

    /// Runs the pump work at `at` (absolute ms) at the latest, keeping a run scheduled earlier
    /// ([`crate::shared::pump::NextRun`]). Lock-free, as [`KernelGpuAccess::kick`].
    fn run_by(&self, at: u64) {
        let next = self.signals.next_run();
        if self.stopping.load(Ordering::Acquire) || !next.pull(at) {
            return;
        }
        let mut at = at;
        loop {
            self.wq.modify(&self.work, at.saturating_sub(self.host().now_ms()));
            match next.rearmed(at) {
                Some(earlier) => at = earlier,
                None => break,
            }
        }
    }

    /// The pump work: one [`Engine::run`], then schedule the next.
    fn pump(&self) {
        let session = if self.stopping.load(Ordering::Acquire) || !self.ready.load(Ordering::Acquire)
        {
            None
        } else {
            self.session()
        };
        let Some(s) = session else {
            // What was scheduled is consumed all the same (the engine does this in a run).
            self.signals.next_run().running();
            return;
        };
        let host = self.host();
        let mut guard = self.state.lock();
        let KernelState { engine, registry } = &mut **guard;
        let delay = engine.run(s, &self.signals, &mut KernelPort { registry }, &host);
        drop(guard);
        // The delay counts from this run's start, so that a slow run (AUX retries) still leaves
        // a gap before the next one (review M2).
        self.run_by(host.now_ms() + delay);
    }
}
