/* SPDX-License-Identifier: MIT */
#include "cec_tunnel.h"

#include <errno.h>

#include "log.h"

static uint8_t control_value(bool enable, bool snoop)
{
	return (uint8_t)((enable ? DP_CEC_TUNNELING_ENABLE : 0) |
			 (enable && snoop ? DP_CEC_SNOOPING_ENABLE : 0));
}

int cect_enable(struct aux_chan *aux, bool enable, bool snoop)
{
	uint8_t v = control_value(enable, snoop);

	return aux_write(aux, DP_CEC_TUNNELING_CONTROL, &v, 1);
}

int cect_set_log_addr_mask(struct aux_chan *aux, uint16_t mask)
{
	uint16_t m = (uint16_t)(mask | 1u << CEC_LOG_ADDR_BROADCAST);
	uint8_t b[2] = { (uint8_t)(m & 0xff), (uint8_t)(m >> 8) };

	return aux_write(aux, DP_CEC_LOGICAL_ADDRESS_MASK, b, sizeof(b));
}

int cect_transmit(struct aux_chan *aux, const uint8_t *msg, unsigned len, unsigned attempts)
{
	unsigned retries;
	uint8_t info;
	int ret;

	if (len < 1 || len > DP_CEC_MAX_MESSAGE_LEN || attempts < 1)
		return -EINVAL;
	retries = attempts - 1 < 5 ? attempts - 1 : 5;
	ret = aux_write(aux, DP_CEC_TX_MESSAGE_BUFFER, msg, len);
	if (ret)
		return ret;
	info = (uint8_t)((len - 1) | retries << DP_CEC_TX_RETRY_COUNT_SHIFT | DP_CEC_TX_MESSAGE_SEND);
	return aux_write(aux, DP_CEC_TX_MESSAGE_INFO, &info, 1);
}

/* The rest of cect_poll() once IRQ_FLAGS is known: RX_MESSAGE_INFO, RX buffer, acknowledge. */
static int handle_flags(struct aux_chan *aux, uint8_t flags, struct cect_event *ev)
{
	uint8_t info;
	int ret;

	if (!flags)
		return 0;
	if (flags & DP_CEC_RX_MESSAGE_INFO_VALID) {
		ret = aux_read(aux, DP_CEC_RX_MESSAGE_INFO, &info, 1);
		if (!ret && (info & DP_CEC_RX_MESSAGE_ENDED)) {
			ev->rx_len = (info & DP_CEC_RX_MESSAGE_LEN_MASK) + 1u;
			ret = aux_read(aux, DP_CEC_RX_MESSAGE_BUFFER, ev->rx_msg, ev->rx_len);
			ev->rx = ret == 0;
		}
		if (ret)
			return ret; /* flags not acknowledged: retried on the next poll */
	}
	ev->rx_overflow = flags & DP_CEC_RX_MESSAGE_OVERFLOW;

	/* same precedence as drm_dp_cec_handle_irq() */
	if (flags & DP_CEC_TX_MESSAGE_SENT)
		ev->tx = CECT_TX_OK;
	else if (flags & DP_CEC_TX_LINE_ERROR)
		ev->tx = CECT_TX_ERROR;
	else if (flags & (DP_CEC_TX_ADDRESS_NACK_ERROR | DP_CEC_TX_DATA_NACK_ERROR))
		ev->tx = CECT_TX_NACK;

	return aux_write(aux, DP_CEC_TUNNELING_IRQ_FLAGS, &flags, 1);
}

int cect_poll(struct aux_chan *aux, struct cect_event *ev)
{
	uint8_t flags;
	int ret;

	*ev = (struct cect_event){ .tx = CECT_TX_NONE };
	ret = aux_read(aux, DP_CEC_TUNNELING_IRQ_FLAGS, &flags, 1);
	return ret ? ret : handle_flags(aux, flags, ev);
}

static bool state_matches(const struct cect_state *want, uint8_t ctl, uint16_t mask)
{
	uint16_t want_mask = (uint16_t)(want->mask | 1u << CEC_LOG_ADDR_BROADCAST);

	if ((ctl & (DP_CEC_TUNNELING_ENABLE | DP_CEC_SNOOPING_ENABLE)) !=
	    control_value(want->enable, want->snoop))
		return false;
	return !want->enable || mask == want_mask;
}

