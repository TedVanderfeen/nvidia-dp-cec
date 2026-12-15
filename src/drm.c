/* SPDX-License-Identifier: MIT */
#include "drm.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int card_on_pci(const char *sysfs_drm, unsigned card_no, const char *pci_name)
{
	char path[PATH_MAX], target[PATH_MAX];
	ssize_t n;
	const char *base;

	snprintf(path, sizeof(path), "%s/card%u/device", sysfs_drm, card_no);
	n = readlink(path, target, sizeof(target) - 1);
	if (n < 0)
		return 0;
	target[n] = '\0';
	base = strrchr(target, '/');
	return strcmp(base ? base + 1 : target, pci_name) == 0;
}

static ssize_t read_file(const char *path, uint8_t *buf, size_t max)
{
	int fd = open(path, O_RDONLY | O_CLOEXEC);
	size_t total = 0;

	if (fd < 0)
		return -errno;
	while (total < max) {
		ssize_t n = read(fd, buf + total, max - total);

		if (n < 0 && errno == EINTR)
			continue;
		if (n <= 0)
			break;
		total += (size_t)n;
	}
	close(fd);
	return (ssize_t)total;
}

int drm_find_connector(const char *sysfs_drm, const struct nv_pci_info *pci, const uint8_t *edid,
		       size_t edid_len, struct drm_connector_ref *out)
{
	uint8_t buf[NV0073_CTRL_SPECIFIC_GET_EDID_MAX_EDID_BYTES + 1];
	char pci_name[32], path[PATH_MAX];
	unsigned matches = 0;
	struct dirent *de;
	DIR *dir;

	if (!edid_len)
		return -ENOENT;
	snprintf(pci_name, sizeof(pci_name), "%04x:%02x:%02x.%x", pci->domain, pci->bus, pci->slot,
		 pci->function);
	dir = opendir(sysfs_drm);
	if (!dir)
		return -errno;

	while ((de = readdir(dir))) {
		unsigned card_no;
		int pos = 0;
		ssize_t n;

		/* connectors are cardN-<type>-<index>; skip cardN and renderDN */
		if (sscanf(de->d_name, "card%u-%n", &card_no, &pos) != 1 || pos == 0)
			continue;
		if (!card_on_pci(sysfs_drm, card_no, pci_name))
			continue;
		snprintf(path, sizeof(path), "%s/%s/edid", sysfs_drm, de->d_name);
		n = read_file(path, buf, sizeof(buf));
		if (n != (ssize_t)edid_len || memcmp(buf, edid, edid_len) != 0)
			continue;

		snprintf(path, sizeof(path), "%s/%s/connector_id", sysfs_drm, de->d_name);
		char id[16] = "";
		n = read_file(path, (uint8_t *)id, sizeof(id) - 1);
		if (n <= 0)
			continue; /* kernels without connector_id: can't report connector info */
		if (++matches == 1) {
			out->card_no = card_no;
			out->connector_id = (uint32_t)strtoul(id, NULL, 10);
			snprintf(out->name, sizeof(out->name), "%s", de->d_name);
		}
	}
	closedir(dir);
	return matches == 1 ? 0 : matches ? -EEXIST : -ENOENT;
}
