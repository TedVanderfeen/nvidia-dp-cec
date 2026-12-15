/* SPDX-License-Identifier: MIT */
/* cec_tunnel.c against a fake DPCD (0x3004 is write-1-to-clear). */
#include <errno.h>
#include <string.h>

#include "cec_tunnel.h"
#include "check.h"
#include "nvrm/nvrm.h"

struct wr {
	uint32_t addr;
	uint8_t data[16];
	uint32_t len;
};

static uint8_t mem[0x4000];
static struct wr writes[32];
static unsigned n_writes;

static void fake_xfer(void *ctx, bool write, uint32_t addr, uint8_t *data, uint32_t len,
		      struct aux_reply *r)
{
	(void)ctx;
	*r = (struct aux_reply){ .status = NV_OK, .reply_type = NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK, .done = len };
	if (!write) {
		memcpy(data, mem + addr, len);
		return;
	}
	if (n_writes < 32) {
		writes[n_writes].addr = addr;
		writes[n_writes].len = len;
		memcpy(writes[n_writes].data, data, len);
		n_writes++;
	}
	for (uint32_t i = 0; i < len; i++) {
		if (addr + i == DP_CEC_TUNNELING_IRQ_FLAGS)
			mem[addr + i] &= (uint8_t)~data[i];
		else
			mem[addr + i] = data[i];
	}
}

static void fake_sleep(void *ctx, unsigned us)
{
	(void)ctx;
	(void)us;
}

static const struct aux_ops ops = { .xfer = fake_xfer, .sleep_us = fake_sleep };
static struct aux_chan aux = { .ops = &ops };

static void reset(void)
{
	memset(mem, 0, sizeof(mem));
	n_writes = 0;
}

