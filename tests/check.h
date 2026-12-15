/* SPDX-License-Identifier: MIT */
/* Minimal test harness: CHECK() records failures, test_done() reports them. */
#ifndef CHECK_H
#define CHECK_H

#include <stdio.h>

static int check_failures;

#define CHECK(cond)                                                              \
	do {                                                                     \
		if (!(cond)) {                                                   \
			fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__,   \
				__LINE__, #cond);                                \
			check_failures++;                                        \
		}                                                                \
	} while (0)

static inline int test_done(const char *name)
{
	if (check_failures)
		fprintf(stderr, "%s: %d failure(s)\n", name, check_failures);
	else
		printf("%s: ok\n", name);
	return check_failures != 0;
}

#endif
