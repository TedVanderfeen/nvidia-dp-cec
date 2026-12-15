/* SPDX-License-Identifier: MIT */
/* discover.c: what a rescan reads from displays it already knows (review E2b). */
#include <string.h>

#include "check.h"
#include "discover.h"
#include "nvrm/nvrm.h"

static uint8_t mem[0x4000];
static unsigned n_xfers;
static bool full_probe;              /* DPCD_REV was read */
static bool fail;                    /* every transaction fails */

static void fake_xfer(void *ctx, bool write, uint32_t addr, uint8_t *data, uint32_t len,
		      struct aux_reply *r)
{
	(void)ctx;
	CHECK(!write);
	n_xfers++;
	full_probe |= addr == DP_DPCD_REV;
	if (fail) {
		*r = (struct aux_reply){ .status = NV_OK, .reply_type = NV0073_CTRL_DP_AUXCH_REPLYTYPE_NACK };
		return;
	}
	*r = (struct aux_reply){ .status = NV_OK, .reply_type = NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK, .done = len };
	memcpy(data, mem + addr, len);
}

static void fake_sleep(void *ctx, unsigned us)
{
	(void)ctx;
	(void)us;
}

static const struct aux_ops ops = { .xfer = fake_xfer, .sleep_us = fake_sleep };
static struct aux_chan aux = { .ops = &ops };
static struct dp_display d;

/* One scan that finds only display id on gpu (EDID byte edid0); returns its CEC capability. */
static uint8_t scan(struct discover_cache *cache, struct rm_gpu *gpu, uint32_t id, uint8_t edid0)
{
	memset(&d, 0, sizeof(d));
	d.gpu = gpu;
	d.display_id = id;
	d.edid_len = 128;
	d.edid[0] = edid0;
	n_xfers = 0;
	full_probe = false;
	discover_probe(cache, &aux, &d);
	if (cache)
		discover_cache_sweep(cache);
	return d.aux_error ? 0xff : d.cec_cap;
}

int main(void)
{
	static struct discover_cache cache;
	struct rm_gpu hp = { .events = RM_EVENT_HOTPLUG }, nohp = { 0 };
	const uint8_t cec = DP_CEC_TUNNELING_CAPABLE | DP_CEC_SNOOPING_CAPABLE;

	mem[DP_DPCD_REV] = 0x12;
	mem[DP_DOWNSTREAMPORT_PRESENT] = DP_DWN_STRM_PORT_PRESENT;
	mem[DP_CEC_TUNNELING_CAPABILITY] = cec;

	/* probe and no cache: always the full read */
	CHECK(scan(NULL, &hp, 0x100, 0) == cec && full_probe && d.is_branch);
	CHECK(scan(NULL, &hp, 0x100, 0) == cec && full_probe);

	/* a known CEC adapter: one 1-byte read of DP_CEC_TUNNELING_CAPABILITY */
	CHECK(scan(&cache, &hp, 0x100, 0) == cec && full_probe);
	CHECK(scan(&cache, &hp, 0x100, 0) == cec && !full_probe && n_xfers == 1);

	/* its EDID changed (another TV): full probe */
	CHECK(scan(&cache, &hp, 0x100, 1) == cec && full_probe);
	CHECK(scan(&cache, &hp, 0x100, 1) == cec && !full_probe);

	/* the capability changed (adapter swapped unseen): full probe, new value */
	mem[DP_CEC_TUNNELING_CAPABILITY] = DP_CEC_TUNNELING_CAPABLE;
	CHECK(scan(&cache, &hp, 0x100, 1) == DP_CEC_TUNNELING_CAPABLE && full_probe);
	CHECK(scan(&cache, &hp, 0x100, 1) == DP_CEC_TUNNELING_CAPABLE && !full_probe);

	/* the presence read fails: not CEC capable this scan, full probe next time */
	fail = true;
	CHECK(scan(&cache, &hp, 0x100, 1) == 0xff && n_xfers > 0);
	fail = false;
	CHECK(scan(&cache, &hp, 0x100, 1) == DP_CEC_TUNNELING_CAPABLE && full_probe);

	/* a display without CEC on a GPU with hotplug events: no AUX at all once known */
	discover_cache_forget(&cache);
	mem[DP_CEC_TUNNELING_CAPABILITY] = 0;
	CHECK(scan(&cache, &hp, 0x200, 0) == 0 && full_probe);
	CHECK(scan(&cache, &hp, 0x200, 0) == 0 && n_xfers == 0);
	/* until hotplug */
	discover_cache_forget(&cache);
	CHECK(scan(&cache, &hp, 0x200, 0) == 0 && full_probe);
	/* or until it was not connected in a scan */
	scan(&cache, &hp, 0x400, 0);
	CHECK(scan(&cache, &hp, 0x200, 0) == 0 && full_probe);

	/* without hotplug events it gets the 1-byte read, and is found when it gains CEC */
	discover_cache_forget(&cache);
	CHECK(scan(&cache, &nohp, 0x200, 0) == 0 && full_probe);
	CHECK(scan(&cache, &nohp, 0x200, 0) == 0 && n_xfers == 1);
	mem[DP_CEC_TUNNELING_CAPABILITY] = cec;
	CHECK(scan(&cache, &nohp, 0x200, 0) == cec && full_probe);

	/* the same display id on another GPU is another display */
	discover_cache_forget(&cache);
	scan(&cache, &hp, 0x100, 0);
	CHECK(scan(&cache, &nohp, 0x100, 0) == cec && full_probe);

	return test_done("test_discover");
}
