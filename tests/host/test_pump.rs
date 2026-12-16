// SPDX-License-Identifier: GPL-2.0-or-later
//! The pump's timing rules (`shared/pump.rs`, tracker D17; review E3a, E4a, E4b), the run after a
//! system resume, and the IRQ log per GPU (design §5.2, §9).

use crate::shared::pump::*;

const IDLE: Activity = Activity { any_enabled: false, tx_since: None, written: 0 };
const ON: Activity = Activity { any_enabled: true, tx_since: None, written: 0 };

/// Enabled, with a transmit pending since `t`.
const fn tx(t: u64) -> Activity {
    Activity { any_enabled: true, tx_since: Some(t), written: 0 }
}

fn due(scan: bool, poll: bool, check: bool) -> Due {
    Due { scan, poll, check, irq_only: false }
}

/// A poll only an IRQ asked for.
const IRQ_POLL: Due = Due { scan: false, poll: true, check: false, irq_only: true };

/// An event-mode pump right after its first run at t=0.
fn started(act: Activity) -> Pump {
    let mut p = Pump::new(true);
    assert_eq!(p.begin(0, act, false), due(true, act.any_enabled, act.any_enabled));
    p
}

#[test]
fn first_run_does_everything() {
    let mut p = Pump::new(true);
    assert_eq!(p.next_wake(0, ON), 0);
    assert_eq!(p.begin(0, ON, false), due(true, true, true));
    let mut p = Pump::new(false);
    assert_eq!(p.begin(7, ON, false), due(true, true, true));
}

#[test]
fn events_armed_safety_poll_every_second() {
    let mut p = started(ON);
    assert_eq!(p.next_wake(0, ON), IRQ_SAFETY_MS);
    assert!(!p.begin(500, ON, false).poll);
    assert!(!p.begin(999, ON, false).poll);
    assert_eq!(p.begin(1000, ON, false), due(false, true, true));
    assert_eq!(p.polled(false, false, false), Verdict::Fine);
    assert_eq!(p.next_wake(1000, ON), 2000);
}

#[test]
fn idle_is_one_poll_per_second_even_after_an_irq() {
    // The state check rides on the safety poll; an IRQ poll must not pull the
    // two timers apart (2 reads/s).
    let mut p = started(ON);
    assert_eq!(p.begin(300, ON, true), IRQ_POLL);
    assert_eq!(p.next_wake(300, ON), STATE_CHECK_MS);
    let mut polls = 0;
    let mut t = 300;
    while t < 5000 {
        t = p.next_wake(t, ON);
        let d = p.begin(t, ON, false);
        assert!(d.poll && d.check, "at {t}: {d:?}");
        polls += 1;
    }
    assert_eq!(polls, 5); // 1000, 2000, 3000, 4000, 5000
}

#[test]
fn irq_polls_at_once() {
    let mut p = started(ON);
    assert_eq!(p.begin(300, ON, true), IRQ_POLL);
    assert_eq!(p.polled(true, false, false), Verdict::Fine);
    // the check (and with it the safety poll) stays at 1000
    assert_eq!(p.begin(1000, ON, false), due(false, true, true));
}

#[test]
fn transmit_wake_polls_nothing_before_poll_ms() {
    // E3a: the transmit callback runs the pump at once; no AUX before the
    // frame can have left the wire.
    let mut p = started(ON);
    assert_eq!(p.begin(500, tx(500), false), Due::default());
    assert_eq!(p.next_wake(500, tx(500)), 500 + POLL_MS);
    for t in [520, 540, 560] {
        assert_eq!(p.begin(t, tx(500), false), due(false, true, false));
        // TX results are expected, not IRQ misses
        assert_eq!(p.polled(true, false, false), Verdict::Fine);
        assert_eq!(p.next_wake(t, tx(500)), t + POLL_MS);
    }
    assert!(p.irq_mode());
    // transmit done: the state check (and safety poll) at 1000 comes next
    assert_eq!(p.next_wake(560, ON), STATE_CHECK_MS);
}

