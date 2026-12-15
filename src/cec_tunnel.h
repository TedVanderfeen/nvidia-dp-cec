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
 * rewritten.
 */
int cect_ensure_state(struct aux_chan *aux, bool enable, bool snoop, uint16_t mask, bool *rearmed);

#endif
