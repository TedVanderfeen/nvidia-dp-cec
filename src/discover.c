/* SPDX-License-Identifier: MIT */
#include "discover.h"

#include <string.h>

#include "aux_rm.h"
#include "log.h"

static void read_edid(struct rm *rm, struct dp_display *d)
{
	struct nv0073_ctrl_specific_get_edid_v2_params p = {
		.sub_device_instance = d->gpu->sub_device_instance,
		.display_id = d->display_id,
		.buffer_size = sizeof(p.edid_buffer),
		.flags = NV0073_CTRL_SPECIFIC_GET_EDID_FLAGS_COPY_CACHE_YES, /* no DDC traffic */
	};
	uint32_t st;

	st = rm_ctrl(rm, d->gpu->h_disp, NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2, &p, sizeof(p));
	if (st != NV_OK || p.buffer_size > sizeof(d->edid)) {
		log_debug("display 0x%x: no cached EDID (status 0x%x)", d->display_id, st);
		d->edid_len = 0;
		return;
	}
	d->edid_len = p.buffer_size;
	memcpy(d->edid, p.edid_buffer, p.buffer_size);
}

static void probe_dpcd(struct rm *rm, struct dp_display *d)
{
	struct aux_rm a;
	int ret;

	aux_rm_init(&a, rm, d->gpu, d->display_id);
	ret = aux_read(&a.chan, DP_DPCD_REV, d->caps, sizeof(d->caps));
	if (ret) {
		d->aux_error = ret;
		return;
	}
	d->is_branch = d->caps[DP_DOWNSTREAMPORT_PRESENT] & DP_DWN_STRM_PORT_PRESENT;
	if (d->is_branch)
		aux_read(&a.chan, DP_DOWNSTREAM_PORT_0, &d->ds_port0, 1);
	aux_read(&a.chan, d->is_branch ? DP_BRANCH_OUI : DP_SINK_OUI, d->ident, sizeof(d->ident));
	d->aux_error = aux_read(&a.chan, DP_CEC_TUNNELING_CAPABILITY, &d->cec_cap, 1);
}

static bool same_display_object(struct rm *rm, unsigned idx)
{
	for (unsigned i = 0; i < idx; i++)
		if (rm->gpus[i].h_disp == rm->gpus[idx].h_disp)
			return true;
	return false;
}

unsigned discover_dp_displays(struct rm *rm, struct dp_display *out, unsigned max)
{
	unsigned n = 0;

	for (unsigned g = 0; g < rm->n_gpus && n < max; g++) {
		struct rm_gpu *gpu = &rm->gpus[g];
		struct nv0073_ctrl_system_get_supported_params sup = {
			.sub_device_instance = gpu->sub_device_instance,
		};
		struct nv0073_ctrl_system_get_connect_state_params cs = {
			.sub_device_instance = gpu->sub_device_instance,
			.flags = NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_METHOD_CACHED |
				 NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_DDC_DISABLE |
				 NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_LOAD_DISABLE,
		};
		uint32_t st;

		if (!gpu->h_disp || same_display_object(rm, g))
			continue;

		st = rm_ctrl(rm, gpu->h_disp, NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED, &sup, sizeof(sup));
		if (st != NV_OK) {
			log_warn("GPU 0x%x: GET_SUPPORTED status 0x%x", gpu->gpu_id, st);
			continue;
		}
		cs.display_mask = sup.display_mask;
		st = rm_ctrl(rm, gpu->h_disp, NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE, &cs, sizeof(cs));
		if (st != NV_OK) {
			log_warn("GPU 0x%x: GET_CONNECT_STATE status 0x%x", gpu->gpu_id, st);
			continue;
		}
		log_debug("GPU 0x%x: displays 0x%x, connected 0x%x", gpu->gpu_id, sup.display_mask,
			  cs.display_mask);

		for (unsigned bit = 0; bit < 32 && n < max; bit++) {
			uint32_t id = 1u << bit;
			struct nv0073_ctrl_specific_or_get_info_params orp = {
				.sub_device_instance = gpu->sub_device_instance,
				.display_id = id,
			};

			if (!(cs.display_mask & id))
				continue;
			st = rm_ctrl(rm, gpu->h_disp, NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO, &orp, sizeof(orp));
			if (st != NV_OK) {
				log_warn("display 0x%x: OR_GET_INFO status 0x%x%s", id, st,
					 st == NV_ERR_INSUFFICIENT_PERMISSIONS ? " (run as root)" : "");
				continue;
			}
			if (orp.type != NV0073_CTRL_SPECIFIC_OR_TYPE_SOR ||
			    (orp.protocol != NV0073_CTRL_SPECIFIC_OR_PROTOCOL_SOR_DP_A &&
			     orp.protocol != NV0073_CTRL_SPECIFIC_OR_PROTOCOL_SOR_DP_B))
				continue;

			struct dp_display *d = &out[n++];

			memset(d, 0, sizeof(*d));
			d->gpu = gpu;
			d->display_id = id;
			probe_dpcd(rm, d);
			read_edid(rm, d);
			d->drm_status = drm_find_connector(DRM_SYSFS, &gpu->pci, d->edid, d->edid_len, &d->drm);
		}
	}
	return n;
}
