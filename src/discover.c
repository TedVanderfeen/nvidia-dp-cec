/* SPDX-License-Identifier: MIT */
#include "discover.h"

#include <errno.h>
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

static void probe_dpcd(struct aux_chan *aux, struct dp_display *d)
{
	int ret = aux_read(aux, DP_DPCD_REV, d->caps, sizeof(d->caps));

	if (ret) {
		d->aux_error = ret;
		return;
	}
	d->is_branch = d->caps[DP_DOWNSTREAMPORT_PRESENT] & DP_DWN_STRM_PORT_PRESENT;
	if (d->is_branch)
		aux_read(aux, DP_DOWNSTREAM_PORT_0, &d->ds_port0, 1);
	aux_read(aux, d->is_branch ? DP_BRANCH_OUI : DP_SINK_OUI, d->ident, sizeof(d->ident));
	d->aux_error = aux_read(aux, DP_CEC_TUNNELING_CAPABILITY, &d->cec_cap, 1);
}

/* FNV-1a: tells a changed EDID from the cached one */
static uint32_t edid_hash(const struct dp_display *d)
{
	uint32_t h = 2166136261u;

	for (uint32_t i = 0; i < d->edid_len; i++)
		h = (h ^ d->edid[i]) * 16777619u;
	return h;
}

void discover_probe(struct discover_cache *cache, struct aux_chan *aux, struct dp_display *d)
{
	struct discover_known *k = NULL;
	uint32_t hash;
	uint8_t cap;

	if (!cache) {
		probe_dpcd(aux, d);
		return;
	}
	hash = edid_hash(d);
	for (unsigned i = 0; i < cache->n && !k; i++)
		if (cache->known[i].gpu == d->gpu && cache->known[i].display_id == d->display_id)
			k = &cache->known[i];
	if (k && k->edid_hash == hash) {
		if (!(k->cec_cap & DP_CEC_TUNNELING_CAPABLE) && (d->gpu->events & RM_EVENT_HOTPLUG)) {
			d->cec_cap = k->cec_cap;
			k->seen = true;
			return;
		}
		d->aux_error = aux_read(aux, DP_CEC_TUNNELING_CAPABILITY, &cap, 1);
		if (!d->aux_error && cap == k->cec_cap) {
			d->cec_cap = cap;
			k->seen = true;
			return;
		}
		if (d->aux_error) {
			*k = cache->known[--cache->n]; /* unreadable: probe in full next time */
			return;
		}
		log_debug("display 0x%x: CEC capability 0x%02x, was 0x%02x", d->display_id, cap,
			  k->cec_cap);
	}
	probe_dpcd(aux, d);
	if (d->aux_error) {
		if (k)
			*k = cache->known[--cache->n];
		return;
	}
	if (!k) {
		if (cache->n == DISCOVER_MAX)
			return;
		k = &cache->known[cache->n++];
	}
	*k = (struct discover_known){
		.gpu = d->gpu,
		.display_id = d->display_id,
		.edid_hash = hash,
		.cec_cap = d->cec_cap,
		.seen = true,
	};
}

void discover_cache_sweep(struct discover_cache *cache)
{
	for (unsigned i = 0; i < cache->n;) {
		if (cache->known[i].seen) {
			cache->known[i++].seen = false;
		} else {
			cache->known[i] = cache->known[--cache->n];
		}
	}
}

static bool same_display_object(struct rm *rm, unsigned idx)
{
	for (unsigned i = 0; i < idx; i++)
		if (rm->gpus[i].h_disp == rm->gpus[idx].h_disp)
			return true;
	return false;
}

unsigned discover_dp_displays(struct rm *rm, struct dp_display *out, unsigned max,
			      struct discover_cache *cache)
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
			struct aux_rm a;

			memset(d, 0, sizeof(*d));
			d->gpu = gpu;
			d->display_id = id;
			d->drm_status = -ENOENT;
			read_edid(rm, d);
			aux_rm_init(&a, rm, gpu, id);
			discover_probe(cache, &a.chan, d);
		}
	}
	if (cache)
		discover_cache_sweep(cache);
	return n;
}
