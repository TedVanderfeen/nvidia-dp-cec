/* SPDX-License-Identifier: MIT */
/*
 * Native DisplayPort AUX reads and writes of any length, built on a backend
 * that performs single transactions of 1..16 bytes. Handles chunking, partial
 * replies and DEFER/timeout retries; every transaction is independent (no
 * state held between them, AGENTS.md rule 2).
 */
#ifndef AUX_H
#define AUX_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#define AUX_MAX_CHUNK 16u
#define AUX_MAX_RETRIES 16u        /* consecutive DEFER/timeout replies per chunk */
#define AUX_RETRY_SLEEP_US 500u
#define AUX_MAX_RM_RETRIES 3u      /* RM "retry after retryTimeMs" statuses per chunk */
#define AUX_MAX_RM_RETRY_MS 50u

/* Result of one backend transaction, in the RM's terms (include/nvrm/nvrm.h). */
struct aux_reply {
	uint32_t status;      /* RM status, NV_OK if the transaction ran */
	uint32_t reply_type;  /* NV0073_CTRL_DP_AUXCH_REPLYTYPE_* */
	uint32_t done;        /* bytes transferred */
	uint32_t retry_ms;    /* RM-suggested retry delay, 0 if none */
};

struct aux_ops {
	/* One native AUX transaction; len is 1..AUX_MAX_CHUNK. Reads fill data. */
	void (*xfer)(void *ctx, bool write, uint32_t addr, uint8_t *data, uint32_t len,
		     struct aux_reply *reply);
	void (*sleep_us)(void *ctx, unsigned us);
};

struct aux_chan {
	const struct aux_ops *ops;
	void *ctx;
};

/* 0 on success; -EIO (NACK or RM error), -ETIMEDOUT (retries exhausted), -EINVAL. */
int aux_read(struct aux_chan *chan, uint32_t addr, void *buf, size_t len);
int aux_write(struct aux_chan *chan, uint32_t addr, const void *buf, size_t len);

#endif