int main(void)
{
	struct cect_event ev;
	bool rearmed;

	/* enable / snoop / disable */
	reset();
	CHECK(cect_enable(&aux, true, false) == 0 && mem[DP_CEC_TUNNELING_CONTROL] == 0x01);
	CHECK(cect_enable(&aux, true, true) == 0 && mem[DP_CEC_TUNNELING_CONTROL] == 0x03);
	CHECK(cect_enable(&aux, false, true) == 0 && mem[DP_CEC_TUNNELING_CONTROL] == 0x00);

	/* logical address mask always includes broadcast (15), little endian */
	reset();
	CHECK(cect_set_log_addr_mask(&aux, 1u << 4) == 0);
	CHECK(mem[0x300e] == 0x10 && mem[0x300f] == 0x80);
	CHECK(n_writes == 1 && writes[0].len == 2);

	/* transmit: buffer first, then TX_MESSAGE_INFO with len-1, retries, SEND */
	reset();
	{
		const uint8_t msg[] = { 0x40, 0x8f };

		CHECK(cect_transmit(&aux, msg, 2, 5) == 0);
		CHECK(n_writes == 2);
		CHECK(writes[0].addr == DP_CEC_TX_MESSAGE_BUFFER && writes[0].len == 2 &&
		      memcmp(writes[0].data, msg, 2) == 0);
		CHECK(writes[1].addr == DP_CEC_TX_MESSAGE_INFO && writes[1].data[0] == 0xc1);
		CHECK(cect_transmit(&aux, msg, 2, 10) == 0 && mem[DP_CEC_TX_MESSAGE_INFO] == 0xd1);
		CHECK(cect_transmit(&aux, msg, 1, 1) == 0 && mem[DP_CEC_TX_MESSAGE_INFO] == 0x80);
	}
	reset();
	{
		uint8_t big[17] = { 0 };

		CHECK(cect_transmit(&aux, big, 0, 1) == -EINVAL);
		CHECK(cect_transmit(&aux, big, 17, 1) == -EINVAL);
		CHECK(cect_transmit(&aux, big, 2, 0) == -EINVAL);
		CHECK(n_writes == 0);
	}

	/* nothing pending: no write-back */
	reset();
	CHECK(cect_poll(&aux, &ev) == 0 && !ev.rx && ev.tx == CECT_TX_NONE && n_writes == 0);

	/* a received message is read and the flag acknowledged */
	reset();
	mem[DP_CEC_TUNNELING_IRQ_FLAGS] = DP_CEC_RX_MESSAGE_INFO_VALID;
	mem[DP_CEC_RX_MESSAGE_INFO] = DP_CEC_RX_MESSAGE_ENDED | DP_CEC_RX_MESSAGE_ACKED | 1;
	mem[DP_CEC_RX_MESSAGE_BUFFER] = 0x04;
	mem[DP_CEC_RX_MESSAGE_BUFFER + 1] = 0x90;
	CHECK(cect_poll(&aux, &ev) == 0);
	CHECK(ev.rx && ev.rx_len == 2 && ev.rx_msg[0] == 0x04 && ev.rx_msg[1] == 0x90);
	CHECK(!ev.rx_overflow && ev.tx == CECT_TX_NONE);
	CHECK(mem[DP_CEC_TUNNELING_IRQ_FLAGS] == 0);

	/* RX valid but message not ended: nothing delivered, flag still acknowledged */
	reset();
	mem[DP_CEC_TUNNELING_IRQ_FLAGS] = DP_CEC_RX_MESSAGE_INFO_VALID;
	mem[DP_CEC_RX_MESSAGE_INFO] = 0x03;
	CHECK(cect_poll(&aux, &ev) == 0 && !ev.rx && mem[DP_CEC_TUNNELING_IRQ_FLAGS] == 0);

	/* overflow is reported */
	reset();
	mem[DP_CEC_TUNNELING_IRQ_FLAGS] = DP_CEC_RX_MESSAGE_OVERFLOW;
	CHECK(cect_poll(&aux, &ev) == 0 && ev.rx_overflow && !ev.rx);

	/* TX results, with drm_dp_cec precedence: sent > line error > NACK */
	reset();
	mem[DP_CEC_TUNNELING_IRQ_FLAGS] = DP_CEC_TX_MESSAGE_SENT;
	CHECK(cect_poll(&aux, &ev) == 0 && ev.tx == CECT_TX_OK);
	mem[DP_CEC_TUNNELING_IRQ_FLAGS] = DP_CEC_TX_LINE_ERROR | DP_CEC_TX_DATA_NACK_ERROR;
	CHECK(cect_poll(&aux, &ev) == 0 && ev.tx == CECT_TX_ERROR);
	mem[DP_CEC_TUNNELING_IRQ_FLAGS] = DP_CEC_TX_ADDRESS_NACK_ERROR;
	CHECK(cect_poll(&aux, &ev) == 0 && ev.tx == CECT_TX_NACK);
	mem[DP_CEC_TUNNELING_IRQ_FLAGS] = DP_CEC_TX_MESSAGE_SENT | DP_CEC_TX_ADDRESS_NACK_ERROR;
	CHECK(cect_poll(&aux, &ev) == 0 && ev.tx == CECT_TX_OK);
	CHECK(mem[DP_CEC_TUNNELING_IRQ_FLAGS] == 0);

	/* RX and TX completion in the same poll */
	reset();
	mem[DP_CEC_TUNNELING_IRQ_FLAGS] = DP_CEC_RX_MESSAGE_INFO_VALID | DP_CEC_TX_MESSAGE_SENT;
	mem[DP_CEC_RX_MESSAGE_INFO] = DP_CEC_RX_MESSAGE_ENDED;
	mem[DP_CEC_RX_MESSAGE_BUFFER] = 0x0f;
	CHECK(cect_poll(&aux, &ev) == 0 && ev.rx && ev.rx_len == 1 && ev.tx == CECT_TX_OK);

	/* adapter lost its state (e.g. TV power cycle): rewrite it */
	reset();
	CHECK(cect_ensure_state(&aux, true, true, 1u << 4, &rearmed) == 0 && rearmed);
	CHECK(mem[DP_CEC_TUNNELING_CONTROL] == 0x03 && mem[0x300e] == 0x10 && mem[0x300f] == 0x80);
	n_writes = 0;
	CHECK(cect_ensure_state(&aux, true, true, 1u << 4, &rearmed) == 0 && !rearmed && n_writes == 0);
	/* reserved control bits reading back set are not a mismatch */
	mem[DP_CEC_TUNNELING_CONTROL] |= 0x80;
	CHECK(cect_ensure_state(&aux, true, true, 1u << 4, &rearmed) == 0 && !rearmed);
	/* disabled: only the control register matters */
	reset();
	CHECK(cect_ensure_state(&aux, false, false, 0, &rearmed) == 0 && !rearmed && n_writes == 0);

	return test_done("test_cec_tunnel");
}
