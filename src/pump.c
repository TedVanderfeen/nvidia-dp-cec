/* SPDX-License-Identifier: MIT */
#include "pump.h"

void pump_init(struct pump *p, bool events_armed)
{
	*p = (struct pump){ .irq_mode = events_armed };
}

void pump_request_scan(struct pump *p)
{
	p->next_scan = 0;
}

void pump_scan_by(struct pump *p, uint64_t at)
{
	if (at < p->next_scan)
		p->next_scan = at;
}

struct pump_due pump_begin(struct pump *p, uint64_t now, struct pump_activity act, bool irq)
{
	struct pump_due due = { 0 };

	irq = irq && p->irq_mode;
	if (now >= p->next_scan) {
		due.scan = true;
		p->next_scan = now + PUMP_RESCAN_MS;
	}
	if (now >= p->next_check) {
		due.check = act.any_enabled;
		p->next_check = now + PUMP_STATE_CHECK_MS;
	}
	/* the check reads IRQ_FLAGS too, so it restarts the safety interval (one read a second) */
	if (!p->irq_mode || irq || act.any_tx || due.check || now >= p->next_poll) {
		due.poll = act.any_enabled;
		p->next_poll = now + PUMP_IRQ_SAFETY_MS;
		p->step_irq = irq;
		p->step_tx = act.any_tx;
	}
	return due;
}

bool pump_unannounced(const struct pump *p)
{
	return p->irq_mode && !p->step_irq && !p->step_tx;
}

bool pump_polled(struct pump *p, bool found, bool irq_since)
{
	if (!found)
		return false;
	if (pump_unannounced(p)) {
		if (irq_since)
			return false; /* the IRQ is just late */
		if (++p->irq_misses >= PUMP_IRQ_MAX_MISSES) {
			p->irq_mode = false;
			return true;
		}
	} else if (p->step_irq) {
		p->irq_misses = 0;
	}
	return false;
}

bool pump_state_settled(uint64_t now, uint64_t state_changed)
{
	return now >= state_changed && now - state_changed >= PUMP_STATE_CHECK_MS;
}

uint64_t pump_next_wake(const struct pump *p, uint64_t now, struct pump_activity act)
{
	uint64_t wake = p->next_scan;

	if (act.any_enabled) {
		uint64_t poll = !p->irq_mode || act.any_tx ? now + PUMP_POLL_MS : p->next_poll;

		if (poll < wake)
			wake = poll;
		if (p->next_check < wake)
			wake = p->next_check;
	}
	return wake > now ? wake : now;
}
