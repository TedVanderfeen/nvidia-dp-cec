// SPDX-License-Identifier: GPL-2.0-or-later

//! Scheduling policy of the tunneling pump (D17, F16), as a plain
//! state machine: no clock, no allocation, no I/O. The caller feeds it a
//! monotonic `now_ms` and what happened; it answers what to do now and when to
//! run next.
//!
//! Rules:
//! - DP IRQ events armed ([`Pump::new`]`(true)`): poll the enabled adapters when
//!   an IRQ arrived, while a transmit is pending from the time its frame should
//!   have left the wire ([`tx_first_poll_ms`]) and then every [`POLL_MS`], and
//!   every [`IRQ_CHECK_MS`] with the state check (safety poll). A run woken
//!   before any of these polls nothing. An IRQ brings nearly every transmit
//!   result; the timed polls are for the few that come without one.
//! - A poll that only an IRQ asked for ([`Due::irq_only`]) covers the
//!   adapters of the GPUs the IRQs named: RM's OS events name the GPU by
//!   their event object's handle but no display (F16), and an event whose
//!   handle names no GPU names every GPU (the engine's `Signals::dp_irq`).
//! - Events unavailable, or [`IRQ_MAX_MISSES`] safety polls in a row found
//!   adapter events no IRQ announced: poll every [`POLL_MS`] while any adapter
//!   is enabled. There is no way back to event mode.
//! - State check every [`IRQ_CHECK_MS`] with DP IRQ events, every
//!   [`STATE_CHECK_MS`] without, per adapter only once its state has been
//!   stable for [`STATE_CHECK_MS`] (the CH7218 can read back stale values
//!   right after a write). A due check also polls (and counts as the safety
//!   poll): the check rides on the poll's block read
//!   ([`crate::tunnel::service`]), so idle adapters cost one AUX read per
//!   [`IRQ_CHECK_MS`]. An adapter that lost its state raises no DP IRQ, so
//!   the check is what re-arms it; after an RM hotplug event or a system
//!   resume ([`Pump::check_now`]), the moments an adapter is known to lose
//!   it, the next run checks at once.
//! - Rescan (connected displays, EDID) every [`RESCAN_MS`], at once after
//!   [`Pump::request_scan`] or [`Pump::check_now`], or sooner if
//!   [`Pump::scan_by`] asks.
//! - A transmit without a result after [`TX_TIMEOUT_MS`] fails
//!   ([`AdapterClock::tx_expired`]).
//! - For [`SETTLE_MS`] after the display came back or the system resumed, a
//!   transmit after a broadcast of ours waits [`BROADCAST_GAP_MS`] from its
//!   result ([`AdapterClock::tx_hold_ms`]).
//!
//! One pump serves all adapters (as the daemon's single loop does). Usage, from
//! one work item that is never run concurrently with itself:
//!
//! ```ignore
//! let act = Activity { any_enabled, tx_poll_from };  // over all adapters
//! let due = pump.begin(now, act, irq_gpus != 0);
//! if due.scan { /* rescan displays */ }
//! let irqs = take(&mut irq_gpus);                // only in a run that polls
//! let mut found = false;
//! for a in enabled adapters {
//!     if due.poll && (!due.irq_only || irqs names a's GPU) {
//!         let ev = tunnel::service(aux, &mut a.block, &a.ctl, due.check && a.clock.check_due(now));
//!         /* deliver ev.rx(); if ev.tx != None and a.clock.tx_result(now): tx_done */
//!         found |= ev.any();
//!     }
//!     if a.clock.tx_expired(now) { a.clock.tx_end(); /* tx_done(TX_ERROR) */ }
//! }
//! if due.poll && pump.polled(found) == Verdict::Polling { /* log it */ }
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

/// Poll interval while a transmit is pending, or without DP IRQ events.
pub(crate) const POLL_MS: u64 = 20;
/// Safety poll and state check interval while DP IRQ events are armed: one
/// AUX read per enabled adapter every 5 s. DP IRQs wake the pump at once; an
/// RM hotplug event or a resume brings the check forward ([`Pump::check_now`]).
pub(crate) const IRQ_CHECK_MS: u64 = 5000;
/// Delay from a DP IRQ to the run that polls for it: RM delivers each IRQ
/// twice about 1 ms apart (F16), and both should land in one run.
pub(crate) const IRQ_COALESCE_MS: u64 = 2;
/// Consecutive unannounced adapter events before falling back to [`POLL_MS`].
pub(crate) const IRQ_MAX_MISSES: u32 = 3;
/// Re-arm check interval without DP IRQ events
/// ([`crate::tunnel::ensure_state`]), and how long an adapter's state must
/// have been stable before it is checked ([`AdapterClock::check_due`]).
pub(crate) const STATE_CHECK_MS: u64 = 1000;
/// Rescan interval (hotplug, EDID changes).
pub(crate) const RESCAN_MS: u64 = 5000;
/// The adapter never reported a TX result; under the CEC framework's own
/// 2.1 s transmit timeout.
pub(crate) const TX_TIMEOUT_MS: u64 = 2000;
/// A CEC byte on the wire: 10 bits of 2.4 ms.
const TX_BYTE_MS: u64 = 24;
/// A transmit's time besides its bytes: the signal-free time the adapter waits
/// and the start bit (the CH7218 reports an acknowledged frame of `n` bytes
/// about 16 + 24 `n` ms after the `SEND` write), and a margin for its IRQ.
const TX_OVERHEAD_MS: u64 = 20;

