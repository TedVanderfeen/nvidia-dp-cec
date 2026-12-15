/* SPDX-License-Identifier: MIT */
/* Find connected DisplayPort displays and their CEC tunneling capability. */
#ifndef DISCOVER_H
#define DISCOVER_H

#include <stdbool.h>
#include <stdint.h>

#include "aux.h"
#include "dpcd.h"
#include "drm.h"
#include "nvrm/nvrm.h"
#include "rm.h"

#define DISCOVER_MAX 32u

struct dp_display {
	struct rm_gpu *gpu;
	uint32_t display_id;
	int aux_error;                 /* 0, or -errno if the DPCD could not be read */
	uint8_t caps[DP_RECEIVER_CAP_SIZE];
	bool is_branch;                /* DOWNSTREAMPORT_PRESENT: a converter/hub */
	uint8_t ds_port0;              /* DOWNSTREAM_PORT_0 (branch only) */
	uint8_t ident[DP_DEVICE_ID_LEN];  /* branch (or sink) OUI, ID, HW/SW rev */
	uint8_t cec_cap;               /* DP_CEC_TUNNELING_CAPABILITY */
	uint32_t edid_len;             /* 0 if RM had no EDID cached */
	uint8_t edid[NV0073_CTRL_SPECIFIC_GET_EDID_MAX_EDID_BYTES];
	int drm_status;                /* dp_display_find_connector(); -ENOENT until then */
	struct drm_connector_ref drm;  /* valid if drm_status == 0 */
};

/*
 * DPCD results of earlier scans, so a rescan reads little or nothing from a
 * display it already knows (review E2b):
 * - a known CEC tunneling adapter: only DP_CEC_TUNNELING_CAPABILITY (1 byte);
 * - a known display without CEC tunneling: nothing while its GPU delivers
 *   hotplug events, otherwise that same 1-byte read.
 * A display is probed in full again when it is new, its EDID changed, that
 * 1-byte read fails or differs, it was not connected in a scan, or after
 * discover_cache_forget() (hotplug). Zero-initialise it.
 */
struct discover_cache {
	unsigned n;
	struct discover_known {
		struct rm_gpu *gpu;
		uint32_t display_id;
		uint32_t edid_hash;
		uint8_t cec_cap;
		bool seen;             /* in the current scan */
	} known[DISCOVER_MAX];
};

/*
 * Fill out[] with every connected DP display on every GPU. Returns the count.
 * cache: NULL probes every display in full.
 */
unsigned discover_dp_displays(struct rm *rm, struct dp_display *out, unsigned max,
			      struct discover_cache *cache);

static inline void discover_cache_forget(struct discover_cache *cache)
{
	cache->n = 0;
}

/*
 * One display of a scan, for discover_dp_displays() and tests: d's gpu,
 * display_id and EDID are set; fills the DPCD fields through aux, using and
 * updating cache (NULL: full probe).
 */
void discover_probe(struct discover_cache *cache, struct aux_chan *aux, struct dp_display *d);

/* End of a scan: forget the displays discover_probe() did not see. */
void discover_cache_sweep(struct discover_cache *cache);

/* Look up d's DRM connector by EDID (sysfs reads, so only where needed, review E2c). */
static inline void dp_display_find_connector(struct dp_display *d)
{
	d->drm_status = drm_find_connector(DRM_SYSFS, &d->gpu->pci, d->edid, d->edid_len, &d->drm);
}

static inline bool dp_display_cec_capable(const struct dp_display *d)
{
	return d->aux_error == 0 && (d->cec_cap & DP_CEC_TUNNELING_CAPABLE);
}

#endif
