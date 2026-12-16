// SPDX-License-Identifier: GPL-2.0-or-later

//! Scheduling policy of the tunneling pump (tracker D17, F16), as a plain
//! state machine: no clock, no allocation, no I/O. The caller feeds it a
//! monotonic `now_ms` and what happened; it answers what to do now and when to
//! run next.
//!
//! Rules:
//! - DP IRQ events armed ([`Pump::new`]`(true)`): poll the enabled adapters when
//!   an IRQ arrived, every [`POLL_MS`] while a transmit is pending (the first
//!   time [`POLL_MS`] after it started: review E3a), and at least every
//!   [`IRQ_SAFETY_MS`] while active, every [`IDLE_CHECK_MS`] otherwise (safety
//!   poll). A run woken before any of these polls nothing.
//! - Active: for [`ACTIVE_MS`] after a DP IRQ, a pending transmit, a poll that
//!   found an event (a received frame, a transmit result), a state write of an
//!   enabled adapter ([`Activity::written`]), an AUX error or a re-arm
//!   ([`Pump::active`]), the start and a resume. Timed polls and checks that
//!   fall into the window keep the 1 s interval; the first of a window that
//!   opens after an idle stretch comes [`STATE_CHECK_MS`] after it opened (or
//!   at the idle time, if that is sooner), so a transmit that opens one still
//!   polls nothing before [`POLL_MS`]. Without DP IRQ events the pump is never
//!   idle.
//! - IRQ filter (review E4a): a poll that only an IRQ asked for covers the
//!   adapters whose display the IRQ named (every adapter of the named GPU for
//!   display id 0, every adapter of every GPU for an unknown GPU; none for an
//!   id no adapter has), see [`Pump::polls`] and [`IrqLog::record`]. The id mapping is
//!   unverified on hardware (F25), so a safety poll that finds events nobody
//!   announced on an adapter the filter skipped turns the filter off for good,
//!   instead of counting a miss ([`Verdict::FilterOff`]).
//! - Events unavailable, or [`IRQ_MAX_MISSES`] safety polls in a row found
//!   adapter events no IRQ announced: poll every [`POLL_MS`] while any adapter
//!   is enabled. There is no way back to event mode.
//! - State check every [`STATE_CHECK_MS`] (every [`IDLE_CHECK_MS`] while idle
//!   with DP IRQ events), per adapter only once its state has been stable for
//!   [`STATE_CHECK_MS`] (the CH7218 can read back stale values right after a
//!   write). A due check also polls (and counts as the safety poll): the check
//!   rides on the poll's block read ([`crate::tunnel::service`]), so idle
//!   adapters cost one AUX read per [`IDLE_CHECK_MS`].
//! - Rescan (connected displays, EDID) every [`RESCAN_MS`], at once after
//!   [`Pump::request_scan`], or sooner if [`Pump::scan_by`] asks.
//! - A transmit without a result after [`TX_TIMEOUT_MS`] fails
//!   ([`AdapterClock::tx_expired`]).
//! - After a system resume ([`Pump::on_resume`]) the next run scans, polls
//!   and checks, as the first one does.
//!
//! One pump serves all adapters (as the daemon's single loop does). Usage, from
//! one work item that is never run concurrently with itself:
//!
//! ```ignore
//! let act = Activity { any_enabled, tx_since, written };  // over all adapters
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
//!     if a.clock.tx_expired(now) { a.clock.tx_end(); /* tx_done(TX_ERROR) */ }
//! }
//! if due.poll { match pump.polled(found, misrouted, irq_log.pending()) { /* log a verdict */ } }
//! if an adapter's poll failed or re-armed it { pump.active(now) }
//! schedule this work at pump.next_wake(now, act_after_this_run);
//! ```
//!
//! Whenever something outside the work item changes the [`Activity`] (a CEC
//! transmit or enable callback), or an IRQ or hotplug arrives, re-run the work
//! item (or reschedule it at [`Pump::next_wake`]); `next_wake` only covers
//! deadlines the pump knows about. Callbacks run the work at once, except the
//! DP IRQ callback: its run waits [`IRQ_COALESCE_MS`] for the IRQ's duplicate
//! (F16, review E4b), without pushing back a run that is due earlier (the
//! caller keeps the earlier of the two times).

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};

