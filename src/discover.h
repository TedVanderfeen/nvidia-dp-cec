/* SPDX-License-Identifier: MIT */
/* Find connected DisplayPort displays and their CEC tunneling capability. */
#ifndef DISCOVER_H
#define DISCOVER_H

#include <stdbool.h>
#include <stdint.h>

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
	int drm_status;                /* drm_find_connector() result */
	struct drm_connector_ref drm;  /* valid if drm_status == 0 */
};

/* Fill out[] with every connected DP display on every GPU. Returns the count. */
unsigned discover_dp_displays(struct rm *rm, struct dp_display *out, unsigned max);

static inline bool dp_display_cec_capable(const struct dp_display *d)
{
	return d->aux_error == 0 && (d->cec_cap & DP_CEC_TUNNELING_CAPABLE);
}

#endif
