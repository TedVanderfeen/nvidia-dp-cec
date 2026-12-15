/* SPDX-License-Identifier: MIT */
/*
 * CEC-Tunneling-over-AUX register access, mirroring Linux
 * drivers/gpu/drm/display/drm_dp_cec.c. Pure DPCD I/O: no CEC protocol
 * decisions (AGENTS.md rule 7). Only touches 0x3000-0x30FF (rule 1).
 */
#ifndef CEC_TUNNEL_H
#define CEC_TUNNEL_H

#include <stdbool.h>
#include <stdint.h>

#include "aux.h"
#include "dpcd.h"

#define CEC_LOG_ADDR_BROADCAST 15

enum cect_tx_result {
	CECT_TX_NONE,        /* no transmit finished since the last poll */
	CECT_TX_OK,
	CECT_TX_ERROR,       /* line error, retries exhausted */
	CECT_TX_NACK,        /* address or data not acknowledged, retries exhausted */
};

struct cect_event {
	bool rx;                          /* a complete message was received */
	uint8_t rx_msg[DP_CEC_MAX_MESSAGE_LEN];
	unsigned rx_len;
	bool rx_overflow;                 /* the adapter dropped a message before we read it */
	enum cect_tx_result tx;
};

/* The state programmed into an adapter with cect_enable()/cect_set_log_addr_mask(). */
struct cect_state {
	bool enable, snoop;
	uint16_t mask;                    /* without the broadcast bit, which is always added */
};

/* Per-adapter bookkeeping of cect_check(); zero-initialise it. */
struct cect_check_ctx {
	bool no_block;                    /* block read refused or unreliable: per-register reads */
	unsigned block_strikes;           /* consecutive checks the block read failed alone */
};

/* Consecutive checks in which the block read fails while single-register reads work, before
   an adapter is switched to single-register reads for good. */
#define CECT_BLOCK_STRIKES 2u

/* The block cect_check() reads: CONTROL 0x3001 up to LOGICAL_ADDRESS_MASK 0x300F. */
#define CECT_BLOCK_LEN (DP_CEC_LOGICAL_ADDRESS_MASK + 2u - DP_CEC_TUNNELING_CONTROL)

/* DP_CEC_TUNNELING_CONTROL: enable tunneling, optionally snoop all traffic. */
int cect_enable(struct aux_chan *aux, bool enable, bool snoop);

/* DP_CEC_LOGICAL_ADDRESS_MASK; the broadcast address (15) is always added. */
int cect_set_log_addr_mask(struct aux_chan *aux, uint16_t mask);

/*
 * Start transmitting msg (1..16 bytes). attempts is the CEC framework's total
 * attempt count; the adapter takes min(5, attempts - 1) retries. The result
 * arrives through cect_poll().
 */
int cect_transmit(struct aux_chan *aux, const uint8_t *msg, unsigned len, unsigned attempts);

/*
 * Read and acknowledge DP_CEC_TUNNELING_IRQ_FLAGS; fetch a received message
 * if one is ready. ev is always initialised.
 */
int cect_poll(struct aux_chan *aux, struct cect_event *ev);

/*
 * Make sure the adapter still has the state we programmed (it may reset after
 * an HDMI hotplug or TV power cycle). *rearmed is set if anything had to be
 * rewritten: the control register, then the mask (the CH7218 resets the mask
 * when tunneling is enabled, tracker F13). Reads control and mask one by one.
 */
int cect_ensure_state(struct aux_chan *aux, const struct cect_state *want, bool *rearmed);

/*
 * The periodic poll and state check of one adapter: cect_poll() and
 * cect_ensure_state() in one AUX read of 0x3001..0x300F (review E1c). The
 * order of drm_dp_cec.c is kept: RX_MESSAGE_INFO is read again after the
 * block when IRQ_FLAGS has a message, then the RX buffer; IRQ_FLAGS is
 * acknowledged as in cect_poll(). The state is compared after the events are
 * handled. ev is always initialised. A mismatch is confirmed with
 * single-register reads of control and mask before anything is rewritten;
 * if those disagree with the block, the block is not trusted again
 * (ctx->no_block).
 *
 * A failed block read is retried per register (cect_poll() then
 * cect_ensure_state()) in the same call; when the block read fails with -EIO
 * (NACK or RM error) and that works CECT_BLOCK_STRIKES times in a row,
 * ctx->no_block is set and the adapter gets per-register reads from then on.
 * Exhausted DEFER retries (-ETIMEDOUT) are transient and never count. When
 * both fail (a link error, e.g. during an HPD bounce) the error is returned
 * and nothing is counted.
 */
int cect_check(struct aux_chan *aux, struct cect_check_ctx *ctx, const struct cect_state *want,
	       struct cect_event *ev, bool *rearmed);

#endif
