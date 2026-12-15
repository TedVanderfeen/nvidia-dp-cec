// SPDX-License-Identifier: MIT
//! The pump's timing rules (src/service.c, tracker D17).

use crate::logic::pump::*;

const IDLE: Activity = Activity { any_enabled: false, any_tx: false };
const ON: Activity = Activity { any_enabled: true, any_tx: false };
const TX: Activity = Activity { any_enabled: true, any_tx: true };

fn due(scan: bool, poll: bool, check: bool) -> Due {
    Due { scan, poll, check }
}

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
    assert!(p.begin(1000, ON, false).poll);
    assert!(!p.polled(false, false));
    assert_eq!(p.next_wake(1000, ON), 2000);
}

#[test]
fn irq_polls_at_once_and_pushes_the_safety_poll() {
    let mut p = started(ON);
    assert_eq!(p.begin(300, ON, true), due(false, true, false));
    assert!(!p.polled(true, false));
    assert!(!p.begin(1000, ON, false).poll);
    assert!(p.begin(1300, ON, false).poll);
}

#[test]
fn poll_every_20ms_while_a_transmit_is_pending() {
    let mut p = started(ON);
    assert_eq!(p.next_wake(10, TX), 10 + POLL_MS);
    for t in [30, 50, 70] {
        assert!(p.begin(t, TX, false).poll);
        assert!(!p.polled(true, false)); // TX results are expected, not IRQ misses
        assert_eq!(p.next_wake(t, TX), t + POLL_MS);
    }
    assert!(p.irq_mode());
    // transmit done: back to the safety poll, counted from the last poll (the
    // state check at 1000 comes first)
    assert_eq!(p.next_wake(70, ON), STATE_CHECK_MS);
    assert_eq!(p.begin(1000, ON, false), due(false, false, true));
    assert_eq!(p.next_wake(1000, ON), 70 + IRQ_SAFETY_MS);
}

#[test]
fn poll_every_20ms_without_events() {
    let mut p = Pump::new(false);
    assert!(!p.irq_mode());
    p.begin(0, ON, false);
    for t in (20..200).step_by(20) {
        assert_eq!(p.next_wake(t - 20, ON), t);
        assert!(p.begin(t, ON, false).poll);
        assert!(!p.polled(true, false));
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
    assert!(!p.polled(true, true));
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
fn three_unannounced_events_fall_back_to_polling() {
    let mut p = started(ON);
    for (i, t) in [1000, 2000, 3000].into_iter().enumerate() {
        assert!(p.begin(t, ON, false).poll);
        assert_eq!(p.polled(true, false), i == 2, "miss {}", i + 1);
    }
    assert!(!p.irq_mode());
    assert_eq!(p.next_wake(3000, ON), 3000 + POLL_MS);
    assert!(p.begin(3020, ON, false).poll);
    // no way back, and later misses don't report again
    assert!(!p.polled(true, false));
    assert!(!p.irq_mode());
}

#[test]
fn a_late_irq_is_not_a_miss() {
    let mut p = started(ON);
    for t in [1000, 2000, 3000, 4000] {
        assert!(p.begin(t, ON, false).poll);
        assert!(!p.polled(true, true));
    }
    assert!(p.irq_mode());
}

#[test]
fn safety_polls_without_events_are_not_misses() {
    let mut p = started(ON);
    for t in [1000, 2000, 3000, 4000] {
        assert!(p.begin(t, ON, false).poll);
        assert!(!p.polled(false, false));
    }
    assert!(p.irq_mode());
}

#[test]
fn announced_event_resets_the_miss_counter() {
    let mut p = started(ON);
    for t in [1000, 2000] {
        p.begin(t, ON, false);
        p.polled(true, false);
    }
    p.begin(2100, ON, true);
    assert!(!p.polled(true, false));
    for t in [3100, 4100] {
        p.begin(t, ON, false);
        assert!(!p.polled(true, false));
    }
    assert!(p.irq_mode());
    p.begin(5100, ON, false);
    assert!(p.polled(true, false));
}

#[test]
fn irq_without_event_keeps_the_miss_count() {
    // As the helper: only an IRQ poll that finds something resets the count.
    let mut p = started(ON);
    for t in [1000, 2000] {
        p.begin(t, ON, false);
        p.polled(true, false);
    }
    p.begin(2100, ON, true);
    assert!(!p.polled(false, false));
    p.begin(3100, ON, false);
    assert!(p.polled(true, false));
}

#[test]
fn state_check_every_second() {
    let mut p = started(ON);
    assert!(!p.begin(999, ON, false).check);
    assert!(p.begin(1000, ON, false).check);
    assert!(!p.begin(1500, ON, false).check);
    assert!(p.begin(2000, ON, false).check);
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
    // safety poll and state check both at 1000
    assert_eq!(p.next_wake(0, ON), 1000);
    p.begin(400, ON, true); // poll moves to 1400, check stays at 1000
    assert_eq!(p.next_wake(400, ON), 1000);
    p.begin(1000, ON, false); // check moves to 2000
    assert_eq!(p.next_wake(1000, ON), 1400);
    // a past deadline means now
    assert_eq!(p.next_wake(1500, ON), 1500);
    // rescan before anything else
    p.begin(4990, ON, false);
    assert_eq!(p.next_wake(4990, ON), 5000);
}

#[test]
fn transmit_timeout_after_two_seconds() {
    let mut c = AdapterClock::default();
    assert!(!c.tx_pending() && !c.tx_expired(10_000));
    c.tx_begin(100);
    assert!(c.tx_pending());
    assert!(!c.tx_expired(100 + TX_TIMEOUT_MS));
    assert!(c.tx_expired(101 + TX_TIMEOUT_MS));
    assert!(c.tx_end());
    assert!(!c.tx_end());
    assert!(!c.tx_expired(10_000));
}
