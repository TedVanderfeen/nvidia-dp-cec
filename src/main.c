/* SPDX-License-Identifier: MIT */
#include <ctype.h>
#include <errno.h>
#include <getopt.h>
#include <signal.h>
#include <sys/resource.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include "aux_rm.h"
#include "cec_tunnel.h"
#include "discover.h"
#include "edid.h"
#include "log.h"
#include "rm.h"
#include "service.h"

static void usage(FILE *f)
{
	fputs("Usage: nvidia-dp-cec-helper [-v] [COMMAND]\n"
	      "\n"
	      "Commands:\n"
	      "  probe   List connected DisplayPort displays and their CEC tunneling\n"
	      "          support (read-only; default)\n"
	      "  run     Service: register CEC adapters with nvidia-dp-cec.ko and relay\n"
	      "          CEC traffic until SIGTERM\n"
	      "  bench [INTERVAL_MS [SECONDS]]\n"
	      "          Benchmark the poll loop: one 1-byte read of DPCD 0x3004 per\n"
	      "          interval (default 20 ms for 30 s) on the first CEC-capable adapter,\n"
	      "          then report CPU time (read-only)\n"
	      "  test-tx Debug: on the first CEC-capable adapter, temporarily enable\n"
	      "          tunneling as logical address 4, ask the TV for its power status\n"
	      "          and print the reply, then restore the adapter's previous state\n"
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
	n = discover_dp_displays(&rm, displays, DISCOVER_MAX, NULL);
	for (unsigned i = 0; i < n; i++)
		dp_display_find_connector(&displays[i]);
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

static volatile sig_atomic_t stop;

static void on_signal(int sig)
{
	(void)sig;
	stop = 1;
}

static double now_s(void)
{
	struct timespec ts;

	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (double)ts.tv_sec + (double)ts.tv_nsec / 1e9;
}

static void print_msg(const char *dir, double t, const uint8_t *msg, unsigned len)
{
	static const char *const power[] = { "on", "standby", "standby -> on", "on -> standby" };

	printf("  %7.3f s %s %x -> %x:", t, dir, msg[0] >> 4, msg[0] & 0xf);
	for (unsigned i = 0; i < len; i++)
		printf("%s%02x", i ? ":" : " ", msg[i]);
	if (len == 3 && msg[1] == 0x90)
		printf("  (Report Power Status: %s)", msg[2] < 4 ? power[msg[2]] : "?");
	putchar('\n');
}

/*
 * Debug check of the tunneling path on real hardware: logical address 4
 * (Playback 1) sends <Give Device Power Status> (0x8f) to the TV (0) and
 * listens for 2 s. The adapter's control and logical-address registers are
 * restored afterwards.
 */
static int cmd_test_tx(void)
{
	static struct dp_display displays[DISCOVER_MAX];
	static const uint8_t give_power_status[] = { 0x40, 0x8f };
	static const char *const tx_name[] = { "none", "sent (TV acknowledged)",
					       "line error", "not acknowledged" };
	struct dp_display *d = NULL;
	enum cect_tx_result tx = CECT_TX_NONE;
	uint8_t saved_ctl, saved_mask[2];
	struct cect_event ev;
	struct aux_rm a;
	struct rm rm;
	unsigned n, rx_count = 0;
	double t0;
	int ret, rc = 1;

	if (geteuid() != 0) {
		log_err("must run as root: the NVIDIA driver only allows DisplayPort AUX access to root");
		return 2;
	}
	if (rm_open(&rm))
		return 2;
	n = discover_dp_displays(&rm, displays, DISCOVER_MAX, NULL);
	for (unsigned i = 0; i < n && !d; i++)
		if (dp_display_cec_capable(&displays[i]))
			d = &displays[i];
	if (!d) {
		log_err("no CEC-capable adapter found");
		rm_close(&rm);
		return 2;
	}
	dp_display_find_connector(d);
	printf("adapter: display 0x%08x%s%s\n", d->display_id, d->drm_status == 0 ? " on " : "",
	       d->drm_status == 0 ? d->drm.name : "");

	aux_rm_init(&a, &rm, d->gpu, d->display_id);
	if (aux_read(&a.chan, DP_CEC_TUNNELING_CONTROL, &saved_ctl, 1) ||
	    aux_read(&a.chan, DP_CEC_LOGICAL_ADDRESS_MASK, saved_mask, 2)) {
		log_err("cannot read the adapter's CEC state");
		rm_close(&rm);
		return 2;
	}
	printf("saved state: control 0x%02x, logical address mask 0x%04x\n", saved_ctl,
	       saved_mask[0] | saved_mask[1] << 8);

	signal(SIGINT, on_signal);
	signal(SIGTERM, on_signal);

	ret = cect_enable(&a.chan, true, false);
	if (!ret)
		ret = cect_set_log_addr_mask(&a.chan, 1u << 4);
	if (!ret)
		ret = cect_poll(&a.chan, &ev); /* drop anything stale */
	if (ret) {
		log_err("cannot enable CEC tunneling: %s", strerror(-ret));
		goto restore;
	}

	t0 = now_s();
	print_msg("tx", 0, give_power_status, sizeof(give_power_status));
	ret = cect_transmit(&a.chan, give_power_status, sizeof(give_power_status), 2);
	if (ret) {
		log_err("transmit failed: %s", strerror(-ret));
		goto restore;
	}

	while (!stop && now_s() - t0 < 2.0) {
		struct timespec ten_ms = { 0, 10 * 1000 * 1000 };

		nanosleep(&ten_ms, NULL);
		ret = cect_poll(&a.chan, &ev);
		if (ret) {
			log_warn("poll failed: %s", strerror(-ret));
			continue;
		}
		if (ev.tx != CECT_TX_NONE) {
			tx = ev.tx;
			printf("  %7.3f s tx result: %s\n", now_s() - t0, tx_name[tx]);
		}
		if (ev.rx_overflow)
			printf("  %7.3f s rx overflow (a message was dropped)\n", now_s() - t0);
		if (ev.rx) {
			print_msg("rx", now_s() - t0, ev.rx_msg, ev.rx_len);
			rx_count++;
			if (ev.rx_len == 3 && ev.rx_msg[0] == 0x04 && ev.rx_msg[1] == 0x90)
				rc = 0;
		}
	}
	if (tx == CECT_TX_NONE)
		printf("no transmit result within 2 s\n");
	printf("%u message%s received; %s\n", rx_count, rx_count == 1 ? "" : "s",
	       rc == 0 ? "the TV answered" : "no power-status reply from the TV");

restore:
	/*
	 * Control first, so tunneling ends up in its previous state even if the
	 * mask write fails. The mask keeps the broadcast bit, as drm_dp_cec.c
	 * always does: the CH7218 times out on writes that clear it (tracker F11).
	 */
	saved_mask[1] |= 1u << (CEC_LOG_ADDR_BROADCAST - 8);
	if (aux_write(&a.chan, DP_CEC_TUNNELING_CONTROL, &saved_ctl, 1) ||
	    aux_write(&a.chan, DP_CEC_LOGICAL_ADDRESS_MASK, saved_mask, 2))
		log_err("could not restore the adapter's CEC state");
	else
		printf("restored adapter state: control 0x%02x, logical address mask 0x%04x\n",
		       saved_ctl, saved_mask[0] | saved_mask[1] << 8);
	rm_close(&rm);
	return ret && rc ? 2 : rc;
}

static double tv_s(struct timeval tv)
{
	return (double)tv.tv_sec + (double)tv.tv_usec / 1e6;
}

static int cmd_bench(unsigned interval_ms, unsigned seconds)
{
	static struct dp_display displays[DISCOVER_MAX];
	struct dp_display *d = NULL;
	struct rusage before, after;
	struct timespec iv = { interval_ms / 1000, (long)(interval_ms % 1000) * 1000000L };
	unsigned long polls = 0, errors = 0;
	double t0, busy = 0, wall, user, sys;
	struct aux_rm a;
	struct rm rm;
	unsigned n;

	if (geteuid() != 0) {
		log_err("must run as root: the NVIDIA driver only allows DisplayPort AUX access to root");
		return 2;
	}
	if (rm_open(&rm))
		return 2;
	n = discover_dp_displays(&rm, displays, DISCOVER_MAX, NULL);
	for (unsigned i = 0; i < n && !d; i++)
		if (dp_display_cec_capable(&displays[i]))
			d = &displays[i];
	if (!d) {
		log_err("no CEC-capable adapter found");
		rm_close(&rm);
		return 2;
	}
	aux_rm_init(&a, &rm, d->gpu, d->display_id);

	getrusage(RUSAGE_SELF, &before);
	t0 = now_s();
	while (now_s() - t0 < seconds) {
		uint8_t flags;
		double t;

		nanosleep(&iv, NULL);
		t = now_s();
		if (aux_read(&a.chan, DP_CEC_TUNNELING_IRQ_FLAGS, &flags, 1))
			errors++;
		busy += now_s() - t;
		polls++;
	}
	wall = now_s() - t0;
	getrusage(RUSAGE_SELF, &after);
	user = tv_s(after.ru_utime) - tv_s(before.ru_utime);
	sys = tv_s(after.ru_stime) - tv_s(before.ru_stime);
	printf("c    interval %u ms: %lu polls (%lu errors) in %.1f s, mean call %.3f ms, user %.3f s, "
	       "system %.3f s, CPU %.2f %%\n", interval_ms, polls, errors, wall,
	       busy * 1e3 / (double)(polls ? polls : 1), user, sys, (user + sys) / wall * 100.0);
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
	if (strcmp(cmd, "bench") == 0) {
		unsigned interval = optind < argc ? (unsigned)strtoul(argv[optind++], NULL, 10) : 20;
		unsigned seconds = optind < argc ? (unsigned)strtoul(argv[optind++], NULL, 10) : 30;

		if (optind < argc || !interval || !seconds) {
			usage(stderr);
			return 2;
		}
		return cmd_bench(interval, seconds);
	}
	if (optind < argc) {
		usage(stderr);
		return 2;
	}
	if (strcmp(cmd, "probe") == 0)
		return cmd_probe();
	if (strcmp(cmd, "test-tx") == 0)
		return cmd_test_tx();
	if (strcmp(cmd, "run") == 0)
		return service_run();
	log_err("unknown command '%s'", cmd);
	usage(stderr);
	return 2;
}
