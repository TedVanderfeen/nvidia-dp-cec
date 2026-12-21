// SPDX-License-Identifier: GPL-2.0-or-later
//! The pump's timing rules (`daemon/src/pump.rs`, D17; review E3a): the flat 5 s check
//! with DP IRQ events, the check at once after a hotplug event or a resume (design §5.2), the
//! polls while a transmit is pending, and the fallback to polling. Which adapters an IRQ polls is
//! the engine's (`test_engine.rs`).

use crate::pump::*;

const IDLE: Activity = Activity { any_enabled: false, tx_poll_from: None };
const ON: Activity = Activity { any_enabled: true, tx_poll_from: None };
/// The check interval with DP IRQ events.
const C: u64 = IRQ_CHECK_MS;

/// Enabled, with a transmit pending whose first poll is due at `t`.
const fn tx(t: u64) -> Activity {
    Activity { any_enabled: true, tx_poll_from: Some(t) }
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
fn events_armed_safety_poll_and_check_every_five_seconds() {
    assert_eq!(C, 5000);
    let mut p = started(ON);
    assert_eq!(p.next_wake(0, ON), C);
    assert!(!p.begin(1000, ON, false).poll);
    assert!(!p.begin(C - 1, ON, false).poll);
    // the rescan has the same interval
    assert_eq!(p.begin(C, ON, false), due(true, true, true));
    assert_eq!(p.polled(false), Verdict::Fine);
    assert_eq!(p.next_wake(C, ON), 2 * C);
}

#[test]
fn idle_is_one_poll_per_check_even_after_an_irq() {
    // The state check rides on the safety poll; an IRQ poll must not pull the
    // two timers apart (two reads per interval).
    let mut p = started(ON);
    assert_eq!(p.begin(300, ON, true), IRQ_POLL);
    assert_eq!(p.next_wake(300, ON), C);
    let mut polls = Vec::new();
    let mut t = 300;
    while t < 4 * C {
        t = p.next_wake(t, ON);
        let d = p.begin(t, ON, false);
        assert!(d.poll && d.check, "at {t}: {d:?}");
        polls.push(t);
    }
    assert_eq!(polls, [C, 2 * C, 3 * C, 4 * C]);
}

#[test]
fn irq_polls_at_once() {
    let mut p = started(ON);
    assert_eq!(p.begin(300, ON, true), IRQ_POLL);
    assert_eq!(p.polled(true), Verdict::Fine);
    // the check (and with it the safety poll) stays at C
    assert_eq!(p.next_wake(300, ON), C);
    assert_eq!(p.begin(C, ON, false), due(true, true, true));
}

#[test]
fn a_transmit_is_polled_from_its_first_poll_time_then_every_20ms() {
    // E3a: the transmit callback runs the pump at once; no AUX before the
    // frame can have left the wire.
    let mut p = started(ON);
    assert_eq!(p.begin(500, tx(568), false), Due::default());
    assert_eq!(p.next_wake(500, tx(568)), 568);
    assert!(!p.begin(567, tx(568), false).poll);
    for t in [568, 588, 608] {
        assert_eq!(p.begin(t, tx(568), false), due(false, true, false));
        // TX results are expected, not IRQ misses
        assert_eq!(p.polled(true), Verdict::Fine);
        assert_eq!(p.next_wake(t, tx(568)), t + POLL_MS);
    }
    assert!(p.irq_mode());
    // transmit done: the state check at C comes next; the transmit's polls don't move it
    assert_eq!(p.next_wake(608, ON), C);
    assert_eq!(p.begin(C, ON, false), due(true, true, true));
}

#[test]
fn the_first_poll_time_follows_the_frame_length() {
    // 20 ms and 24 ms per byte: poll, opcode only, <User Control Pressed>, the longest frame
    assert_eq!([1, 2, 3, 16].map(tx_first_poll_ms), [44, 68, 92, 404]);
    let mut c = AdapterClock::default();
    c.tx_begin(100, &[0x04, 0x44, 0x0d]);
    assert_eq!(c.tx_poll_from(), Some(192));
}

/// A clock settling since 1000 whose transmit of `msg` got its result at `done`.
fn sent(msg: &[u8], done: u64) -> AdapterClock {
    let mut c = AdapterClock::default();
    c.settle(1000);
    c.tx_begin(done - 100, msg);
    assert!(c.tx_result(done));
    c
}

#[test]
fn a_transmit_right_after_a_broadcast_waits_out_the_gap_while_settling() {
    let c = sent(&[0x4f, 0x85], 2000);
    assert_eq!([2000, 2001, 2017, 2018, 2500].map(|now| c.tx_hold_ms(now)), [18, 17, 1, 0, 0]);
    // the next frame, not a broadcast, ends the spacing
    let mut c = c;
    c.tx_begin(2018, &[0x45, 0x7d]);
    assert_eq!(c.tx_hold_ms(2018), 0);
    assert!(c.tx_result(2019));
    assert_eq!(c.tx_hold_ms(2019), 0);
}

#[test]
fn nothing_waits_after_a_directed_frame_or_once_settled() {
    assert_eq!(sent(&[0x40, 0x04], 2000).tx_hold_ms(2000), 0);
    // the last held transmit is asked for before 1000 + SETTLE_MS
    assert_eq!(sent(&[0x4f, 0x85], 3999).tx_hold_ms(3999), 18);
    assert_eq!(sent(&[0x4f, 0x85], 4000).tx_hold_ms(4000), 0);
    // a broadcast without a result (superseded, timed out) leaves nothing to wait for
    let mut c = AdapterClock::default();
    c.settle(1000);
    c.tx_begin(1900, &[0x4f, 0x85]);
    assert!(c.tx_end());
    assert_eq!(c.tx_hold_ms(1901), 0);
}

#[test]
fn irq_during_a_transmit_polls_at_once_and_keeps_the_first_poll_time() {
    let mut p = started(ON);
    assert_eq!(p.begin(500, tx(568), false), Due::default());
    // An IRQ early in the frame (a received message) doesn't bring the timed poll forward.
    assert_eq!(p.begin(510, tx(568), true), IRQ_POLL);
    assert_eq!(p.next_wake(510, tx(568)), 568);
    // One just before it restarts the interval.
    assert_eq!(p.begin(560, tx(568), true), IRQ_POLL);
    assert_eq!(p.next_wake(560, tx(568)), 560 + POLL_MS);
    assert!(!p.begin(568, tx(568), false).poll);
    assert!(p.begin(580, tx(568), false).poll);
}

#[test]
fn without_events_a_transmit_is_still_polled_every_20ms() {
    let mut p = Pump::new(false);
    p.begin(0, ON, false);
    p.begin(5, tx(73), false);
    assert_eq!(p.next_wake(5, tx(73)), POLL_MS);
    assert!(p.begin(POLL_MS, tx(73), false).poll);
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
        assert_eq!(p.polled(true), Verdict::Fine);
    }
}

