/* SPDX-License-Identifier: MIT */
#ifndef EDID_H
#define EDID_H

#include <stddef.h>
#include <stdint.h>

#define EDID_BLOCK 128u

/*
 * CEC physical address from the HDMI Vendor-Specific Data Block (IEEE OUI
 * 00-0C-03) in the first CTA-861 extension block. 0 on success, -ENOENT if
 * the EDID has none, -EINVAL if malformed.
 */
int edid_phys_addr(const uint8_t *edid, size_t len, uint16_t *pa);

/* Three-letter manufacturer ID from the base block, NUL-terminated. */
int edid_manufacturer(const uint8_t *edid, size_t len, char out[4]);

#endif
