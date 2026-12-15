/* SPDX-License-Identifier: MIT */
#include "aux_rm.h"

#include <errno.h>
#include <string.h>
#include <time.h>

static void rm_xfer(void *ctx, bool write, uint32_t addr, uint8_t *data, uint32_t len,
		    struct aux_reply *reply)
{
	struct aux_rm *a = ctx;
	struct nv0073_ctrl_dp_auxch_ctrl_params p = {
		.sub_device_instance = a->gpu->sub_device_instance,
		.display_id = a->display_id,
		.cmd = NV0073_CTRL_DP_AUXCH_CMD_TYPE_AUX |
		       (write ? NV0073_CTRL_DP_AUXCH_CMD_REQ_TYPE_WRITE : NV0073_CTRL_DP_AUXCH_CMD_REQ_TYPE_READ),
		.addr = addr,
		.size = len - 1,
	};

	if (write)
		memcpy(p.data, data, len);
	reply->status = rm_ctrl(a->rm, a->gpu->h_disp, NV0073_CTRL_CMD_DP_AUXCH_CTRL, &p, sizeof(p));
	reply->reply_type = p.reply_type;
	reply->done = p.size;
	reply->retry_ms = p.retry_time_ms;
	if (!write && reply->status == NV_OK && p.reply_type == NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK)
		memcpy(data, p.data, p.size < len ? p.size : len);
}

static void rm_sleep_us(void *ctx, unsigned us)
{
	struct timespec ts = { .tv_sec = us / 1000000u, .tv_nsec = (long)(us % 1000000u) * 1000 };

	(void)ctx;
	while (nanosleep(&ts, &ts) != 0 && errno == EINTR)
		;
}

static const struct aux_ops rm_aux_ops = {
	.xfer = rm_xfer,
	.sleep_us = rm_sleep_us,
};

void aux_rm_init(struct aux_rm *a, struct rm *rm, struct rm_gpu *gpu, uint32_t display_id)
{
	a->rm = rm;
	a->gpu = gpu;
	a->display_id = display_id;
	a->chan.ops = &rm_aux_ops;
	a->chan.ctx = a;
}
