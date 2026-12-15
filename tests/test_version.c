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
	return test_done("test_version");
}