/* Compare control and mask as read with want; rewrite control, then the mask (F13). */
static int restore_state(struct aux_chan *aux, const struct cect_state *want, uint8_t ctl,
			 uint16_t mask, bool *rearmed)
{
	uint8_t want_ctl = control_value(want->enable, want->snoop);
	uint16_t want_mask = (uint16_t)(want->mask | 1u << CEC_LOG_ADDR_BROADCAST);
	bool ctl_lost = (ctl & (DP_CEC_TUNNELING_ENABLE | DP_CEC_SNOOPING_ENABLE)) != want_ctl;
	int ret;

	if (ctl_lost) {
		log_debug("tunneling control reads 0x%02x, want 0x%02x", ctl, want_ctl);
		ret = cect_enable(aux, want->enable, want->snoop);
		if (ret)
			return ret;
		*rearmed = true;
	}
	if (!want->enable)
		return 0;
	if (ctl_lost || mask != want_mask) {
		log_debug("logical address mask reads 0x%04x, want 0x%04x", mask, want_mask);
		ret = cect_set_log_addr_mask(aux, want->mask);
		if (ret)
			return ret;
		*rearmed = true;
	}
	return 0;
}

int cect_ensure_state(struct aux_chan *aux, const struct cect_state *want, bool *rearmed)
{
	uint8_t ctl, m[2] = { 0 };
	int ret;

	*rearmed = false;
	ret = aux_read(aux, DP_CEC_TUNNELING_CONTROL, &ctl, 1);
	if (!ret && want->enable)
		ret = aux_read(aux, DP_CEC_LOGICAL_ADDRESS_MASK, m, sizeof(m));
	if (ret)
		return ret;
	return restore_state(aux, want, ctl, (uint16_t)(m[0] | m[1] << 8), rearmed);
}

#define BLK(reg) ((reg) - DP_CEC_TUNNELING_CONTROL)

int cect_check(struct aux_chan *aux, struct cect_check_ctx *ctx, const struct cect_state *want,
	       struct cect_event *ev, bool *rearmed)
{
	uint8_t b[CECT_BLOCK_LEN];
	int block_ret = 0, ret;

	if (!ctx->no_block) {
		*ev = (struct cect_event){ .tx = CECT_TX_NONE };
		*rearmed = false;
		/* 0x3002 is sampled before 0x3004 here; handle_flags() reads it again */
		block_ret = aux_read(aux, DP_CEC_TUNNELING_CONTROL, b, sizeof(b));
		if (!block_ret) {
			uint8_t ctl = b[BLK(DP_CEC_TUNNELING_CONTROL)], ctl1, m[2];
			uint16_t mask = (uint16_t)(b[BLK(DP_CEC_LOGICAL_ADDRESS_MASK)] |
						   b[BLK(DP_CEC_LOGICAL_ADDRESS_MASK) + 1] << 8);

			ctx->block_strikes = 0;
			ret = handle_flags(aux, b[BLK(DP_CEC_TUNNELING_IRQ_FLAGS)], ev);
			if (ret || state_matches(want, ctl, mask))
				return ret;
			/*
			 * Confirm a mismatch with single-register reads before
			 * re-arming: an adapter could return zeros for registers
			 * it does not serve in a block read, and would then be
			 * re-armed every check. If they disagree, stop trusting
			 * the block.
			 */
			ret = aux_read(aux, DP_CEC_TUNNELING_CONTROL, &ctl1, 1);
			if (!ret)
				ret = aux_read(aux, DP_CEC_LOGICAL_ADDRESS_MASK, m, sizeof(m));
			if (ret)
				return ret;
			if (((ctl ^ ctl1) & (DP_CEC_TUNNELING_ENABLE | DP_CEC_SNOOPING_ENABLE)) ||
			    (want->enable && mask != (uint16_t)(m[0] | m[1] << 8))) {
				log_debug("block read gave control 0x%02x, mask 0x%04x; single reads "
					  "0x%02x, 0x%04x", ctl, mask, ctl1, m[0] | m[1] << 8);
				ctx->no_block = true;
			}
			return restore_state(aux, want, ctl1, (uint16_t)(m[0] | m[1] << 8), rearmed);
		}
	}
	ret = cect_poll(aux, ev);
	if (!ret)
		ret = cect_ensure_state(aux, want, rearmed);
	/* exhausted DEFER/timeout retries (-ETIMEDOUT) are transient and never count */
	if (ret || block_ret != -EIO)
		return ret;
	log_debug("block read of 0x%04x+%u failed (%d), single-register reads work",
		  DP_CEC_TUNNELING_CONTROL, CECT_BLOCK_LEN, block_ret);
	if (++ctx->block_strikes >= CECT_BLOCK_STRIKES)
		ctx->no_block = true;
	return 0;
}
