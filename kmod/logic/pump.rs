// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Scheduling policy of the tunneling pump (tracker D17, F16), ported from the
//! main loop of `src/service.c` as a plain state machine: no clock, no
//! allocation, no I/O. The caller feeds it a monotonic `now_ms` and what
//! happened; it answers what to do now and when to run next.
//!
//! Rules:
//! - DP IRQ events armed ([`Pump::new`]`(true)`): poll the enabled adapters when
//!   an IRQ arrived, every [`POLL_MS`] while a transmit is pending (the first
//!   time [`POLL_MS`] after it started: review E3a), and at least every
//!   [`IRQ_SAFETY_MS`] (safety poll). A run woken before any of these polls
//!   nothing.
//! - IRQ filter (review E4a): a poll that only an IRQ asked for covers the
//!   adapters whose display the IRQ named (all of them for display id 0;
//!   none for an id no adapter has), see [`Pump::polls`]. The id mapping is
//!   unverified on hardware (F25), so a safety poll that finds events nobody
//!   announced on an adapter the filter skipped turns the filter off for good,
//!   instead of counting a miss ([`Verdict::FilterOff`]).
//! - Events unavailable, or [`IRQ_MAX_MISSES`] safety polls in a row found
//!   adapter events no IRQ announced: poll every [`POLL_MS`] while any adapter
//!   is enabled. There is no way back to event mode.
//! - State check every [`STATE_CHECK_MS`], per adapter only once its state has
//!   been stable for [`STATE_CHECK_MS`] (the CH7218 can read back stale values
//!   right after a write). A due check also polls (and counts as the safety
//!   poll): the check rides on the poll's block read
//!   ([`super::tunnel::service`]), so idle adapters cost one AUX read per
//!   second.
//! - Rescan (connected displays, EDID) every [`RESCAN_MS`], at once after
//!   [`Pump::request_scan`], or sooner if [`Pump::scan_by`] asks.
//! - A transmit without a result after [`TX_TIMEOUT_MS`] fails
//!   ([`AdapterClock::tx_expired`]).
//!
//! One pump serves all adapters (as the helper's single loop does). Usage, from
//! one work item that is never run concurrently with itself:
//!
//! ```ignore
//! let act = Activity { any_enabled, tx_since };  // over all adapters
//! let due = pump.begin(now, act, irq_log.pending());
//! if due.scan { /* rescan displays */ }
//! let irq = irq_log.take();                      // only in a run that polls
//! let (mut found, mut misrouted) = (false, false);
//! for a in enabled adapters {
//!     let signalled = irq.names(a);
//!     if pump.polls(due, signalled, &mut a.irq) {
//!         let ev = tunnel::service(aux, &mut a.block, &a.ctl, due.check && a.clock.check_due(now));
//!         /* deliver ev.rx(); if a.clock.tx_since().is_some() and ev.tx != None: a.clock.tx_end(), tx_done */
//!         misrouted |= pump.adapter_polled(signalled, ev.any(), &mut a.irq);
//!         found |= ev.any();
//!     }
//!     if a.clock.tx_expired(now) { a.clock.tx_end(); /* tx_done(NVDPCEC_TX_ERROR) */ }
//! }
//! if due.poll { match pump.polled(found, misrouted, irq_log.pending()) { /* log a verdict */ } }
//! schedule this work at pump.next_wake(now, act_after_this_run);
//! ```
//!
//! Whenever something outside the work item changes the [`Activity`] (a CEC
//! transmit or enable callback), or an IRQ or hotplug arrives, re-run the work
//! item (or reschedule it at [`Pump::next_wake`]); `next_wake` only covers
//! deadlines the pump knows about. Callbacks run the work at once, except the
//! DP IRQ callback: its run waits [`IRQ_COALESCE_MS`] for the IRQ's duplicate
//! (F16, review E4b), without pushing back a run that is due earlier
//! ([`NextRun`]).

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};

use super::attach::MAX_GPUS;

/// Poll interval while a transmit is pending, or without DP IRQ events.
pub(crate) const POLL_MS: u64 = 20;
/// Safety poll interval while DP IRQ events are armed.
pub(crate) const IRQ_SAFETY_MS: u64 = 1000;
/// Delay from a DP IRQ to the run that polls for it: RM delivers each IRQ
/// twice about 1 ms apart (F16), and both should land in one run.
pub(crate) const IRQ_COALESCE_MS: u64 = 2;
/// Consecutive unannounced adapter events before falling back to [`POLL_MS`].
pub(crate) const IRQ_MAX_MISSES: u32 = 3;
/// Re-arm check interval ([`super::tunnel::ensure_state`]).
pub(crate) const STATE_CHECK_MS: u64 = 1000;
/// Rescan interval (hotplug, EDID changes).
pub(crate) const RESCAN_MS: u64 = 5000;
/// The adapter never reported a TX result; under the CEC framework's own
/// 2.1 s transmit timeout.
pub(crate) const TX_TIMEOUT_MS: u64 = 2000;

