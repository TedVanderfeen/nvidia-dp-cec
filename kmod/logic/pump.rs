// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Scheduling policy of the tunneling pump (tracker D17, F16), ported from the
//! main loop of `src/service.c` as a plain state machine: no clock, no
//! allocation, no I/O. The caller feeds it a monotonic `now_ms` and what
//! happened; it answers what to do now and when to run next.
//!
//! Rules:
//! - DP IRQ events armed ([`Pump::new`]`(true)`): poll the enabled adapters when
//!   an IRQ arrived, every [`POLL_MS`] while a transmit is pending, and at least
//!   every [`IRQ_SAFETY_MS`] (safety poll).
//! - Events unavailable, or [`IRQ_MAX_MISSES`] safety polls in a row found
//!   adapter events no IRQ announced: poll every [`POLL_MS`] while any adapter
//!   is enabled. There is no way back to event mode.
//! - State check ([`super::tunnel::ensure_state`]) every [`STATE_CHECK_MS`], per
//!   adapter only once its state has been stable for [`STATE_CHECK_MS`] (the
//!   CH7218 can read back stale values right after a write).
//! - Rescan (connected displays, EDID) every [`RESCAN_MS`], at once after
//!   [`Pump::request_scan`], or sooner if [`Pump::scan_by`] asks.
//! - A transmit without a result after [`TX_TIMEOUT_MS`] fails
//!   ([`AdapterClock::tx_expired`]).
//!
//! One pump serves all adapters (as the helper's single loop does). Usage, from
//! one work item that is never run concurrently with itself:
//!
//! ```ignore
//! let irq = irq_flag.swap(false);              // set by the DP_IRQ callback
//! let act = Activity { any_enabled, any_tx };  // over all adapters
//! let due = pump.begin(now, act, irq);
//! if due.scan { /* rescan displays */ }
//! if due.poll {
//!     let mut found = false;
//!     for a in enabled adapters {
//!         if let Ok(ev) = tunnel::poll(aux) {
//!             found |= ev.any();
//!             /* deliver ev.rx(); if a.clock.tx_pending() and ev.tx != None: a.clock.tx_end(), tx_done */
//!         }
//!         if a.clock.tx_expired(now) { a.clock.tx_end(); /* tx_done(NVDPCEC_TX_ERROR) */ }
//!     }
//!     if pump.polled(found, irq_flag.load()) { /* warn: falling back to polling */ }
//! }
//! if due.check {
//!     for a in enabled adapters { if a.clock.check_due(now) { tunnel::ensure_state(aux, &a.ctl) } }
//! }
//! schedule this work at pump.next_wake(now, act_after_this_run);
//! ```
//!
//! Whenever something outside the work item changes the [`Activity`] (a CEC
//! transmit or enable callback), or an IRQ or hotplug arrives, re-run the work
//! item (or reschedule it at [`Pump::next_wake`]); `next_wake` only covers
//! deadlines the pump knows about.

/// Poll interval while a transmit is pending, or without DP IRQ events.
pub(crate) const POLL_MS: u64 = 20;
/// Safety poll interval while DP IRQ events are armed.
pub(crate) const IRQ_SAFETY_MS: u64 = 1000;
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
    /// At least one enabled adapter has a transmit pending.
    pub(crate) any_tx: bool,
}

/// What to do in this run of the pump, in this order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Due {
    /// Rescan displays.
    pub(crate) scan: bool,
    /// [`super::tunnel::poll`] every enabled adapter, then call [`Pump::polled`].
    pub(crate) poll: bool,
    /// Run [`super::tunnel::ensure_state`] on every enabled adapter whose
    /// [`AdapterClock::check_due`] holds.
    pub(crate) check: bool,
}

/// The pump's scheduler. All times are milliseconds of one monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pump {
    irq_mode: bool,
    irq_misses: u32,
    next_scan: u64,
    next_poll: u64,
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
            irq_misses: 0,
            next_scan: 0,
            next_poll: 0,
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

    /// Start a run at `now`. `irq`: a DP IRQ arrived since the last run
    /// (ignored once the pump fell back to polling).
    pub(crate) fn begin(&mut self, now: u64, act: Activity, irq: bool) -> Due {
        let irq = irq && self.irq_mode;
        let mut due = Due::default();

        if now >= self.next_scan {
            due.scan = true;
            self.next_scan = now + RESCAN_MS;
        }
        if !self.irq_mode || irq || act.any_tx || now >= self.next_poll {
            due.poll = act.any_enabled;
            self.next_poll = now + IRQ_SAFETY_MS;
            self.step_irq = irq;
            self.step_tx = act.any_tx;
        }
        if now >= self.next_check {
            due.check = act.any_enabled;
            self.next_check = now + STATE_CHECK_MS;
        }
        due
    }

    /// Report the poll [`Pump::begin`] asked for. `found`: some adapter had an
    /// event ([`super::tunnel::Event::any`]). `irq_since`: an IRQ arrived after
    /// `begin` (it raced the poll, so it was just late). Returns true when this
    /// call made the pump give up on IRQ events; log it.
    pub(crate) fn polled(&mut self, found: bool, irq_since: bool) -> bool {
        if !found {
            return false;
        }
        if self.irq_mode && !self.step_irq && !self.step_tx {
            // A safety poll found events no IRQ announced.
            if irq_since {
                return false;
            }
            self.irq_misses += 1;
            if self.irq_misses >= IRQ_MAX_MISSES {
                self.irq_mode = false;
                return true;
            }
        } else if self.step_irq {
            self.irq_misses = 0;
        }
        false
    }

    /// When to run next (absolute ms, at least `now`), given the activity
    /// after this run.
    pub(crate) fn next_wake(&self, now: u64, act: Activity) -> u64 {
        let mut wake = self.next_scan;
        if act.any_enabled {
            let poll = if !self.irq_mode || act.any_tx { now + POLL_MS } else { self.next_poll };
            wake = wake.min(poll).min(self.next_check);
        }
        wake.max(now)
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

    pub(crate) const fn tx_pending(&self) -> bool {
        self.tx_since.is_some()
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