/// How long after a display came back, or the system resumed, transmits are
/// spaced ([`AdapterClock::tx_hold_ms`]). The CH7218 loses a transmit written
/// right after a broadcast's result in this time, with no result ever: every
/// such loss logged started 1.0 to 2.7 s after, most of them 1.0 to 1.3 s.
pub(crate) const SETTLE_MS: u64 = 3000;
/// The gap that spacing leaves after a broadcast's result: the signal-free time
/// before the same initiator's next frame, 7 bits of 2.4 ms (HDMI CEC), rounded
/// up by one more for the clock's whole milliseconds.
pub(crate) const BROADCAST_GAP_MS: u64 = 18;

/// How long after its start a transmit of `len` bytes is polled for the first
/// time: once an acknowledged frame should be done. A frame nobody acknowledges
/// ends sooner, after its first byte.
pub(crate) const fn tx_first_poll_ms(len: usize) -> u64 {
    TX_OVERHEAD_MS + TX_BYTE_MS * len as u64
}

/// What the adapters are doing, summarised over all of them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Activity {
    /// At least one adapter has tunneling enabled.
    pub(crate) any_enabled: bool,
    /// When the first poll for a pending transmit of an enabled adapter is due,
    /// the earliest of them, if any is pending
    /// ([`AdapterClock::tx_poll_from`]).
    pub(crate) tx_poll_from: Option<u64>,
}

/// What to do in this run of the pump, in this order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Due {
    /// Rescan displays.
    pub(crate) scan: bool,
    /// [`crate::tunnel::service`] the enabled adapters (with `irq_only`, those
    /// of the GPUs the IRQs named), then call [`Pump::polled`].
    pub(crate) poll: bool,
    /// Compare the state of every polled adapter whose
    /// [`AdapterClock::check_due`] holds; implies `poll`.
    pub(crate) check: bool,
    /// Only an IRQ asked for this poll: it covers the adapters of the GPUs the
    /// IRQs named.
    pub(crate) irq_only: bool,
}

/// What [`Pump::polled`] concluded; log `Polling`, once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Fine,
    /// IRQs don't arrive at all: poll every [`POLL_MS`] from now on.
    Polling,
}

/// The pump's scheduler. All times are milliseconds of one monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pump {
    irq_mode: bool,
    irq_misses: u32,
    next_scan: u64,
    /// Start of the last run that polled; `None` before the first.
    last_poll: Option<u64>,
    /// Start of the last run the check was due in; `None` before the first.
    last_check: Option<u64>,
    // Inputs of the last begin() that polled, for polled().
    step_irq: bool,
    step_tx: bool,
}

impl Pump {
    /// `events_armed`: the DP IRQ notification could be armed on every GPU
    /// (F16). The first [`Pump::begin`] scans, polls and checks.
    pub(crate) const fn new(events_armed: bool) -> Self {
        Pump {
            irq_mode: events_armed,
            irq_misses: 0,
            next_scan: 0,
            last_poll: None,
            last_check: None,
            step_irq: false,
            step_tx: false,
        }
    }

    /// Whether the pump still relies on DP IRQ events (false once it fell back
    /// to polling every [`POLL_MS`]).
    pub(crate) const fn irq_mode(&self) -> bool {
        self.irq_mode
    }

    /// Rescan at the next [`Pump::begin`] (a rescan the daemon asks for).
    pub(crate) fn request_scan(&mut self) {
        self.next_scan = 0;
    }

    /// An RM hotplug event or a system resume: the next [`Pump::begin`] scans,
    /// polls and checks, and the timed polls and checks count from it. The IRQ
    /// mode and the miss count stay: neither says anything about the IRQ path.
    pub(crate) fn check_now(&mut self) {
        self.next_scan = 0;
        self.last_check = None;
        self.last_poll = None;
    }

    /// The next state check: every [`IRQ_CHECK_MS`] with DP IRQ events, every
    /// [`STATE_CHECK_MS`] without.
    fn check_at(&self) -> u64 {
        let every = if self.irq_mode { IRQ_CHECK_MS } else { STATE_CHECK_MS };
        self.last_check.map_or(0, |t| t + every)
    }