#[test]
fn irq_during_a_transmit_polls_at_once_and_restarts_the_tx_interval() {
    let mut p = started(ON);
    assert_eq!(p.begin(500, tx(500), false), Due::default());
    assert_eq!(p.begin(510, tx(500), true), IRQ_POLL);
    assert_eq!(p.next_wake(510, tx(500)), 510 + POLL_MS);
    assert!(!p.begin(520, tx(500), false).poll);
    assert!(p.begin(530, tx(500), false).poll);
}

#[test]
fn poll_every_20ms_without_events() {
    let mut p = Pump::new(false);
    assert!(!p.irq_mode());
    p.begin(0, ON, false);
    for t in (20..200).step_by(20) {
        assert_eq!(p.next_wake(t - 20, ON), t);
        // a callback's run in between polls nothing
        assert!(!p.begin(t - 10, ON, true).poll);
        assert!(p.begin(t, ON, false).poll);
        assert_eq!(p.polled(true, false, false), Verdict::Fine);
    }
}

#[test]
fn gpu_without_events_after_start_switches_to_polling() {
    // Started with events (no GPU yet); a GPU without DP IRQ events appears.
    let mut p = started(ON);
    assert_eq!(p.next_wake(0, ON), IRQ_SAFETY_MS);
    p.events_unavailable();
    assert!(!p.irq_mode());
    assert_eq!(p.next_wake(0, ON), POLL_MS);
    assert!(p.begin(POLL_MS, ON, false).poll);
    // IRQs no longer matter, and polling stays on.
    assert_eq!(p.polled(true, false, true), Verdict::Fine);
    assert_eq!(p.next_wake(POLL_MS, ON), 2 * POLL_MS);
}

#[test]
fn nothing_enabled_nothing_polled() {
    let mut p = started(IDLE);
    assert_eq!(p.next_wake(0, IDLE), RESCAN_MS);
    assert_eq!(p.begin(1000, IDLE, true), due(false, false, false));
    let mut p = Pump::new(false);
    p.begin(0, IDLE, false);
    assert_eq!(p.next_wake(0, IDLE), RESCAN_MS);
    assert!(!p.begin(20, IDLE, false).poll);
}

#[test]
fn resume_scans_polls_and_checks_at_once() {
    let mut p = started(ON);
    assert_eq!(p.begin(500, ON, false), Due::default());
    p.on_resume();
    assert_eq!(p.next_wake(501, ON), 501);
    assert_eq!(p.begin(501, ON, false), due(true, true, true));
    // The timed poll, the check and the scan count from the resume.
    assert_eq!(p.next_wake(501, ON), 501 + IRQ_SAFETY_MS);
    assert_eq!(p.next_wake(501, IDLE), 501 + RESCAN_MS);
    // Nothing enabled: the resume run scans only.
    let mut p = started(IDLE);
    p.on_resume();
    assert_eq!(p.begin(700, IDLE, false), due(true, false, false));
}

#[test]
fn resume_keeps_the_irq_counts_and_mode() {
    // Two safety polls found unannounced events; a resume does not reset that count.
    let mut p = started(ON);
    for t in [1000, 2000] {
        assert!(p.begin(t, ON, false).poll);
        assert_eq!(p.polled(true, false, false), Verdict::Fine);
    }
    p.on_resume();
    assert_eq!(p.begin(2500, ON, false), due(true, true, true));
    assert_eq!(p.polled(true, false, false), Verdict::Polling);
    // Fallen back to polling: a resume does not bring the events back.
    p.on_resume();
    p.begin(2600, ON, false);
    assert!(!p.irq_mode());
    assert_eq!(p.next_wake(2600, ON), 2600 + POLL_MS);
}

