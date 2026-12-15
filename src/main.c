/* SPDX-License-Identifier: MIT */
#include <ctype.h>
#include <errno.h>
#include <getopt.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "discover.h"
#include "edid.h"
#include "log.h"
#include "rm.h"

static void usage(FILE *f)
{
	fputs("Usage: nvidia-dp-cec-helper [-v] [COMMAND]\n"
	      "\n"
	      "Commands:\n"
	      "  probe   List connected DisplayPort displays and their CEC tunneling\n"
	      "          support (read-only; default)\n"
	      "\n"
	      "Options:\n"
	      "  -v      Debug logging\n"
	      "  -h      Show this help\n", f);
}

static void print_ident(const uint8_t *ident)
{
	char id[7];
	unsigned n = 0;

	for (unsigned i = 3; i < 9 && ident[i]; i++)
		id[n++] = isprint(ident[i]) ? (char)ident[i] : '?';
	id[n] = '\0';
	/* vendors use both decimal and hex for the firmware revision; show both like the kernel */
	printf("%s (OUI %02x%02x%02x, HW %u.%u, FW %u.%u / 0x%02x.0x%02x)", n ? id : "unnamed",
	       ident[0], ident[1], ident[2], ident[9] >> 4, ident[9] & 0xf, ident[10], ident[11],
	       ident[10], ident[11]);
}

static void print_display(const struct dp_display *d)
{
	static const char *const ds_type[] = { "DP", "VGA", "DVI", "HDMI", "other", "none",
					       "DP++", "wireless" };
	uint16_t pa;
	char mfr[4];

	printf("  DP display 0x%08x: ", d->display_id);
	if (d->aux_error) {
		printf("DPCD unreadable (%s)\n", strerror(-d->aux_error));
		return;
	}
	printf("DPCD %u.%u, %s ", d->caps[0] >> 4, d->caps[0] & 0xf, d->is_branch ? "adapter" : "sink");
	print_ident(d->ident);
	if (d->is_branch)
		printf(" -> %s", ds_type[d->ds_port0 & DP_DS_PORT_TYPE_MASK]);
	putchar('\n');

	if (dp_display_cec_capable(d))
		printf("    CEC tunneling: yes%s%s\n",
		       d->cec_cap & DP_CEC_SNOOPING_CAPABLE ? ", snooping" : "",
		       d->cec_cap & DP_CEC_MULTIPLE_LA_CAPABLE ? ", multiple logical addresses" : "");
	else
		printf("    CEC tunneling: no\n");

	if (d->drm_status == 0)
		printf("    DRM connector: %s (card %u, connector id %u)\n", d->drm.name, d->drm.card_no,
		       d->drm.connector_id);
	else
		printf("    DRM connector: %s\n", d->drm_status == -EEXIST ?
		       "ambiguous (several connectors have this EDID)" : "not found");

	if (!d->edid_len) {
		printf("    EDID: not cached by the driver\n");
		return;
	}
	printf("    EDID: %u bytes", d->edid_len);
	if (edid_manufacturer(d->edid, d->edid_len, mfr) == 0)
		printf(", manufacturer %s", mfr);
	if (edid_phys_addr(d->edid, d->edid_len, &pa) == 0)
		printf(", CEC physical address %x.%x.%x.%x", pa >> 12, (pa >> 8) & 0xf, (pa >> 4) & 0xf,
		       pa & 0xf);
	else
		printf(", no HDMI physical address");
	putchar('\n');
}

static int cmd_probe(void)
{
	static struct dp_display displays[DISCOVER_MAX];
	struct rm rm;
	unsigned n, cec = 0;

	if (geteuid() != 0) {
		log_err("must run as root: the NVIDIA driver only allows DisplayPort AUX access to root");
		return 2;
	}
	if (rm_open(&rm))
		return 2;

	printf("NVIDIA driver %s\n", rm.version);
	n = discover_dp_displays(&rm, displays, DISCOVER_MAX);
	for (unsigned g = 0; g < rm.n_gpus; g++) {
		struct rm_gpu *gpu = &rm.gpus[g];
		unsigned shown = 0;

		printf("GPU %04x:%02x:%02x.%u [%04x:%04x]%s\n", gpu->pci.domain, gpu->pci.bus,
		       gpu->pci.slot, gpu->pci.function, gpu->pci.vendor_id, gpu->pci.device_id,
		       gpu->h_disp ? "" : " (unavailable)");
		for (unsigned i = 0; i < n; i++) {
			if (displays[i].gpu != gpu)
				continue;
			print_display(&displays[i]);
			shown++;
			cec += dp_display_cec_capable(&displays[i]);
		}
		if (!shown && gpu->h_disp)
			printf("  no connected DisplayPort displays\n");
	}
	printf("%u CEC-capable adapter%s found\n", cec, cec == 1 ? "" : "s");
	rm_close(&rm);
	return 0;
}

int main(int argc, char **argv)
{
	const char *cmd = "probe";
	int opt;

	while ((opt = getopt(argc, argv, "vh")) != -1) {
		switch (opt) {
		case 'v':
			log_threshold = LOG_DEBUG;
			break;
		case 'h':
			usage(stdout);
			return 0;
		default:
			usage(stderr);
			return 2;
		}
	}
	if (optind < argc)
		cmd = argv[optind++];
	if (optind < argc) {
		usage(stderr);
		return 2;
	}
	if (strcmp(cmd, "probe") == 0)
		return cmd_probe();
	log_err("unknown command '%s'", cmd);
	usage(stderr);
	return 2;
}