use crate::attach::MAX_GPUS;

/// Poll interval while a transmit is pending, or without DP IRQ events.
pub(crate) const POLL_MS: u64 = 20;
/// Safety poll interval while DP IRQ events are armed and the pump is active.
pub(crate) const IRQ_SAFETY_MS: u64 = 1000;
/// Safety poll and state check interval while DP IRQ events are armed and the
/// pump is idle: one AUX read per enabled adapter every 5 s instead of every
/// second. DP IRQs still wake the pump at once.
pub(crate) const IDLE_CHECK_MS: u64 = 5000;
/// How long the pump stays active after its last activity (module
/// documentation). A CEC exchange (a request, the follower's answer within
/// CEC's 1 s response time, the framework's next message) and the framework's
/// configuration after a registration or a resume (logical address polls,
/// reports) take a few seconds, as do the AUX errors and re-arms around an HPD
/// bounce or a TV power change (F61, F90): 10 s covers them with margin, and
/// the 1 s checks over it cost 10 AUX reads per burst.
pub(crate) const ACTIVE_MS: u64 = 10_000;
/// Delay from a DP IRQ to the run that polls for it: RM delivers each IRQ
/// twice about 1 ms apart (F16), and both should land in one run.
pub(crate) const IRQ_COALESCE_MS: u64 = 2;
/// Consecutive unannounced adapter events before falling back to [`POLL_MS`].
pub(crate) const IRQ_MAX_MISSES: u32 = 3;
/// Re-arm check interval while active or without DP IRQ events
/// ([`crate::tunnel::ensure_state`]).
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
    /// The latest state write of an enabled adapter ([`AdapterClock::written`]).
    pub(crate) written: u64,
}

/// What to do in this run of the pump, in this order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Due {
    /// Rescan displays.
    pub(crate) scan: bool,
    /// [`crate::tunnel::service`] the enabled adapters [`Pump::polls`] picks,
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

/// An active window (module documentation): from its first activity to
/// [`ACTIVE_MS`] after its last, the end exclusive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Window {
    from: u64,
    until: u64,
}

impl Window {
    /// This window with activity at `t`: extended, or a new one from `t` if
    /// this one had ended by then.
    fn with(self, t: u64) -> Self {
        let until = t.saturating_add(ACTIVE_MS);
        if until <= self.until {
            self
        } else if t >= self.until {
            Window { from: t, until }
        } else {
            Window { from: self.from, until }
        }
    }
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
    /// Start of the last run the check was due in; `None` before the first.
    last_check: Option<u64>,
    /// The last active window, without [`Activity::written`].
    window: Window,
    /// The next [`Pump::begin`] is the first, or the first after a resume.
    restart: bool,
    // Inputs of the last begin() that polled, for polled().
    step_irq: bool,
    step_tx: bool,
    step_at: u64,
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
            last_check: None,
            window: Window { from: 0, until: 0 },
            restart: true,
            step_irq: false,
            step_tx: false,
            step_at: 0,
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

    /// The system resumed from suspend: the next [`Pump::begin`] scans, polls
    /// and checks, and starts an active window. The IRQ mode, the filter and
    /// the miss count stay: a sleep says nothing about the IRQ path.
    pub(crate) fn on_resume(&mut self) {
        self.next_scan = 0;
        self.last_check = None;
        self.last_poll = None;
        self.restart = true;
    }

    /// Activity at `now` the pump can't see (an adapter's poll failed, or the
    /// state check re-armed it): stay active for [`ACTIVE_MS`].
    pub(crate) fn active(&mut self, now: u64) {
        self.window = self.window.with(now);
    }

    /// The active window with `act`'s state writes.
    fn window_for(&self, act: Activity) -> Window {
        self.window.with(act.written)
    }

    /// The next timed poll or check after one at `last`, without DP IRQ events
    /// `every` later. With them: while that falls into the active window `w`,
    /// `every` later but not before `every` after the window opened, nor after
    /// the idle time; else [`IDLE_CHECK_MS`] later.
    fn timed(&self, last: u64, every: u64, w: Window) -> u64 {
        let next = last + every;
        if !self.irq_mode {
            next
        } else if next < w.until {
            next.max(w.from + every).min(last + IDLE_CHECK_MS)
        } else {
            last + IDLE_CHECK_MS
        }
    }

