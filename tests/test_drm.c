/* SPDX-License-Identifier: MIT */
/* drm_find_connector() against a fake /sys/class/drm tree. */
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#include "check.h"
#include "drm.h"

static char root[64];

static void put(const char *rel, const void *data, size_t len)
{
	char path[PATH_MAX];
	FILE *f;

	snprintf(path, sizeof(path), "%s/%s", root, rel);
	f = fopen(path, "w");
	fwrite(data, 1, len, f);
	fclose(f);
}

static void dir(const char *rel)
{
	char path[PATH_MAX];

	snprintf(path, sizeof(path), "%s/%s", root, rel);
	mkdir(path, 0755);
}

static void card(unsigned n, const char *pci)
{
	char rel[64], target[PATH_MAX], link[PATH_MAX];

	snprintf(rel, sizeof(rel), "card%u", n);
	dir(rel);
	snprintf(target, sizeof(target), "%s/pci/%s", root, pci);
	snprintf(link, sizeof(link), "%s/card%u/device", root, n);
	CHECK(symlink(target, link) == 0);
}

static void connector(const char *name, const uint8_t *edid, size_t len, const char *id)
{
	char rel[128];

	dir(name);
	snprintf(rel, sizeof(rel), "%s/edid", name);
	put(rel, edid, len);
	snprintf(rel, sizeof(rel), "%s/connector_id", name);
	put(rel, id, strlen(id));
}

int main(void)
{
	struct nv_pci_info gpu0 = { .domain = 0, .bus = 1, .slot = 0, .function = 0 };
	struct nv_pci_info gpu1 = { .domain = 0, .bus = 0x41, .slot = 0, .function = 0 };
	uint8_t tv[256], mon[256], other[128];
	struct drm_connector_ref ref;

	memset(tv, 0x11, sizeof(tv));
	memset(mon, 0x22, sizeof(mon));
	memset(other, 0x33, sizeof(other));

	snprintf(root, sizeof(root), "/tmp/test_drm.XXXXXX");
	if (!mkdtemp(root))
		return 1;
	dir("pci");
	card(0, "0000:01:00.0");
	card(1, "0000:41:00.0");
	connector("card0-DP-1", tv, sizeof(tv), "1147\n");
	connector("card0-DP-2", (uint8_t *)"", 0, "1150\n");   /* disconnected: empty EDID */
	connector("card0-HDMI-A-1", other, sizeof(other), "1153\n");
	connector("card1-DP-3", mon, sizeof(mon), "77\n");
	dir("renderD128");

	/* unique match on the right GPU */
	CHECK(drm_find_connector(root, &gpu0, tv, sizeof(tv), &ref) == 0);
	CHECK(ref.card_no == 0 && ref.connector_id == 1147 && strcmp(ref.name, "card0-DP-1") == 0);

	/* the same EDID on another GPU's connector doesn't count */
	CHECK(drm_find_connector(root, &gpu1, tv, sizeof(tv), &ref) == -ENOENT);
	CHECK(drm_find_connector(root, &gpu1, mon, sizeof(mon), &ref) == 0 && ref.connector_id == 77);

	/* no EDID, or a different one, finds nothing */
	CHECK(drm_find_connector(root, &gpu0, tv, 0, &ref) == -ENOENT);
	CHECK(drm_find_connector(root, &gpu0, mon, sizeof(mon), &ref) == -ENOENT);

	/* a prefix of a longer EDID is not a match */
	CHECK(drm_find_connector(root, &gpu0, tv, 128, &ref) == -ENOENT);

	/* two identical monitors on one GPU are ambiguous */
	connector("card0-DP-4", tv, sizeof(tv), "1160\n");
	CHECK(drm_find_connector(root, &gpu0, tv, sizeof(tv), &ref) == -EEXIST);

	char cmd[PATH_MAX + 16];
	snprintf(cmd, sizeof(cmd), "rm -rf '%s'", root);
	if (system(cmd) != 0)
		return 1;
	return test_done("test_drm");
}