/// What the adapters are doing, summarised over all of them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Activity {
    /// At least one adapter has tunneling enabled.
    pub(crate) any_enabled: bool,
    /// When the oldest pending transmit of an enabled adapter started, if any
    /// ([`AdapterClock::tx_since`]).
    pub(crate) tx_since: Option<u64>,
}

/// What to do in this run of the pump, in this order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Due {
    /// Rescan displays.
    pub(crate) scan: bool,
    /// [`super::tunnel::service`] the enabled adapters [`Pump::polls`] picks,
    /// then call [`Pump::polled`].
    pub(crate) poll: bool,
    /// Compare the state of every polled adapter whose
    /// [`AdapterClock::check_due`] holds; implies `poll`.
    pub(crate) check: bool,
    /// Only an IRQ asked for this poll, so the IRQ filter applies
    /// ([`Pump::polls`]).
    pub(crate) irq_only: bool,
}

/// What [`Pump::polled`] concluded; log anything but `Fine`, once each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Fine,
    /// An adapter had events while IRQs naming other displays arrived: the
    /// display ids don't map to adapters, so IRQs poll every adapter now.
    FilterOff,
    /// IRQs don't arrive at all: poll every [`POLL_MS`] from now on.
    Polling,
}

/// One adapter's IRQ filter state ([`Pump::polls`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AdapterIrq {
    /// Since this adapter's last poll, an IRQ arrived that did not name it.
    skipped: bool,
}

/// The pump's scheduler. All times are milliseconds of one monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pump {
    irq_mode: bool,
    /// The IRQ filter is trusted (review E4a).
    filter: bool,
    irq_misses: u32,
    next_scan: u64,
    /// Start of the last run that polled; `None` before the first.
    last_poll: Option<u64>,
    next_check: u64,
    // Inputs of the last begin() that polled, for polled().
    step_irq: bool,
    step_tx: bool,
}

impl Pump {
    /// `events_armed`: the DP IRQ notification could be armed (F16). The first
    /// [`Pump::begin`] scans, polls and checks.
    pub(crate) const fn new(events_armed: bool) -> Self {
        Pump {
            irq_mode: events_armed,
            filter: true,
            irq_misses: 0,
            next_scan: 0,
            last_poll: None,
            next_check: 0,
            step_irq: false,
            step_tx: false,
        }
    }

    /// Whether the pump still relies on DP IRQ events (false once it fell back
    /// to polling every [`POLL_MS`]).
    pub(crate) const fn irq_mode(&self) -> bool {
        self.irq_mode
    }

    /// Whether an IRQ polls only the adapters it names.
    pub(crate) const fn irq_filter(&self) -> bool {
        self.irq_mode && self.filter
    }

    /// A GPU set up after [`Pump::new`] could not arm its DP IRQ notification:
    /// poll every [`POLL_MS`] from now on, as without events.
    pub(crate) fn events_unavailable(&mut self) {
        self.irq_mode = false;
    }

    /// Rescan at the next [`Pump::begin`] (hotplug notification).
    pub(crate) fn request_scan(&mut self) {
        self.next_scan = 0;
    }

    /// Rescan at `at` (absolute ms) at the latest, e.g. while an adapter waits
    /// for its DRM connector. Call it after [`Pump::begin`] in a run that
    /// scanned, which sets the regular rescan.
    pub(crate) fn scan_by(&mut self, at: u64) {
        self.next_scan = self.next_scan.min(at);
    }

    /// The next timed poll: the safety poll, or the next one every [`POLL_MS`]
    /// without events.
    fn poll_at(&self) -> u64 {
        let every = if self.irq_mode { IRQ_SAFETY_MS } else { POLL_MS };
        self.last_poll.map_or(0, |t| t + every)
    }

    /// The next poll for a pending transmit: [`POLL_MS`] after it started (a
    /// CEC frame takes longer than that on the wire, F12, so an earlier poll
    /// could not find its result), then every [`POLL_MS`].
    fn tx_poll_at(&self, act: Activity) -> Option<u64> {
        act.tx_since.map(|t| t.max(self.last_poll.unwrap_or(0)) + POLL_MS)
    }