#[test]
fn three_unannounced_events_fall_back_to_polling() {
    let mut p = started(ON);
    for (i, t) in [1000, 2000, 3000].into_iter().enumerate() {
        assert!(p.begin(t, ON, false).poll);
        let want = if i == 2 { Verdict::Polling } else { Verdict::Fine };
        assert_eq!(p.polled(true, false, false), want, "miss {}", i + 1);
    }
    assert!(!p.irq_mode());
    assert_eq!(p.next_wake(3000, ON), 3000 + POLL_MS);
    assert!(p.begin(3020, ON, false).poll);
    // no way back, and later misses don't report again
    assert_eq!(p.polled(true, false, false), Verdict::Fine);
    assert!(!p.irq_mode());
}

#[test]
fn a_late_irq_is_not_a_miss() {
    let mut p = started(ON);
    for t in [1000, 2000, 3000, 4000] {
        assert!(p.begin(t, ON, false).poll);
        assert_eq!(p.polled(true, false, true), Verdict::Fine);
    }
    assert!(p.irq_mode());
}

#[test]
fn safety_polls_without_events_are_not_misses() {
    let mut p = started(ON);
    for t in [1000, 2000, 3000, 4000] {
        assert!(p.begin(t, ON, false).poll);
        assert_eq!(p.polled(false, false, false), Verdict::Fine);
    }
    assert!(p.irq_mode());
}

#[test]
fn announced_event_resets_the_miss_counter() {
    let mut p = started(ON);
    for t in [1000, 2000] {
        p.begin(t, ON, false);
        p.polled(true, false, false);
    }
    p.begin(2100, ON, true);
    assert_eq!(p.polled(true, false, false), Verdict::Fine);
    for t in [3000, 4000] {
        p.begin(t, ON, false);
        assert_eq!(p.polled(true, false, false), Verdict::Fine);
    }
    assert!(p.irq_mode());
    p.begin(5000, ON, false);
    assert_eq!(p.polled(true, false, false), Verdict::Polling);
}

#[test]
fn irq_without_event_keeps_the_miss_count() {
    // Only an IRQ poll that finds something resets the count.
    let mut p = started(ON);
    for t in [1000, 2000] {
        p.begin(t, ON, false);
        p.polled(true, false, false);
    }
    p.begin(2100, ON, true);
    assert_eq!(p.polled(false, false, false), Verdict::Fine);
    p.begin(3000, ON, false);
    assert_eq!(p.polled(true, false, false), Verdict::Polling);
}

#[test]
fn state_check_every_second_and_always_with_a_poll() {
    let mut p = started(ON);
    assert!(!p.begin(999, ON, false).check);
    assert_eq!(p.begin(1000, ON, false), due(false, true, true));
    assert!(!p.begin(1500, ON, false).check);
    assert_eq!(p.begin(2000, ON, false), due(false, true, true));
    // an IRQ poll is no state check
    assert!(!p.begin(2100, ON, true).check);
    // deadline counts even in polling mode
    let mut p = Pump::new(false);
    p.begin(0, ON, false);
    assert!(!p.begin(980, ON, false).check);
    assert!(p.begin(1000, ON, false).check);
}

#[test]
fn state_check_waits_for_stable_state() {
    let mut c = AdapterClock::default();
    assert!(c.check_due(STATE_CHECK_MS));
    c.state_written(5000);
    assert!(!c.check_due(5000));
    assert!(!c.check_due(5999));
    assert!(c.check_due(6000));
    // a clock behind the write (should not happen) is not due
    assert!(!c.check_due(4000));
}

#[test]
fn rescan_every_five_seconds_or_on_request() {
    let mut p = started(IDLE);
    assert!(!p.begin(4999, IDLE, false).scan);
    assert!(p.begin(5000, IDLE, false).scan);
    assert_eq!(p.next_wake(5000, IDLE), 10_000);
    p.request_scan();
    assert_eq!(p.next_wake(6000, IDLE), 6000);
    assert!(p.begin(6000, IDLE, false).scan);
    assert_eq!(p.next_wake(6000, IDLE), 11_000);
}