    /// Rescan at `at` (absolute ms) at the latest: a missing display's
    /// unregister deadline. Call it after [`Pump::begin`] in a run that
    /// scanned, which sets the regular rescan.
    pub(crate) fn scan_by(&mut self, at: u64) {
        self.next_scan = self.next_scan.min(at);
    }

    /// The next timed poll: the safety poll, or the next one every [`POLL_MS`]
    /// without events.
    fn poll_at(&self) -> u64 {
        let every = if self.irq_mode { IRQ_CHECK_MS } else { POLL_MS };
        self.last_poll.map_or(0, |t| t + every)
    }

    /// The next poll for a pending transmit: at its first poll time, then
    /// every [`POLL_MS`]; at the earliest [`POLL_MS`] after any other poll.
    fn tx_poll_at(&self, act: Activity) -> Option<u64> {
        act.tx_poll_from.map(|t| t.max(self.last_poll.map_or(0, |p| p + POLL_MS)))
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
        let check = now >= self.check_at();
        if check {
            due.check = act.any_enabled;
            self.last_check = Some(now);
        }
        let timer = check || now >= self.poll_at() || self.tx_poll_at(act).is_some_and(|t| now >= t);
        if (timer || irq) && act.any_enabled {
            due.poll = true;
            due.irq_only = !timer;
            self.last_poll = Some(now);
            self.step_irq = irq;
            self.step_tx = act.tx_poll_from.is_some();
        }
        due
    }

    /// Report the poll [`Pump::begin`] asked for. `found`: some adapter had an
    /// event ([`crate::tunnel::Event::any`]). The daemon's one thread records
    /// IRQs only between runs, so none can have arrived since `begin`.
    pub(crate) fn polled(&mut self, found: bool) -> Verdict {
        if !found || !self.irq_mode {
            return Verdict::Fine;
        }
        if !self.step_irq && !self.step_tx {
            // A safety poll found events no IRQ announced.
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
            wake = wake.min(self.poll_at()).min(self.check_at());
            if let Some(t) = self.tx_poll_at(act) {
                wake = wake.min(t);
            }
        }
        wake.max(now)
    }
}

/// A pending transmit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Tx {
    since: u64,
    /// When it is first polled for ([`tx_first_poll_ms`]).
    poll_from: u64,
    broadcast: bool,
}

/// Per-adapter timing: the pending transmit, the last state write and the spacing of transmits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AdapterClock {
    tx: Option<Tx>,
    state_changed: u64,
    /// The last transmit was a broadcast whose result came at this time.
    broadcast_done: Option<u64>,
    /// Transmits are spaced until then ([`SETTLE_MS`]).
    settling_until: u64,
}

impl AdapterClock {
    /// A transmit of the CEC frame `msg` started at `now`.
    pub(crate) fn tx_begin(&mut self, now: u64, msg: &[u8]) {
        let broadcast = msg.first().is_some_and(|b| b & 0x0f == 0x0f);
        self.tx = Some(Tx { since: now, poll_from: now + tx_first_poll_ms(msg.len()), broadcast });
        self.broadcast_done = None;
    }

    /// The adapter reported the pending transmit's result, read by `now`.
    /// Returns whether one was pending, i.e. whether to report it.
    pub(crate) fn tx_result(&mut self, now: u64) -> bool {
        let Some(tx) = self.tx.take() else {
            return false;
        };
        self.broadcast_done = tx.broadcast.then_some(now);
        true
    }

    /// The display came back, or the system resumed, at `now`.
    pub(crate) fn settle(&mut self, now: u64) {
        self.settling_until = now + SETTLE_MS;
    }

    /// How long a transmit asked for at `now` has to wait first; mostly 0
    /// ([`SETTLE_MS`], [`BROADCAST_GAP_MS`]).
    pub(crate) fn tx_hold_ms(&self, now: u64) -> u64 {
        match self.broadcast_done {
            Some(t) if now < self.settling_until => (t + BROADCAST_GAP_MS).saturating_sub(now),
            _ => 0,
        }
    }

    /// The pending transmit ended without a result from the adapter (timeout,
    /// superseded, or tunneling disabled). Returns whether one was pending,
    /// i.e. whether to report a failure.
    pub(crate) fn tx_end(&mut self) -> bool {
        self.tx.take().is_some()
    }

    /// When the pending transmit is first polled for, if one is pending.
    pub(crate) fn tx_poll_from(&self) -> Option<u64> {
        self.tx.map(|t| t.poll_from)
    }

    /// The pending transmit has had no result for more than [`TX_TIMEOUT_MS`].
    pub(crate) fn tx_expired(&self, now: u64) -> bool {
        self.tx.is_some_and(|t| now.saturating_sub(t.since) > TX_TIMEOUT_MS)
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