    /// Start a run at `now`. `irq`: a DP IRQ arrived since the last run
    /// (ignored once the pump fell back to polling). A run woken for anything
    /// else before a deadline (a transmit or enable callback, a rescan) polls
    /// nothing.
    pub(crate) fn begin(&mut self, now: u64, act: Activity, irq: bool) -> Due {
        let irq = irq && self.irq_mode;
        let mut due = Due::default();

        if now >= self.next_scan {
            due.scan = true;
            self.next_scan = now + RESCAN_MS;
        }
        let check = now >= self.next_check;
        if check {
            due.check = act.any_enabled;
            self.next_check = now + STATE_CHECK_MS;
        }
        let timer = check || now >= self.poll_at() || self.tx_poll_at(act).is_some_and(|t| now >= t);
        if (timer || irq) && act.any_enabled {
            due.poll = true;
            due.irq_only = !timer;
            self.last_poll = Some(now);
            self.step_irq = irq;
            self.step_tx = act.tx_since.is_some();
        }
        due
    }

    /// Whether this run polls an adapter. `signalled`: an IRQ since the last
    /// run named the adapter's display, or named no display (id 0). Call it for
    /// every enabled adapter, and [`Pump::adapter_polled`] after polling one.
    pub(crate) fn polls(&self, due: Due, signalled: bool, a: &mut AdapterIrq) -> bool {
        if !due.poll {
            return false;
        }
        if self.step_irq && !signalled {
            a.skipped = true;
        }
        signalled || !due.irq_only || !self.filter
    }

    /// An adapter [`Pump::polls`] chose was polled; `found`: it had an event.
    /// Returns whether the event looks misrouted: nobody announced it, and an
    /// IRQ for some other display arrived since the adapter's last poll. Feed
    /// the OR over all adapters to [`Pump::polled`].
    pub(crate) fn adapter_polled(&self, signalled: bool, found: bool, a: &mut AdapterIrq) -> bool {
        let announced = self.step_irq && signalled;
        let misrouted = self.irq_filter() && found && a.skipped && !announced && !self.step_tx;
        a.skipped = false;
        misrouted
    }

    /// Report the poll [`Pump::begin`] asked for. `found`: some adapter had an
    /// event ([`super::tunnel::Event::any`]). `misrouted`: from
    /// [`Pump::adapter_polled`]. `irq_since`: an IRQ arrived after `begin` (it
    /// raced the poll, so it was just late).
    pub(crate) fn polled(&mut self, found: bool, misrouted: bool, irq_since: bool) -> Verdict {
        if !found || !self.irq_mode {
            return Verdict::Fine;
        }
        if misrouted && !irq_since && self.filter {
            // A bad display id mapping must not count as missing IRQs.
            self.filter = false;
            return Verdict::FilterOff;
        }
        if !self.step_irq && !self.step_tx {
            // A safety poll found events no IRQ announced.
            if irq_since || misrouted {
                return Verdict::Fine;
            }
            self.irq_misses += 1;
            if self.irq_misses >= IRQ_MAX_MISSES {
                self.irq_mode = false;
                return Verdict::Polling;
            }
        } else if self.step_irq {
            self.irq_misses = 0;
        }
        Verdict::Fine
    }

    /// When to run next (absolute ms, at least `now`), given the activity
    /// after this run.
    pub(crate) fn next_wake(&self, now: u64, act: Activity) -> u64 {
        let mut wake = self.next_scan;
        if act.any_enabled {
            wake = wake.min(self.poll_at()).min(self.next_check);
            if let Some(t) = self.tx_poll_at(act) {
                wake = wake.min(t);
            }
        }
        wake.max(now)
    }
}

/// When the pump work runs next (absolute ms), shared lock-free by the work and
/// everything that pulls it forward (RM and CEC callbacks). The workqueue alone
/// can't say "at `at` unless due earlier": `mod_delayed_work()` also pushes an
/// earlier run back, and `queue_delayed_work()` does nothing while any run is
/// queued. Usage:
///
/// ```ignore
/// fn run_by(at) {
///     if next.pull(at) {
///         let mut at = at;
///         loop { mod_delayed_work(at - now); match next.rearmed(at) { Some(t) => at = t, None => break } }
///     }
/// }
/// // first thing in the work, before reading any input:
/// next.running();
/// ```
///
/// All accesses are `SeqCst`: a caller that stores its input (IRQ, transmit)
/// and then finds a run already scheduled must be sure that run has not read
/// its inputs yet, i.e. that [`NextRun::running`] comes later.
#[derive(Debug)]
pub(crate) struct NextRun(AtomicU64);

impl NextRun {
    /// Nothing scheduled.
    pub(crate) const fn new() -> Self {
        NextRun(AtomicU64::new(u64::MAX))
    }