#[test]
fn scan_by_brings_the_rescan_forward_only() {
    let mut p = started(IDLE);
    p.scan_by(500);
    assert_eq!(p.next_wake(0, IDLE), 500);
    assert!(!p.begin(499, IDLE, false).scan);
    assert!(p.begin(500, IDLE, false).scan);
    // A later deadline than the regular rescan does not delay it.
    p.scan_by(20_000);
    assert_eq!(p.next_wake(500, IDLE), 5500);
    // Nothing asked again: back to the regular rescan.
    assert!(p.begin(5500, IDLE, false).scan);
    assert_eq!(p.next_wake(5500, IDLE), 10_500);
}

#[test]
fn next_wake_takes_the_earliest_deadline() {
    let mut p = started(ON);
    assert_eq!(p.next_wake(0, ON), 1000);
    p.begin(400, ON, true);
    assert_eq!(p.next_wake(400, ON), 1000);
    // a pending transmit comes first
    assert_eq!(p.next_wake(400, tx(395)), 420);
    // a past deadline means now
    assert_eq!(p.next_wake(1500, ON), 1500);
    // rescan before anything else
    p.begin(4990, ON, false);
    assert_eq!(p.next_wake(4990, ON), 5000);
}

/// The times of the timed polls (each with a check) from `from` up to `to`, waking at
/// [`Pump::next_wake`] with `act`.
fn timed_polls(p: &mut Pump, act: Activity, from: u64, to: u64) -> Vec<u64> {
    let mut polls = Vec::new();
    let mut t = from;
    loop {
        t = p.next_wake(t, act);
        if t > to {
            return polls;
        }
        let d = p.begin(t, act, false);
        if d.poll {
            assert!(d.check, "at {t}: {d:?}");
            assert_eq!(p.polled(false, false, false), Verdict::Fine);
            polls.push(t);
        }
        t += 1;
    }
}

#[test]
fn idle_after_the_active_window_checks_every_five_seconds() {
    // The start is activity: 1 s checks until ACTIVE_MS, then IDLE_CHECK_MS.
    let mut p = started(ON);
    assert_eq!(
        timed_polls(&mut p, ON, 0, 30_000),
        [1000, 2000, 3000, 4000, 5000, 6000, 7000, 8000, 9000, 14_000, 19_000, 24_000, 29_000]
    );
    // without DP IRQ events nothing changes: a check every second, a poll every POLL_MS
    let mut p = Pump::new(false);
    p.begin(0, ON, false);
    let mut checks = 0;
    for t in (POLL_MS..=30_000).step_by(POLL_MS as usize) {
        assert_eq!(p.next_wake(t - POLL_MS, ON), t);
        let d = p.begin(t, ON, false);
        assert!(d.poll);
        checks += u32::from(d.check);
    }
    assert_eq!(checks, 30);
}

/// An event-mode pump idle since its start, its last check at 9000 (the next at 14_000).
fn idle() -> Pump {
    let mut p = started(ON);
    assert_eq!(timed_polls(&mut p, ON, 0, 10_000).last(), Some(&9000));
    assert_eq!(p.next_wake(10_000, ON), 14_000);
    p
}

#[test]
fn an_irq_polls_at_once_and_makes_the_pump_active() {
    let mut p = idle();
    // the IRQ's own poll is at once; the first check of the window a second later
    assert_eq!(p.begin(11_500, ON, true), IRQ_POLL);
    assert_eq!(p.polled(false, false, false), Verdict::Fine);
    // active until 21_500, idle after
    assert_eq!(
        timed_polls(&mut p, ON, 11_500, 32_000),
        [12_500, 13_500, 14_500, 15_500, 16_500, 17_500, 18_500, 19_500, 20_500, 25_500, 30_500]
    );
}

#[test]
fn a_transmit_makes_the_pump_active() {
    let mut p = idle();
    // E3a holds: nothing before the first transmit poll, which is no check
    assert_eq!(p.begin(11_000, tx(11_000), false), Due::default());
    assert_eq!(p.next_wake(11_000, tx(11_000)), 11_000 + POLL_MS);
    assert_eq!(p.begin(11_020, tx(11_000), false), due(false, true, false));
    assert_eq!(p.polled(true, false, false), Verdict::Fine);
    // done: 1 s checks from a second after the transmit to ACTIVE_MS after its result
    assert_eq!(timed_polls(&mut p, ON, 11_020, 27_000), [12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 26].map(|s| s * 1000));
}