#[test]
fn without_events_a_check_every_second_and_a_poll_every_20ms() {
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
fn hotplug_or_resume_scans_polls_and_checks_at_once() {
    let mut p = started(ON);
    assert_eq!(p.begin(500, ON, false), Due::default());
    p.check_now();
    assert_eq!(p.next_wake(501, ON), 501);
    assert_eq!(p.begin(501, ON, false), due(true, true, true));
    // The timed poll, the check and the scan count from it.
    assert_eq!(p.next_wake(501, ON), 501 + C);
    assert_eq!(p.next_wake(501, IDLE), 501 + RESCAN_MS);
    assert!(!p.begin(C, ON, false).poll);
    assert_eq!(p.begin(501 + C, ON, false), due(true, true, true));
    // Nothing enabled: that run scans only.
    let mut p = started(IDLE);
    p.check_now();
    assert_eq!(p.begin(700, IDLE, false), due(true, false, false));
    // Without DP IRQ events too: the next run checks, then every STATE_CHECK_MS.
    let mut p = Pump::new(false);
    p.begin(0, ON, false);
    p.begin(500, ON, false);
    p.check_now();
    assert_eq!(p.begin(510, ON, false), due(true, true, true));
    assert!(!p.begin(510 + POLL_MS, ON, false).check);
    assert!(p.begin(510 + STATE_CHECK_MS, ON, false).check);
}

#[test]
fn a_rescan_request_neither_polls_nor_checks() {
    // A holder port's death: the scan at once, the check at its time.
    let mut p = started(ON);
    p.request_scan();
    assert_eq!(p.next_wake(500, ON), 500);
    assert_eq!(p.begin(500, ON, false), due(true, false, false));
    assert_eq!(p.next_wake(500, ON), C);
}

#[test]
fn check_now_keeps_the_irq_counts_and_mode() {
    // Two safety polls found unannounced events; a resume does not reset that count.
    let mut p = started(ON);
    for t in [C, 2 * C] {
        assert!(p.begin(t, ON, false).poll);
        assert_eq!(p.polled(true), Verdict::Fine);
    }
    p.check_now();
    assert_eq!(p.begin(2 * C + 500, ON, false), due(true, true, true));
    assert_eq!(p.polled(true), Verdict::Polling);
    // Fallen back to polling: a resume does not bring the events back.
    p.check_now();
    p.begin(2 * C + 600, ON, false);
    assert!(!p.irq_mode());
    assert_eq!(p.next_wake(2 * C + 600, ON), 2 * C + 600 + POLL_MS);
}

#[test]
fn three_unannounced_events_fall_back_to_polling() {
    let mut p = started(ON);
    for (i, t) in [C, 2 * C, 3 * C].into_iter().enumerate() {
        assert!(p.begin(t, ON, false).poll);
        let want = if i == 2 { Verdict::Polling } else { Verdict::Fine };
        assert_eq!(p.polled(true), want, "miss {}", i + 1);
    }
    assert!(!p.irq_mode());
    assert_eq!(p.next_wake(3 * C, ON), 3 * C + POLL_MS);
    assert!(p.begin(3 * C + POLL_MS, ON, false).poll);
    // no way back, and later misses don't report again
    assert_eq!(p.polled(true), Verdict::Fine);
    assert!(!p.irq_mode());
}

#[test]
fn safety_polls_without_events_are_not_misses() {
    let mut p = started(ON);
    for t in [C, 2 * C, 3 * C, 4 * C] {
        assert!(p.begin(t, ON, false).poll);
        assert_eq!(p.polled(false), Verdict::Fine);
    }
    assert!(p.irq_mode());
}

#[test]
fn announced_event_resets_the_miss_counter() {
    let mut p = started(ON);
    for t in [C, 2 * C] {
        p.begin(t, ON, false);
        p.polled(true);
    }
    p.begin(2 * C + 100, ON, true);
    assert_eq!(p.polled(true), Verdict::Fine);
    for t in [3 * C, 4 * C] {
        p.begin(t, ON, false);
        assert_eq!(p.polled(true), Verdict::Fine);
    }
    assert!(p.irq_mode());
    p.begin(5 * C, ON, false);
    assert_eq!(p.polled(true), Verdict::Polling);
}

#[test]
fn irq_without_event_keeps_the_miss_count() {
    // Only an IRQ poll that finds something resets the count.
    let mut p = started(ON);
    for t in [C, 2 * C] {
        p.begin(t, ON, false);
        p.polled(true);
    }
    p.begin(2 * C + 100, ON, true);
    assert_eq!(p.polled(false), Verdict::Fine);
    p.begin(3 * C, ON, false);
    assert_eq!(p.polled(true), Verdict::Polling);
}

#[test]
fn state_check_always_with_a_poll() {
    let mut p = started(ON);
    assert!(!p.begin(C - 1, ON, false).check);
    assert_eq!(p.begin(C, ON, false), due(true, true, true));
    assert!(!p.begin(C + 1000, ON, false).check);
    // an IRQ poll is no state check
    assert!(!p.begin(C + 2000, ON, true).check);
    assert!(p.begin(2 * C, ON, false).check);
    // without events every STATE_CHECK_MS, and the deadline counts in polling mode
    let mut p = Pump::new(false);
    p.begin(0, ON, false);
    assert!(!p.begin(980, ON, false).check);
    assert!(p.begin(STATE_CHECK_MS, ON, false).check);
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
    assert_eq!(p.next_wake(0, ON), C);
    p.begin(400, ON, true);
    assert_eq!(p.next_wake(400, ON), C);
    // a pending transmit comes first
    assert_eq!(p.next_wake(400, tx(463)), 463);
    // a past deadline means now
    assert_eq!(p.next_wake(C + 500, ON), C + 500);
    // a rescan brought forward before the check
    p.scan_by(3000);
    assert_eq!(p.next_wake(400, ON), 3000);
}

#[test]
fn transmit_timeout_after_two_seconds() {
    let mut c = AdapterClock::default();
    assert!(c.tx_poll_from().is_none() && !c.tx_expired(10_000));
    c.tx_begin(100, &[0x40, 0x04]);
    assert!(!c.tx_expired(100 + TX_TIMEOUT_MS));
    assert!(c.tx_expired(101 + TX_TIMEOUT_MS));
    assert!(c.tx_end());
    assert!(!c.tx_end());
    assert!(!c.tx_expired(10_000));
}