    /// The work started: what was scheduled is consumed, so the next request
    /// schedules again.
    pub(crate) fn running(&self) {
        self.0.store(u64::MAX, SeqCst);
    }

    /// Ask for a run at `at` at the latest. True: the caller must arm the
    /// work for `at` (then call [`NextRun::rearmed`]); false: a run at or
    /// before `at` is already scheduled.
    pub(crate) fn pull(&self, at: u64) -> bool {
        self.0.fetch_min(at, SeqCst) > at
    }

    /// After arming the work for `at`: an earlier time another caller asked
    /// for meanwhile, whose arming this one may have overwritten; arm again
    /// for it.
    pub(crate) fn rearmed(&self, at: u64) -> Option<u64> {
        let cur = self.0.load(SeqCst);
        (cur < at).then_some(cur)
    }
}

/// The displays the DP IRQ callbacks named since the pump last took them
/// (review E4a), lock-free.
#[derive(Debug)]
pub(crate) struct IrqLog {
    /// An IRQ named no display (id 0) or a GPU beyond [`MAX_GPUS`].
    all: AtomicBool,
    /// Per GPU index, the display ids (one bit each) IRQs named.
    ids: [AtomicU32; MAX_GPUS],
}

impl IrqLog {
    pub(crate) const fn new() -> Self {
        #[allow(clippy::declare_interior_mutable_const)]
        const NONE: AtomicU32 = AtomicU32::new(0);
        IrqLog { all: AtomicBool::new(false), ids: [NONE; MAX_GPUS] }
    }

    /// From the DP IRQ callback of GPU `gpu`, at `now`. Returns when the pump
    /// work has to run for it ([`IRQ_COALESCE_MS`] later).
    pub(crate) fn record(&self, gpu: usize, display_id: u32, now: u64) -> u64 {
        match self.ids.get(gpu) {
            Some(ids) if display_id != 0 => {
                ids.fetch_or(display_id, SeqCst);
            }
            _ => self.all.store(true, SeqCst),
        }
        now + IRQ_COALESCE_MS
    }

    /// An IRQ arrived since the last [`IrqLog::take`].
    pub(crate) fn pending(&self) -> bool {
        self.all.load(SeqCst) || self.ids.iter().any(|ids| ids.load(SeqCst) != 0)
    }

    /// Take what was recorded.
    pub(crate) fn take(&self) -> Irqs {
        let mut irqs = Irqs { all: self.all.swap(false, SeqCst), ids: [0; MAX_GPUS] };
        for (out, ids) in irqs.ids.iter_mut().zip(&self.ids) {
            if ids.load(SeqCst) != 0 {
                *out = ids.swap(0, SeqCst);
            }
        }
        irqs
    }
}

/// What one [`IrqLog::take`] found; the IRQs a poll serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Irqs {
    all: bool,
    ids: [u32; MAX_GPUS],
}

impl Irqs {
    /// An IRQ named this display, or named no display (`signalled` of
    /// [`Pump::polls`]).
    pub(crate) fn names(&self, gpu: usize, display_id: u32) -> bool {
        self.all || self.ids.get(gpu).is_some_and(|&ids| ids & display_id != 0)
    }
}

/// Per-adapter timing: the pending transmit and the last state write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AdapterClock {
    tx_since: Option<u64>,
    state_changed: u64,
}

impl AdapterClock {
    /// A transmit started at `now`.
    pub(crate) fn tx_begin(&mut self, now: u64) {
        self.tx_since = Some(now);
    }

    /// The pending transmit finished (result, timeout, or tunneling disabled).
    /// Returns whether one was pending, i.e. whether to report a result.
    pub(crate) fn tx_end(&mut self) -> bool {
        self.tx_since.take().is_some()
    }

    /// When the pending transmit started, if one is pending.
    pub(crate) const fn tx_since(&self) -> Option<u64> {
        self.tx_since
    }

    /// The pending transmit has had no result for more than [`TX_TIMEOUT_MS`].
    pub(crate) fn tx_expired(&self, now: u64) -> bool {
        matches!(self.tx_since, Some(t) if now.saturating_sub(t) > TX_TIMEOUT_MS)
    }

    /// Control or mask was written at `now` (enable, monitor-all, log-addr
    /// requests; not transmits).
    pub(crate) fn state_written(&mut self, now: u64) {
        self.state_changed = now;
    }

    /// The state has been stable long enough to verify it.
    pub(crate) fn check_due(&self, now: u64) -> bool {
        now.saturating_sub(self.state_changed) >= STATE_CHECK_MS
    }
}