#[test]
fn a_received_frame_makes_the_pump_active() {
    // A safety poll at 14_000 finds a frame no IRQ announced (one miss).
    let mut p = idle();
    assert_eq!(p.begin(14_000, ON, false), due(false, true, true));
    assert_eq!(p.polled(true, false, false), Verdict::Fine);
    assert_eq!(timed_polls(&mut p, ON, 14_000, 20_000), [15, 16, 17, 18, 19, 20].map(|s| s * 1000));
    // without one it stays idle
    let mut p = idle();
    p.begin(14_000, ON, false);
    assert_eq!(p.polled(false, false, false), Verdict::Fine);
    assert_eq!(timed_polls(&mut p, ON, 14_000, 20_000), [19_000]);
}

#[test]
fn an_aux_error_or_a_state_write_makes_the_pump_active() {
    // An AUX error or a re-arm the engine saw in the poll at 14_000.
    let mut p = idle();
    p.begin(14_000, ON, false);
    p.polled(false, false, false);
    p.active(14_000);
    assert_eq!(timed_polls(&mut p, ON, 14_000, 30_000), [15_000, 16_000, 17_000, 18_000, 19_000, 20_000, 21_000, 22_000, 23_000, 28_000]);
    // A state write at 12_000 (an enable or logical address request): 1 s checks from 13_000.
    let mut p = idle();
    let written = Activity { written: 12_000, ..ON };
    assert_eq!(p.next_wake(12_000, ON), 14_000);
    assert_eq!(p.next_wake(12_000, written), 13_000);
    assert_eq!(p.begin(12_000, written, false), Due::default());
    assert_eq!(timed_polls(&mut p, written, 12_000, 27_000), [13, 14, 15, 16, 17, 18, 19, 20, 21, 26].map(|s| s * 1000));
}

#[test]
fn transmit_timeout_after_two_seconds() {
    let mut c = AdapterClock::default();
    assert!(c.tx_since().is_none() && !c.tx_expired(10_000));
    c.tx_begin(100);
    assert_eq!(c.tx_since(), Some(100));
    assert!(!c.tx_expired(100 + TX_TIMEOUT_MS));
    assert!(c.tx_expired(101 + TX_TIMEOUT_MS));
    assert!(c.tx_end());
    assert!(!c.tx_end());
    assert!(!c.tx_expired(10_000));
}

// IRQ filter (review E4a). Two adapters, A and B, on one pump.

#[test]
fn irq_polls_only_the_named_adapter() {
    let mut p = started(ON);
    let (mut a, mut b) = (AdapterIrq::default(), AdapterIrq::default());
    let d = p.begin(300, ON, true);
    assert!(p.polls(d, true, &mut a));
    assert!(!p.polls(d, false, &mut b));
    // an id that names no adapter: no AUX at all
    let d = p.begin(400, ON, true);
    assert!(!p.polls(d, false, &mut a) && !p.polls(d, false, &mut b));
    // timed polls cover everyone
    let d = p.begin(1000, ON, false);
    assert!(p.polls(d, false, &mut a) && p.polls(d, false, &mut b));
}

