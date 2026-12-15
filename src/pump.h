/* SPDX-License-Identifier: MIT */
/*
 * Scheduling policy of the helper's main loop (tracker D17, F16) as a plain
 * state machine: no clock, no I/O. kmod/logic/pump.rs is the module's
 * counterpart. All times are milliseconds of one monotonic clock.
 *
 * - DP IRQ events armed: poll the enabled adapters when an IRQ arrived, every
 *   PUMP_POLL_MS while a transmit is pending, and at least every
 *   PUMP_IRQ_SAFETY_MS (safety poll).
 * - Events unavailable, or PUMP_IRQ_MAX_MISSES safety polls in a row found
 *   adapter events no IRQ announced: poll every PUMP_POLL_MS while any
 *   adapter is enabled. There is no way back to event mode.
 * - State check every PUMP_STATE_CHECK_MS. It polls too (one block read,
 *   cect_check()), so it is also the safety poll.
 * - Rescan every PUMP_RESCAN_MS, at once after pump_request_scan()
 *   (hotplug), or sooner if pump_scan_by() asks.
 * - Nothing enabled: sleep until the next rescan.
 */
#ifndef PUMP_H
#define PUMP_H

#include <stdbool.h>
#include <stdint.h>

#define PUMP_POLL_MS 20            /* while a transmit is pending, or without DP IRQ events
                                      (tracker F6) */
#define PUMP_IRQ_SAFETY_MS 1000    /* safety poll when DP IRQ events are armed (F16) */
#define PUMP_IRQ_MAX_MISSES 3      /* consecutive unannounced adapter events before
                                      falling back to PUMP_POLL_MS */
#define PUMP_STATE_CHECK_MS 1000   /* re-arm check (cect_check); also how long an adapter's
                                      state must be stable before it is checked */
#define PUMP_RESCAN_MS 5000        /* connect state and EDID; hotplug events come sooner */

struct pump_activity {
	bool any_enabled;              /* at least one adapter has tunneling enabled */
	bool any_tx;                   /* at least one enabled adapter has a transmit pending */
};

/* What to do in this run, in this order. */
struct pump_due {
	bool scan;                     /* rescan displays */
	bool poll;                     /* poll every enabled adapter, then pump_polled() */
	bool check;                    /* poll with cect_check() where the adapter's state
	                                  is stable (implies poll) */
};

struct pump {
	bool irq_mode;
	unsigned irq_misses;
	uint64_t next_scan, next_poll, next_check;
	bool step_irq, step_tx;        /* inputs of the last pump_begin() that polled */
};

/* events_armed: DP IRQ events could be armed. The first pump_begin() scans. */
void pump_init(struct pump *p, bool events_armed);

/* Rescan at the next pump_begin() (hotplug). */
void pump_request_scan(struct pump *p);

/* Rescan at `at` at the latest; call it after a pump_begin() that scanned. */
void pump_scan_by(struct pump *p, uint64_t at);

/* Start a run at now. irq: a DP IRQ arrived since the last run. */
struct pump_due pump_begin(struct pump *p, uint64_t now, struct pump_activity act, bool irq);

/* The poll was a safety poll in event mode: events it finds count as missed IRQs. */
bool pump_unannounced(const struct pump *p);

/*
 * Report the poll pump_begin() asked for. found: some adapter had an event.
 * irq_since: an IRQ arrived after pump_begin() (it raced the poll). Returns
 * true when this call made the pump give up on IRQ events; log it.
 */
bool pump_polled(struct pump *p, bool found, bool irq_since);

/*
 * A due check verifies an adapter's state only once it is PUMP_STATE_CHECK_MS
 * old (state_changed: last control/mask write): the CH7218 can read back stale
 * values right after a write.
 */
bool pump_state_settled(uint64_t now, uint64_t state_changed);

/* When to run next (at least now), given the activity after this run. */
uint64_t pump_next_wake(const struct pump *p, uint64_t now, struct pump_activity act);

#endif
