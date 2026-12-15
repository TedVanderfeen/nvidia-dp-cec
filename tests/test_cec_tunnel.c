/* SPDX-License-Identifier: MIT */
/* cec_tunnel.c against a fake DPCD (0x3004 is write-1-to-clear). */
#include <errno.h>
#include <string.h>

#include "cec_tunnel.h"
#include "check.h"
#include "nvrm/nvrm.h"

#define LINK_DOWN_STATUS 0x00000040u /* any RM failure without a retry hint */

struct xfer {
	bool write;
	uint32_t addr;
	uint8_t data[16];
	uint32_t len;
};

static uint8_t mem[0x4000];
static struct xfer xfers[64];
static unsigned n_xfers, n_writes;
static bool nack_block;              /* NACK reads of more than one byte at 0x3001 */
static bool defer_block;             /* DEFER reads of more than one byte at 0x3001 */
static bool link_down;               /* every transaction fails */
static uint32_t nack_read_addr;      /* NACK reads starting here (0: none) */
static bool block_zero_mask;         /* a block read returns 0x00 for 0x300E..0x300F */
static int rx_info_after_block = -1; /* RX_MESSAGE_INFO once the block was read (a frame
                                        completing between the two reads) */

static void fake_xfer(void *ctx, bool write, uint32_t addr, uint8_t *data, uint32_t len,
		      struct aux_reply *r)
{
	(void)ctx;
	if (n_xfers < 64) {
		xfers[n_xfers] = (struct xfer){ .write = write, .addr = addr, .len = len };
		if (write)
			memcpy(xfers[n_xfers].data, data, len);
		n_xfers++;
	}
	if (link_down) {
		*r = (struct aux_reply){ .status = LINK_DOWN_STATUS };
		return;
	}
	if (!write && defer_block && addr == DP_CEC_TUNNELING_CONTROL && len > 1) {
		*r = (struct aux_reply){ .status = NV_OK, .reply_type = NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER };
		return;
	}
	if (!write && ((nack_block && addr == DP_CEC_TUNNELING_CONTROL && len > 1) ||
		       (nack_read_addr && addr == nack_read_addr))) {
		*r = (struct aux_reply){ .status = NV_OK, .reply_type = NV0073_CTRL_DP_AUXCH_REPLYTYPE_NACK };
		return;
	}
	*r = (struct aux_reply){ .status = NV_OK, .reply_type = NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK, .done = len };
	if (!write) {
		memcpy(data, mem + addr, len);
		if (addr == DP_CEC_TUNNELING_CONTROL && len == CECT_BLOCK_LEN) {
			if (block_zero_mask)
				data[len - 2] = data[len - 1] = 0;
			if (rx_info_after_block >= 0)
				mem[DP_CEC_RX_MESSAGE_INFO] = (uint8_t)rx_info_after_block;
		}
		return;
	}
	/* rule 1: writes stay inside the tunneling block */
	CHECK(addr >= 0x3000 && addr + len <= 0x3100);
	n_writes++;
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
	n_xfers = n_writes = 0;
	nack_block = defer_block = link_down = false;
	nack_read_addr = 0;
	block_zero_mask = false;
	rx_info_after_block = -1;
}

static bool is_xfer(unsigned i, bool write, uint32_t addr, uint32_t len)
{
	return i < n_xfers && xfers[i].write == write && xfers[i].addr == addr && xfers[i].len == len;
}

/* the i-th write of the log */
static const struct xfer *nth_write(unsigned n)
{
	for (unsigned i = 0; i < n_xfers; i++)
		if (xfers[i].write && n-- == 0)
			return &xfers[i];
	return NULL;
}

/* an adapter in the state want, as cect_enable() + cect_set_log_addr_mask() leave it */
static void program(const struct cect_state *want)
{
	CHECK(cect_enable(&aux, want->enable, want->snoop) == 0);
	CHECK(cect_set_log_addr_mask(&aux, want->mask) == 0);
	n_xfers = n_writes = 0;
}

