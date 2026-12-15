/* SPDX-License-Identifier: MIT */
/* aux.c against a scripted fake transaction backend. */
#include <errno.h>
#include <string.h>

#include "aux.h"
#include "check.h"
#include "nvrm/nvrm.h"

#define MEM_SIZE 0x4000u

struct step {
	uint32_t status;
	uint32_t reply_type;
	int done;            /* bytes to report on ACK; -1 = everything asked for */
	uint32_t retry_ms;
};

struct fake {
	uint8_t mem[MEM_SIZE];
	struct step script[64];
	unsigned n_script, pos, calls;
	unsigned long slept_us;
	uint32_t lens[64];
};

static void fake_xfer(void *ctx, bool write, uint32_t addr, uint8_t *data, uint32_t len,
		      struct aux_reply *r)
{
	struct fake *f = ctx;
	struct step s = f->pos < f->n_script ? f->script[f->pos++] : (struct step){ .done = -1 };
	uint32_t done;

	if (f->calls < 64)
		f->lens[f->calls] = len;
	f->calls++;
	r->status = s.status;
	r->reply_type = s.reply_type;
	r->retry_ms = s.retry_ms;
	r->done = 0;
	if (s.status != NV_OK || s.reply_type != NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK)
		return;
	done = s.done < 0 ? len : (uint32_t)s.done;
	if (done > len)
		done = len;
	if (write)
		memcpy(f->mem + addr, data, done);
	else
		memcpy(data, f->mem + addr, done);
	r->done = done;
}

static void fake_sleep(void *ctx, unsigned us)
{
	((struct fake *)ctx)->slept_us += us;
}

static const struct aux_ops fake_ops = { .xfer = fake_xfer, .sleep_us = fake_sleep };

static struct fake f;
static struct aux_chan chan = { .ops = &fake_ops, .ctx = &f };

static void reset(void)
{
	memset(&f, 0, sizeof(f));
	for (unsigned i = 0; i < MEM_SIZE; i++)
		f.mem[i] = (uint8_t)(i * 7 + 3);
}

static void script(const struct step *s, unsigned n)
{
	memcpy(f.script, s, n * sizeof(*s));
	f.n_script = n;
}

#define DEFER { NV_OK, NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER, 0, 0 }
#define NACK  { NV_OK, NV0073_CTRL_DP_AUXCH_REPLYTYPE_NACK, 0, 0 }
#define ACK(n) { NV_OK, NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK, (n), 0 }

int main(void)
{
	uint8_t buf[64];

	/* reads longer than 16 bytes are split; data lands in order */
	reset();
	CHECK(aux_read(&chan, 0x3000, buf, 20) == 0);
	CHECK(memcmp(buf, f.mem + 0x3000, 20) == 0);
	CHECK(f.calls == 2 && f.lens[0] == 16 && f.lens[1] == 4);

	/* DEFER is retried after a short sleep */
	reset();
	script((struct step[]){ DEFER, DEFER, ACK(-1) }, 3);
	CHECK(aux_read(&chan, 0x10, buf, 4) == 0);
	CHECK(memcmp(buf, f.mem + 0x10, 4) == 0);
	CHECK(f.calls == 3 && f.slept_us == 2 * AUX_RETRY_SLEEP_US);

	/* a short ACK continues where the sink stopped */
	reset();
	script((struct step[]){ ACK(3) }, 1);
	CHECK(aux_read(&chan, 0x100, buf, 10) == 0);
	CHECK(memcmp(buf, f.mem + 0x100, 10) == 0);
	CHECK(f.calls == 2 && f.lens[1] == 7);

	/* an ACK that moves no data counts as a retry, not success */
	reset();
	script((struct step[]){ ACK(0), ACK(-1) }, 2);
	CHECK(aux_read(&chan, 0x100, buf, 2) == 0 && f.calls == 2);

	/* NACK fails immediately */
	reset();
	script((struct step[]){ NACK }, 1);
	CHECK(aux_read(&chan, 0x3000, buf, 1) == -EIO && f.calls == 1);

	/* endless DEFER gives up after AUX_MAX_RETRIES retries */
	reset();
	for (unsigned i = 0; i < 64; i++)
		f.script[i] = (struct step)DEFER;
	f.n_script = 64;
	CHECK(aux_read(&chan, 0x3000, buf, 1) == -ETIMEDOUT);
	CHECK(f.calls == AUX_MAX_RETRIES + 1);

	/* the retry budget resets after progress */
	reset();
	{
		struct step s[2 * (AUX_MAX_RETRIES + 1)];
		unsigned n = 0;

		for (unsigned i = 0; i < AUX_MAX_RETRIES; i++)
			s[n++] = (struct step)DEFER;
		s[n++] = (struct step)ACK(16);
		for (unsigned i = 0; i < AUX_MAX_RETRIES; i++)
			s[n++] = (struct step)DEFER;
		script(s, n);
		CHECK(aux_read(&chan, 0, buf, 20) == 0);
	}

	/* RM timeout statuses are retried like DEFER */
	reset();
	script((struct step[]){ { NV_ERR_TIMEOUT, 0, 0, 0 }, { NV_ERR_TIMEOUT_RETRY, 0, 0, 0 }, ACK(-1) }, 3);
	CHECK(aux_read(&chan, 0x3004, buf, 1) == 0 && f.calls == 3);

	/* other RM errors with a retry hint wait (capped) and retry a few times */
	reset();
	script((struct step[]){ { 0x1f, 0, 0, 500 }, ACK(-1) }, 2);
	CHECK(aux_read(&chan, 0x3004, buf, 1) == 0);
	CHECK(f.slept_us == 1000u * AUX_MAX_RM_RETRY_MS);
	reset();
	script((struct step[]){ { 0x1f, 0, 0, 1 }, { 0x1f, 0, 0, 1 }, { 0x1f, 0, 0, 1 }, { 0x1f, 0, 0, 1 } }, 4);
	CHECK(aux_read(&chan, 0x3004, buf, 1) == -EIO && f.calls == AUX_MAX_RM_RETRIES + 1);

	/* other RM errors fail immediately (e.g. not root) */
	reset();
	script((struct step[]){ { NV_ERR_INSUFFICIENT_PERMISSIONS, 0, 0, 0 } }, 1);
	CHECK(aux_read(&chan, 0x3004, buf, 1) == -EIO && f.calls == 1);

	/* writes are chunked and land in order, including after a partial ACK */
	reset();
	for (unsigned i = 0; i < 18; i++)
		buf[i] = (uint8_t)(0xa0 + i);
	script((struct step[]){ ACK(5) }, 1);
	CHECK(aux_write(&chan, 0x3020, buf, 18) == 0);
	CHECK(memcmp(f.mem + 0x3020, buf, 18) == 0);
	CHECK(f.calls == 2 && f.lens[0] == 16 && f.lens[1] == 13);

	/* invalid ranges are rejected without touching the bus */
	reset();
	CHECK(aux_read(&chan, 0x3000, buf, 0) == -EINVAL);
	CHECK(aux_read(&chan, 0xffffe, buf, 4) == -EINVAL);
	CHECK(f.calls == 0);

	return test_done("test_aux");
}
