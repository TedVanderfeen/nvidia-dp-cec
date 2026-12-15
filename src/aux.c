/* SPDX-License-Identifier: MIT */
#include "aux.h"

#include <errno.h>
#include <string.h>

#include "log.h"
#include "nvrm/nvrm.h"

/* DPCD addresses are 20 bits (NV0073_CTRL_DP_AUXCH_ADDR 20:0) */
#define AUX_ADDR_LIMIT 0x100000u

static int aux_xfer(struct aux_chan *chan, bool write, uint32_t addr, uint8_t *buf, size_t len)
{
	unsigned retries = 0, rm_retries = 0;
	size_t off = 0;

	if (!len || addr >= AUX_ADDR_LIMIT || len > AUX_ADDR_LIMIT - addr)
		return -EINVAL;

	while (off < len) {
		uint32_t chunk = (uint32_t)(len - off < AUX_MAX_CHUNK ? len - off : AUX_MAX_CHUNK);
		uint8_t data[AUX_MAX_CHUNK];
		struct aux_reply r = { 0 };
		bool retry = false;

		if (write)
			memcpy(data, buf + off, chunk);
		chan->ops->xfer(chan->ctx, write, addr + (uint32_t)off, data, chunk, &r);

		if (r.status == NV_OK) {
			switch (r.reply_type) {
			case NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK:
				if (r.done == 0 || r.done > chunk) {
					retry = true; /* no progress, or a nonsensical count */
					break;
				}
				if (!write)
					memcpy(buf + off, data, r.done);
				off += r.done;
				retries = 0;
				continue;
			case NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER:
			case NV0073_CTRL_DP_AUXCH_REPLYTYPE_TIMEOUT:
				retry = true;
				break;
			default: /* NACK */
				log_debug("AUX %s 0x%05x+%u: reply 0x%x", write ? "write" : "read",
					  addr + (unsigned)off, chunk, r.reply_type);
				return -EIO;
			}
		} else if (r.status == NV_ERR_TIMEOUT || r.status == NV_ERR_TIMEOUT_RETRY) {
			retry = true;
		} else if (r.retry_ms && rm_retries < AUX_MAX_RM_RETRIES) {
			rm_retries++;
			chan->ops->sleep_us(chan->ctx,
					    1000u * (r.retry_ms < AUX_MAX_RM_RETRY_MS ? r.retry_ms : AUX_MAX_RM_RETRY_MS));
			continue;
		} else {
			log_debug("AUX %s 0x%05x+%u: RM status 0x%x", write ? "write" : "read",
				  addr + (unsigned)off, chunk, r.status);
			return -EIO;
		}

		if (retry) {
			if (++retries > AUX_MAX_RETRIES) {
				log_debug("AUX %s 0x%05x+%u: retries exhausted", write ? "write" : "read",
					  addr + (unsigned)off, chunk);
				return -ETIMEDOUT;
			}
			chan->ops->sleep_us(chan->ctx, AUX_RETRY_SLEEP_US);
		}
	}
	return 0;
}

int aux_read(struct aux_chan *chan, uint32_t addr, void *buf, size_t len)
{
	return aux_xfer(chan, false, addr, buf, len);
}

int aux_write(struct aux_chan *chan, uint32_t addr, const void *buf, size_t len)
{
	return aux_xfer(chan, true, addr, (uint8_t *)(uintptr_t)buf, len);
}
