/* SPDX-License-Identifier: MIT */
#include <errno.h>
#include <string.h>

#include "check.h"
#include "edid.h"

static void base_block(uint8_t *e, uint8_t ext_count)
{
	static const uint8_t hdr[8] = { 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00 };

	memset(e, 0, EDID_BLOCK);
	memcpy(e, hdr, sizeof(hdr));
	e[8] = 0x50; /* "TCL": T=20 C=3 L=12 -> 0101 0000 0110 1100 */
	e[9] = 0x6c;
	e[126] = ext_count;
}

int main(void)
{
	uint8_t e[3 * EDID_BLOCK];
	uint16_t pa = 0;
	char mfr[4];

	/* CTA block: video data block, then HDMI VSDB with PA 2.0.0.0 */
	base_block(e, 1);
	memset(e + EDID_BLOCK, 0, EDID_BLOCK);
	{
		uint8_t *c = e + EDID_BLOCK;
		unsigned i = 4;

		c[0] = 0x02;
		c[1] = 0x03;
		c[i++] = 0x43; c[i++] = 0x10; c[i++] = 0x04; c[i++] = 0x03;        /* VDB, 3 SVDs */
		c[i++] = 0x65; c[i++] = 0x03; c[i++] = 0x0c; c[i++] = 0x00;        /* VSDB, 5 bytes */
		c[i++] = 0x20; c[i++] = 0x00;
		c[2] = (uint8_t)i;
	}
	CHECK(edid_phys_addr(e, 2 * EDID_BLOCK, &pa) == 0 && pa == 0x2000);
	CHECK(edid_manufacturer(e, EDID_BLOCK, mfr) == 0 && strcmp(mfr, "TCL") == 0);

	/* the VSDB may be in a later CTA block */
	memmove(e + 2 * EDID_BLOCK, e + EDID_BLOCK, EDID_BLOCK);
	memset(e + EDID_BLOCK, 0, EDID_BLOCK);
	e[EDID_BLOCK] = 0xf0; /* block map, not CTA */
	e[126] = 2;
	CHECK(edid_phys_addr(e, 3 * EDID_BLOCK, &pa) == 0 && pa == 0x2000);

	/* extension count larger than the buffer: only scan what we have */
	CHECK(edid_phys_addr(e, 2 * EDID_BLOCK, &pa) == -ENOENT);

	/* no extensions, or a CTA block without data blocks */
	base_block(e, 0);
	CHECK(edid_phys_addr(e, EDID_BLOCK, &pa) == -ENOENT);
	base_block(e, 1);
	memset(e + EDID_BLOCK, 0, EDID_BLOCK);
	e[EDID_BLOCK] = 0x02;
	e[EDID_BLOCK + 2] = 0;
	CHECK(edid_phys_addr(e, 2 * EDID_BLOCK, &pa) == -ENOENT);

	/* a data block running past the DTD offset is malformed */
	e[EDID_BLOCK + 2] = 6;
	e[EDID_BLOCK + 4] = 0x65;
	CHECK(edid_phys_addr(e, 2 * EDID_BLOCK, &pa) == -EINVAL);

	/* not an EDID */
	memset(e, 0, EDID_BLOCK);
	CHECK(edid_phys_addr(e, EDID_BLOCK, &pa) == -EINVAL);
	CHECK(edid_manufacturer(e, EDID_BLOCK, mfr) == -EINVAL);

	return test_done("test_edid");
}
