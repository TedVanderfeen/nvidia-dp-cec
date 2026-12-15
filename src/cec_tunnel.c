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

int cect_poll(struct aux_chan *aux, struct cect_event *ev)
{
	uint8_t flags, info;
	int ret;

	*ev = (struct cect_event){ .tx = CECT_TX_NONE };
	ret = aux_read(aux, DP_CEC_TUNNELING_IRQ_FLAGS, &flags, 1);
	if (ret || !flags)
		return ret;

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

int cect_ensure_state(struct aux_chan *aux, bool enable, bool snoop, uint16_t mask, bool *rearmed)
{
	uint16_t want_mask = (uint16_t)(mask | 1u << CEC_LOG_ADDR_BROADCAST);
	uint8_t ctl, m[2];
	int ret;

	*rearmed = false;
	ret = aux_read(aux, DP_CEC_TUNNELING_CONTROL, &ctl, 1);
	if (ret)
		return ret;
	if ((ctl & (DP_CEC_TUNNELING_ENABLE | DP_CEC_SNOOPING_ENABLE)) != control_value(enable, snoop)) {
		log_debug("tunneling control reads 0x%02x, want 0x%02x", ctl, control_value(enable, snoop));
		ret = cect_enable(aux, enable, snoop);
		if (ret)
			return ret;
		*rearmed = true;
	}
	if (!enable)
		return 0;
	ret = aux_read(aux, DP_CEC_LOGICAL_ADDRESS_MASK, m, sizeof(m));
	if (ret)
		return ret;
	if ((uint16_t)(m[0] | m[1] << 8) != want_mask) {
		log_debug("logical address mask reads 0x%04x, want 0x%04x", m[0] | m[1] << 8, want_mask);
		ret = cect_set_log_addr_mask(aux, mask);
		if (ret)
			return ret;
		*rearmed = true;
	}
	return 0;
}