    /// The next state check.
    fn check_at(&self, w: Window) -> u64 {
        self.last_check.map_or(0, |t| self.timed(t, STATE_CHECK_MS, w))
    }

    /// Rescan at `at` (absolute ms) at the latest, e.g. while an adapter waits
    /// for its DRM connector. Call it after [`Pump::begin`] in a run that
    /// scanned, which sets the regular rescan.
    pub(crate) fn scan_by(&mut self, at: u64) {
        self.next_scan = self.next_scan.min(at);
    }

    /// The next timed poll: the safety poll, or the next one every [`POLL_MS`]
    /// without events.
    fn poll_at(&self, w: Window) -> u64 {
        let every = if self.irq_mode { IRQ_SAFETY_MS } else { POLL_MS };
        self.last_poll.map_or(0, |t| self.timed(t, every, w))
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
        if core::mem::take(&mut self.restart) || irq || act.tx_since.is_some() {
            self.active(now);
        }
        self.window = self.window_for(act);
        let w = self.window;

        if now >= self.next_scan {
            due.scan = true;
            self.next_scan = now + RESCAN_MS;
        }
        let check = now >= self.check_at(w);
        if check {
            due.check = act.any_enabled;
            self.last_check = Some(now);
        }
        let timer = check || now >= self.poll_at(w) || self.tx_poll_at(act).is_some_and(|t| now >= t);
        if (timer || irq) && act.any_enabled {
            due.poll = true;
            due.irq_only = !timer;
            self.last_poll = Some(now);
            self.step_irq = irq;
            self.step_tx = act.tx_since.is_some();
            self.step_at = now;
        }
        due
    }

    /// Whether this run polls an adapter. `signalled`: an IRQ since the last
    /// run named the adapter ([`Irqs::names`]). Call it for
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
    /// event ([`crate::tunnel::Event::any`]). `misrouted`: from
    /// [`Pump::adapter_polled`]. `irq_since`: an IRQ arrived after `begin` (it
    /// raced the poll, so it was just late).
    pub(crate) fn polled(&mut self, found: bool, misrouted: bool, irq_since: bool) -> Verdict {
        if found {
            self.active(self.step_at);
        }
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
            let w = self.window_for(act);
            wake = wake.min(self.poll_at(w)).min(self.check_at(w));
            if let Some(t) = self.tx_poll_at(act) {
                wake = wake.min(t);
            }
        }
        wake.max(now)
    }
}

/// The displays the DP IRQ callbacks named since the pump last took them
/// (review E4a), lock-free.
#[derive(Debug)]
pub(crate) struct IrqLog {
    /// An IRQ named a GPU beyond [`MAX_GPUS`] (the unknown GPU, `usize::MAX`).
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

    /// A DP IRQ of GPU index `gpu` for `display_id`, at `now`: display 0
    /// names every display of that GPU (the daemon's OS events name the GPU
    /// but no display, design §9), a GPU index beyond [`MAX_GPUS`] (the
    /// daemon's `usize::MAX`: an event whose GPU is unknown) every display of
    /// every GPU. Returns when the pump work has to run for it
    /// ([`IRQ_COALESCE_MS`] later).
    pub(crate) fn record(&self, gpu: usize, display_id: u32, now: u64) -> u64 {
        match self.ids.get(gpu) {
            Some(ids) => {
                ids.fetch_or(if display_id == 0 { u32::MAX } else { display_id }, SeqCst);
            }
            None => self.all.store(true, SeqCst),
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
    /// An IRQ named this display, every display of its GPU, or an unknown
    /// GPU (`signalled` of [`Pump::polls`]).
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

    /// When control or mask was last written (0: never).
    pub(crate) const fn written(&self) -> u64 {
        self.state_changed
    }

    /// The state has been stable long enough to verify it.
    pub(crate) fn check_due(&self, now: u64) -> bool {
        now.saturating_sub(self.state_changed) >= STATE_CHECK_MS
    }
}
