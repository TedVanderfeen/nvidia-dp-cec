/* SPDX-License-Identifier: MIT */
/* pump.c: the helper main loop's timing. */
#include "check.h"
#include "pump.h"

static const struct pump_activity idle = { .any_enabled = false };
static const struct pump_activity enabled = { .any_enabled = true };
static const struct pump_activity tx = { .any_enabled = true, .any_tx = true };

/*
 * Run the loop as service_run() does, from start to before end (ms), with an
 * IRQ at each time in irqs[] (sorted, 0-terminated). Counts the runs that
 * polled, that checked, and all runs.
 */
static void run(struct pump *p, uint64_t start, uint64_t end, struct pump_activity act,
		const uint64_t *irqs, unsigned *polls, unsigned *checks, unsigned *wakes)
{
	uint64_t now = start;

	*polls = *checks = *wakes = 0;
	for (;;) {
		uint64_t wake = pump_next_wake(p, now, act);
		bool irq = false;
		struct pump_due due;

		if (*irqs && *irqs <= wake) {
			wake = *irqs > now ? *irqs : now;
			irqs++;
			irq = true;
		}
		if (wake >= end)
			return;
		now = wake;
		due = pump_begin(p, now, act, irq);
		*polls += due.poll;
		*checks += due.check;
		(*wakes)++;
		if (due.poll)
			pump_polled(p, false, false);
	}
}

int main(void)
{
	static const uint64_t no_irq[] = { 0 };
	struct pump p;
	struct pump_due due;
	unsigned polls, checks, wakes;

	/* the first run scans; nothing enabled: no poll, no check */
	pump_init(&p, true);
	due = pump_begin(&p, 10000, idle, false);
	CHECK(due.scan && !due.poll && !due.check);

	/* M4: with nothing enabled the loop sleeps until the next rescan, not 1 s */
	CHECK(pump_next_wake(&p, 10000, idle) == 10000 + PUMP_RESCAN_MS);
	run(&p, 10000, 70000, idle, no_irq, &polls, &checks, &wakes);
	CHECK(polls == 0 && checks == 0 && wakes == 11); /* 15 s, 20 s, ... 65 s */

	/* idle with an adapter enabled and IRQs armed: one check (which polls) a second */
	pump_init(&p, true);
	run(&p, 10000, 20000, enabled, no_irq, &polls, &checks, &wakes);
	CHECK(checks == 10 && polls == 10 && wakes == 10);

	/* an IRQ between checks polls once more; the next check realigns the safety poll */
	pump_init(&p, true);
	{
		static const uint64_t irqs[] = { 12300, 0 };

		run(&p, 10000, 20000, enabled, irqs, &polls, &checks, &wakes);
		CHECK(checks == 10 && polls == 11 && wakes == 11);
	}

	/* M5: the wait also ends for a rescan or check due before the safety poll */
	pump_init(&p, true);
	pump_begin(&p, 10000, enabled, false);
	CHECK(pump_next_wake(&p, 10000, enabled) == 10000 + PUMP_STATE_CHECK_MS);
	pump_scan_by(&p, 10500);
	CHECK(pump_next_wake(&p, 10000, enabled) == 10500);
	CHECK(pump_next_wake(&p, 10000, idle) == 10500);
	due = pump_begin(&p, 10500, enabled, false);
	CHECK(due.scan && !due.poll && !due.check);

	/* hotplug: rescan at the next run */
	pump_request_scan(&p);
	CHECK(pump_next_wake(&p, 10600, idle) == 10600);
	CHECK(pump_begin(&p, 10600, idle, false).scan);
	CHECK(!pump_begin(&p, 10700, idle, false).scan);

	/* a pending transmit polls every PUMP_POLL_MS */
	pump_init(&p, true);
	pump_begin(&p, 10000, enabled, false);
	CHECK(pump_next_wake(&p, 10100, tx) == 10100 + PUMP_POLL_MS);
	due = pump_begin(&p, 10120, tx, false);
	CHECK(due.poll && !due.check && !due.scan);
	CHECK(!pump_unannounced(&p));

	/* without IRQ events: poll every PUMP_POLL_MS while enabled, sleep when idle */
	pump_init(&p, false);
	pump_begin(&p, 10000, enabled, false);
	CHECK(pump_next_wake(&p, 10000, enabled) == 10000 + PUMP_POLL_MS);
	CHECK(pump_begin(&p, 10020, enabled, false).poll);
	CHECK(pump_next_wake(&p, 10020, idle) == 10000 + PUMP_RESCAN_MS);

	/* events no IRQ announced: give up on IRQs after PUMP_IRQ_MAX_MISSES */
	pump_init(&p, true);
	{
		uint64_t t = 10000;
		unsigned gave_up = 0;

		for (unsigned i = 0; i < PUMP_IRQ_MAX_MISSES; i++, t += PUMP_IRQ_SAFETY_MS) {
			CHECK(pump_begin(&p, t, enabled, false).poll && pump_unannounced(&p));
			gave_up += pump_polled(&p, true, false);
		}
		CHECK(gave_up == 1 && !p.irq_mode);
		t -= PUMP_IRQ_SAFETY_MS; /* the last run */
		CHECK(pump_next_wake(&p, t, enabled) == t + PUMP_POLL_MS);
	}
	/* a late IRQ (raced the poll) or an announced event does not count */
	pump_init(&p, true);
	{
		uint64_t t = 10000;

		for (unsigned i = 0; i < 2 * PUMP_IRQ_MAX_MISSES; i++, t += PUMP_IRQ_SAFETY_MS) {
			pump_begin(&p, t, enabled, false);
			CHECK(!pump_polled(&p, true, true));
		}
		for (unsigned i = 0; i < 2 * PUMP_IRQ_MAX_MISSES; i++, t += PUMP_IRQ_SAFETY_MS) {
			pump_begin(&p, t, enabled, false);
			pump_polled(&p, true, false);
			pump_begin(&p, t + 10, enabled, true); /* announced: resets the count */
			CHECK(!pump_unannounced(&p) && !pump_polled(&p, true, false));
		}
		CHECK(p.irq_mode);
	}

	/* stale-readback guard: state written at 10000 is checked from 11000 on */
	CHECK(!pump_state_settled(10000, 10000));
	CHECK(!pump_state_settled(10999, 10000));
	CHECK(pump_state_settled(11000, 10000));
	CHECK(pump_state_settled(10000, 0));

	return test_done("test_pump");
}