int main(void)
{
	const struct cect_state on = { .enable = true, .snoop = false, .mask = 1u << 4 };
	struct cect_check_ctx ctx;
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
	CHECK(n_writes == 1 && nth_write(0)->len == 2);

	/* transmit: buffer first, then TX_MESSAGE_INFO with len-1, retries, SEND */
	reset();
	{
		const uint8_t msg[] = { 0x40, 0x8f };

		CHECK(cect_transmit(&aux, msg, 2, 5) == 0);
		CHECK(n_writes == 2);
		CHECK(is_xfer(0, true, DP_CEC_TX_MESSAGE_BUFFER, 2) && memcmp(xfers[0].data, msg, 2) == 0);
		CHECK(is_xfer(1, true, DP_CEC_TX_MESSAGE_INFO, 1) && xfers[1].data[0] == 0xc1);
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

	/* adapter lost its state (e.g. TV power cycle): rewrite control, then the mask */
	reset();
	{
		const struct cect_state snoop = { .enable = true, .snoop = true, .mask = 1u << 4 };

		CHECK(cect_ensure_state(&aux, &snoop, &rearmed) == 0 && rearmed);
		CHECK(mem[DP_CEC_TUNNELING_CONTROL] == 0x03 && mem[0x300e] == 0x10 && mem[0x300f] == 0x80);
		CHECK(n_writes == 2 && nth_write(0)->addr == DP_CEC_TUNNELING_CONTROL &&
		      nth_write(1)->addr == DP_CEC_LOGICAL_ADDRESS_MASK);
		n_writes = 0;
		CHECK(cect_ensure_state(&aux, &snoop, &rearmed) == 0 && !rearmed && n_writes == 0);
		/* reserved control bits reading back set are not a mismatch */
		mem[DP_CEC_TUNNELING_CONTROL] |= 0x80;
		CHECK(cect_ensure_state(&aux, &snoop, &rearmed) == 0 && !rearmed);
	}
	/* disabled: only the control register matters */
	reset();
	{
		const struct cect_state off = { 0 };

		CHECK(cect_ensure_state(&aux, &off, &rearmed) == 0 && !rearmed && n_writes == 0);
		CHECK(n_xfers == 1 && is_xfer(0, false, DP_CEC_TUNNELING_CONTROL, 1));
	}

	/* --- cect_check(): one block read of 0x3001..0x300F (review E1c) --- */

	/* nothing pending, state intact: exactly one 15-byte read, nothing written */
	reset();
	program(&on);
	ctx = (struct cect_check_ctx){ 0 };
	CHECK(CECT_BLOCK_LEN == 15);
	CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0);
	CHECK(!ev.rx && !ev.rx_overflow && ev.tx == CECT_TX_NONE && !rearmed);
	CHECK(n_xfers == 1 && is_xfer(0, false, DP_CEC_TUNNELING_CONTROL, 15));

	/*
	 * RX pending: 0x3002 is read again after the block, before the buffer.
	 * The frame completes between the two (the block saw an older info byte).
	 */
	reset();
	program(&on);
	mem[DP_CEC_TUNNELING_IRQ_FLAGS] = DP_CEC_RX_MESSAGE_INFO_VALID;
	mem[DP_CEC_RX_MESSAGE_INFO] = 0x00;
	rx_info_after_block = DP_CEC_RX_MESSAGE_ENDED | 2;
	memcpy(mem + DP_CEC_RX_MESSAGE_BUFFER, "\x40\x04\x01", 3);
	CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0);
	CHECK(ev.rx && ev.rx_len == 3 && memcmp(ev.rx_msg, "\x40\x04\x01", 3) == 0 && !rearmed);
	CHECK(n_xfers == 4);
	CHECK(is_xfer(0, false, DP_CEC_TUNNELING_CONTROL, 15));
	CHECK(is_xfer(1, false, DP_CEC_RX_MESSAGE_INFO, 1));
	CHECK(is_xfer(2, false, DP_CEC_RX_MESSAGE_BUFFER, 3));
	CHECK(is_xfer(3, true, DP_CEC_TUNNELING_IRQ_FLAGS, 1) &&
	      xfers[3].data[0] == DP_CEC_RX_MESSAGE_INFO_VALID);
	CHECK(mem[DP_CEC_TUNNELING_IRQ_FLAGS] == 0);

	/*
	 * RX buffer read fails after a good block read: an error, flags left for
	 * the next poll, and no per-register retry or strike (the block worked)
	 */
	reset();
	program(&on);
	ctx = (struct cect_check_ctx){ 0 };
	mem[DP_CEC_TUNNELING_IRQ_FLAGS] = DP_CEC_RX_MESSAGE_INFO_VALID;
	mem[DP_CEC_RX_MESSAGE_INFO] = DP_CEC_RX_MESSAGE_ENDED;
	nack_read_addr = DP_CEC_RX_MESSAGE_BUFFER;
	CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == -EIO && !ev.rx);
	CHECK(n_xfers == 3 && n_writes == 0 && ctx.block_strikes == 0);
	CHECK(mem[DP_CEC_TUNNELING_IRQ_FLAGS] == DP_CEC_RX_MESSAGE_INFO_VALID);

	/* TX done / line error / NACK from the block's IRQ_FLAGS, acknowledged as read */
	{
		static const struct { uint8_t flags; enum cect_tx_result tx; } tx_cases[] = {
			{ DP_CEC_TX_MESSAGE_SENT, CECT_TX_OK },
			{ DP_CEC_TX_LINE_ERROR | DP_CEC_TX_DATA_NACK_ERROR, CECT_TX_ERROR },
			{ DP_CEC_TX_ADDRESS_NACK_ERROR, CECT_TX_NACK },
			{ DP_CEC_TX_DATA_NACK_ERROR, CECT_TX_NACK },
		};

		for (unsigned i = 0; i < sizeof(tx_cases) / sizeof(tx_cases[0]); i++) {
			reset();
			program(&on);
			mem[DP_CEC_TUNNELING_IRQ_FLAGS] = tx_cases[i].flags;
			CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0);
			CHECK(ev.tx == tx_cases[i].tx && !ev.rx && !rearmed);
			CHECK(n_xfers == 2 && is_xfer(1, true, DP_CEC_TUNNELING_IRQ_FLAGS, 1) &&
			      xfers[1].data[0] == tx_cases[i].flags);
			CHECK(mem[DP_CEC_TUNNELING_IRQ_FLAGS] == 0);
		}
	}

	/*
	 * state lost, CONTROL 0 (the CH7218 then resets the mask, F13): confirmed
	 * with single reads, then control, then mask; the block stays trusted
	 */
	reset();
	program(&on);
	ctx = (struct cect_check_ctx){ 0 };
	mem[DP_CEC_TUNNELING_CONTROL] = 0;
	CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0 && rearmed && !ctx.no_block);
	CHECK(n_xfers == 5 && is_xfer(0, false, DP_CEC_TUNNELING_CONTROL, 15));
	CHECK(is_xfer(1, false, DP_CEC_TUNNELING_CONTROL, 1) &&
	      is_xfer(2, false, DP_CEC_LOGICAL_ADDRESS_MASK, 2));
	CHECK(is_xfer(3, true, DP_CEC_TUNNELING_CONTROL, 1) && xfers[3].data[0] == DP_CEC_TUNNELING_ENABLE);
	CHECK(is_xfer(4, true, DP_CEC_LOGICAL_ADDRESS_MASK, 2) && xfers[4].data[0] == 0x10 &&
	      xfers[4].data[1] == 0x80);

	/* mask without the broadcast bit (F11): only the mask is rewritten, bit 15 kept */
	reset();
	program(&on);
	mem[0x300f] = 0x00;
	CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0 && rearmed && !ctx.no_block);
	CHECK(n_xfers == 4 && is_xfer(3, true, DP_CEC_LOGICAL_ADDRESS_MASK, 2) &&
	      xfers[3].data[0] == 0x10 && xfers[3].data[1] == 0x80);

	/* events are handled before the state is restored */
	reset();
	program(&on);
	mem[DP_CEC_TUNNELING_CONTROL] = 0;
	mem[DP_CEC_TUNNELING_IRQ_FLAGS] = DP_CEC_TX_MESSAGE_SENT;
	CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0 && rearmed && ev.tx == CECT_TX_OK);
	CHECK(n_xfers == 6 && is_xfer(1, true, DP_CEC_TUNNELING_IRQ_FLAGS, 1) &&
	      is_xfer(4, true, DP_CEC_TUNNELING_CONTROL, 1) &&
	      is_xfer(5, true, DP_CEC_LOGICAL_ADDRESS_MASK, 2));

	/*
	 * an adapter that returns zeros for the mask in a block read: the single
	 * reads show the state is fine, so nothing is rewritten and the block is
	 * no longer trusted (no re-arm every second)
	 */
	reset();
	program(&on);
	ctx = (struct cect_check_ctx){ 0 };
	block_zero_mask = true;
	CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0 && !rearmed && n_writes == 0);
	CHECK(ctx.no_block);
	n_xfers = 0;
	CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0 && !rearmed && n_writes == 0);
	CHECK(n_xfers == 3 && is_xfer(0, false, DP_CEC_TUNNELING_IRQ_FLAGS, 1));

	/* block NACKed, single-register reads work: per-register poll and check in the same call */
	reset();
	program(&on);
	nack_block = true;
	ctx = (struct cect_check_ctx){ 0 };
	mem[DP_CEC_TUNNELING_IRQ_FLAGS] = DP_CEC_TX_MESSAGE_SENT;
	mem[DP_CEC_TUNNELING_CONTROL] = 0;
	CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0 && ev.tx == CECT_TX_OK && rearmed);
	CHECK(mem[DP_CEC_TUNNELING_CONTROL] == DP_CEC_TUNNELING_ENABLE && mem[0x300f] == 0x80);
	CHECK(!ctx.no_block && ctx.block_strikes == 1);
	/* the second time in a row switches the adapter to per-register reads */
	CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0 && !rearmed);
	CHECK(ctx.no_block);
	/* from then on no block read is tried: flags, control, mask */
	n_xfers = 0;
	CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0 && !rearmed);
	CHECK(n_xfers == 3 && is_xfer(0, false, DP_CEC_TUNNELING_IRQ_FLAGS, 1) &&
	      is_xfer(1, false, DP_CEC_TUNNELING_CONTROL, 1) &&
	      is_xfer(2, false, DP_CEC_LOGICAL_ADDRESS_MASK, 2));

	/* a block read that works in between resets the count */
	reset();
	program(&on);
	ctx = (struct cect_check_ctx){ 0 };
	nack_block = true;
	CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0 && ctx.block_strikes == 1);
	nack_block = false;
	CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0 && ctx.block_strikes == 0);
	nack_block = true;
	CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0 && !ctx.no_block);

	/*
	 * block read DEFERs until the retries run out (-ETIMEDOUT): transient, so
	 * the per-register reads serve the check but it never counts
	 */
	reset();
	program(&on);
	ctx = (struct cect_check_ctx){ 0 };
	defer_block = true;
	mem[DP_CEC_TUNNELING_IRQ_FLAGS] = DP_CEC_TX_MESSAGE_SENT;
	CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0 && ev.tx == CECT_TX_OK);
	for (unsigned i = 0; i < 2 * CECT_BLOCK_STRIKES; i++)
		CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0 && !rearmed);
	CHECK(!ctx.no_block && ctx.block_strikes == 0);

	/* HPD bounce: every read fails; an error, but no strike */
	reset();
	program(&on);
	ctx = (struct cect_check_ctx){ 0 };
	link_down = true;
	for (unsigned i = 0; i < 2 * CECT_BLOCK_STRIKES; i++)
		CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == -EIO);
	CHECK(!ctx.no_block && ctx.block_strikes == 0 && n_writes == 0);
	link_down = false;
	CHECK(cect_check(&aux, &ctx, &on, &ev, &rearmed) == 0 && !rearmed);
	CHECK(n_xfers > 0 && is_xfer(n_xfers - 1, false, DP_CEC_TUNNELING_CONTROL, 15));

	return test_done("test_cec_tunnel");
}
