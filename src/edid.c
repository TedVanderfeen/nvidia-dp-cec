/* SPDX-License-Identifier: MIT */
#include "edid.h"

#include <errno.h>
#include <string.h>

static const uint8_t edid_header[8] = { 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00 };

static int edid_valid_base(const uint8_t *edid, size_t len)
{
	return len >= EDID_BLOCK && memcmp(edid, edid_header, sizeof(edid_header)) == 0;
}

int edid_manufacturer(const uint8_t *edid, size_t len, char out[4])
{
	unsigned id;

	if (!edid_valid_base(edid, len))
		return -EINVAL;
	id = (unsigned)edid[8] << 8 | edid[9];
	out[0] = (char)('@' + ((id >> 10) & 0x1f));
	out[1] = (char)('@' + ((id >> 5) & 0x1f));
	out[2] = (char)('@' + (id & 0x1f));
	out[3] = '\0';
	return 0;
}

int edid_phys_addr(const uint8_t *edid, size_t len, uint16_t *pa)
{
	size_t blocks;

	if (!edid_valid_base(edid, len))
		return -EINVAL;
	blocks = 1u + edid[126];
	if (blocks * EDID_BLOCK > len)
		blocks = len / EDID_BLOCK;

	for (size_t b = 1; b < blocks; b++) {
		const uint8_t *ext = edid + b * EDID_BLOCK;
		unsigned dtd_start = ext[2];

		if (ext[0] != 0x02) /* CTA-861 extension tag */
			continue;
		if (dtd_start < 4) /* 0: no data blocks or DTDs; 4: no data blocks */
			continue;
		if (dtd_start > EDID_BLOCK - 1)
			dtd_start = EDID_BLOCK - 1;

		for (unsigned i = 4; i < dtd_start;) {
			unsigned tag = ext[i] >> 5, n = ext[i] & 0x1f;

			if (i + 1 + n > dtd_start)
				return -EINVAL;
			if (tag == 3 && n >= 5 && ext[i + 1] == 0x03 && ext[i + 2] == 0x0c &&
			    ext[i + 3] == 0x00) {
				*pa = (uint16_t)(ext[i + 4] << 8 | ext[i + 5]);
				return 0;
			}
			i += 1 + n;
		}
	}
	return -ENOENT;
}