#[test]
fn misrouted_event_turns_the_filter_off_not_irq_mode() {
    let mut p = started(ON);
    let (mut a, mut b) = (AdapterIrq::default(), AdapterIrq::default());
    // B's event raised an IRQ that named A
    let d = p.begin(200, ON, true);
    assert!(p.polls(d, true, &mut a));
    assert!(!p.adapter_polled(true, false, &mut a));
    assert!(!p.polls(d, false, &mut b));
    assert_eq!(p.polled(false, false, false), Verdict::Fine);
    // A gets a real IRQ meanwhile: B stays marked
    let d = p.begin(500, ON, true);
    assert!(p.polls(d, true, &mut a));
    assert!(!p.adapter_polled(true, true, &mut a));
    assert!(!p.polls(d, false, &mut b));
    assert_eq!(p.polled(true, false, false), Verdict::Fine);
    // the safety poll finds B's event
    let d = p.begin(1000, ON, false);
    assert!(p.polls(d, false, &mut a));
    assert!(!p.adapter_polled(false, false, &mut a));
    assert!(p.polls(d, false, &mut b));
    assert!(p.adapter_polled(false, true, &mut b));
    assert_eq!(p.polled(true, true, false), Verdict::FilterOff);
    assert!(p.irq_mode() && !p.irq_filter());
    // every IRQ polls every adapter now
    let d = p.begin(1200, ON, true);
    assert!(p.polls(d, false, &mut b));
    assert!(!p.adapter_polled(false, true, &mut b));
    // and the filter-off poll was no miss: two more unannounced events stay in IRQ mode
    for t in [2000, 3000] {
        p.begin(t, ON, false);
        assert_eq!(p.polled(true, false, false), Verdict::Fine);
    }
    assert!(p.irq_mode());
}

#[test]
fn a_late_irq_keeps_the_filter() {
    let mut p = started(ON);
    let mut b = AdapterIrq::default();
    let d = p.begin(200, ON, true);
    assert!(!p.polls(d, false, &mut b));
    let d = p.begin(1000, ON, false);
    assert!(p.polls(d, false, &mut b));
    assert!(p.adapter_polled(false, true, &mut b));
    assert_eq!(p.polled(true, true, true), Verdict::Fine);
    assert!(p.irq_filter());
}

#[test]
fn announced_or_tx_events_are_not_misrouted() {
    let mut p = started(ON);
    let mut b = AdapterIrq::default();
    let d = p.begin(200, ON, true);
    assert!(!p.polls(d, false, &mut b));
    // B's own IRQ follows
    let d = p.begin(300, ON, true);
    assert!(p.polls(d, true, &mut b));
    assert!(!p.adapter_polled(true, true, &mut b));
    // a transmit poll on a marked adapter: results are expected
    let d = p.begin(400, ON, true);
    assert!(!p.polls(d, false, &mut b));
    let d = p.begin(500, tx(450), false);
    assert!(p.polls(d, false, &mut b));
    assert!(!p.adapter_polled(false, true, &mut b));
    // a safety poll without events clears the mark
    let d = p.begin(600, ON, true);
    assert!(!p.polls(d, false, &mut b));
    let d = p.begin(1000, ON, false);
    assert!(p.polls(d, false, &mut b));
    assert!(!p.adapter_polled(false, false, &mut b));
    let d = p.begin(2000, ON, false);
    assert!(p.polls(d, false, &mut b));
    assert!(!p.adapter_polled(false, true, &mut b));
}

#[test]
fn irq_log_names_displays_per_gpu() {
    let log = IrqLog::new();
    assert!(!log.pending());
    // E4b: the run waits for the duplicate ~1 ms later (F16), but no longer than 2 ms
    let at = log.record(1, 0x200, 1000);
    assert!((1001..=1002).contains(&at), "{at}");
    log.record(1, 0x400, 1001);
    assert!(log.pending());
    let irqs = log.take();
    assert!(!log.pending());
    assert!(irqs.names(1, 0x200) && irqs.names(1, 0x400));
    assert!(!irqs.names(1, 0x100) && !irqs.names(0, 0x200));
    // display id 0: every display of that GPU, and only of that GPU
    log.record(0, 0, 0);
    assert!(log.pending());
    let irqs = log.take();
    assert!(irqs.names(0, 0x100) && irqs.names(0, 0x8000_0000));
    assert!(!irqs.names(5, 0x800) && !irqs.names(1, 0x100));
    // a GPU index beyond the table (the daemon's unknown GPU, usize::MAX): every display
    log.record(usize::MAX, 0, 0);
    let irqs = log.take();
    assert!(irqs.names(0, 0x100) && irqs.names(5, 0x800));
    log.record(1000, 0x100, 0);
    assert!(log.take().names(3, 0x1));
    assert!(!log.take().names(3, 0x1));
}

