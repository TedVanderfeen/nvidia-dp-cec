/* SPDX-License-Identifier: MIT */
/* AUX backend over NV0073_CTRL_CMD_DP_AUXCH_CTRL. */
#ifndef AUX_RM_H
#define AUX_RM_H

#include "aux.h"
#include "rm.h"

struct aux_rm {
	struct rm *rm;
	struct rm_gpu *gpu;
	uint32_t display_id;
	struct aux_chan chan;
};

void aux_rm_init(struct aux_rm *a, struct rm *rm, struct rm_gpu *gpu, uint32_t display_id);

#endif
