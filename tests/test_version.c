/* SPDX-License-Identifier: MIT */
#include <errno.h>
#include <string.h>

#include "check.h"
#include "rm.h"

int main(void)
{
	char v[64];
	unsigned major = 0;

	CHECK(rm_parse_driver_version("NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  "
				      "620.85.02  Release Build  (root@)  \n", v, sizeof(v), &major) == 0);
	CHECK(strcmp(v, "620.85.02") == 0 && major == 620);
	CHECK(rm_parse_driver_version("NVRM version: NVIDIA UNIX x86_64 Kernel Module  535.98  Tue Aug",
				      v, sizeof(v), &major) == 0);
	CHECK(strcmp(v, "535.98") == 0 && major == 535);
	CHECK(rm_parse_driver_version("no version here", v, sizeof(v), &major) == -ENOENT);
	CHECK(rm_parse_driver_version("x 1.2.3", v, 4, &major) == -ENAMETOOLONG);

	/* GET_SUPPORTED/GET_CONNECT_STATE were renumbered in 555 (tracker F64) */
	struct rm_system_ctrl c;

	c = rm_system_ctrl_for_major(535);
	CHECK(c.get_supported == 0x730120 && c.get_connect_state == 0x730122);
	c = rm_system_ctrl_for_major(550);
	CHECK(c.get_supported == 0x730120 && c.get_connect_state == 0x730122);
	c = rm_system_ctrl_for_major(554);
	CHECK(c.get_supported == 0x730120 && c.get_connect_state == 0x730122);
	c = rm_system_ctrl_for_major(555);
	CHECK(c.get_supported == 0x730107 && c.get_connect_state == 0x730108);
	c = rm_system_ctrl_for_major(620);
	CHECK(c.get_supported == 0x730107 && c.get_connect_state == 0x730108);
	return test_done("test_version");
}
