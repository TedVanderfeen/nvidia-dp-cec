/* SPDX-License-Identifier: MIT */
/*
 * Map a display to its DRM connector by EDID (tracker D11): the connector on
 * the same PCI device whose sysfs EDID is byte-identical.
 */
#ifndef DRM_H
#define DRM_H

#include <stddef.h>
#include <stdint.h>

#include "nvrm/nvrm.h"

#define DRM_SYSFS "/sys/class/drm"

struct drm_connector_ref {
	unsigned card_no;          /* N in /dev/dri/cardN */
	uint32_t connector_id;     /* DRM object id (sysfs connector_id) */
	char name[256];            /* e.g. card0-DP-1 (NAME_MAX + 1) */
};

/*
 * 0 and *out filled on a unique match; -ENOENT if no connector matches;
 * -EEXIST if several do (identical monitors), in which case *out is not
 * meaningful. sysfs_drm is DRM_SYSFS outside of tests.
 */
int drm_find_connector(const char *sysfs_drm, const struct nv_pci_info *pci, const uint8_t *edid,
		       size_t edid_len, struct drm_connector_ref *out);

#endif
