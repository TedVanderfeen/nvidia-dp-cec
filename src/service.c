/* SPDX-License-Identifier: MIT */
#include "service.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <time.h>
#include <unistd.h>

#include "aux_rm.h"
#include "cec_tunnel.h"
#include "discover.h"
#include "edid.h"
#include "log.h"
#include "nvidia-dp-cec.h"
#include "rm.h"

struct adapter {
	bool used;
	bool present;          /* seen connected in the last scan */
	struct rm_gpu *gpu;
	uint32_t display_id;
	uint32_t id;           /* module handle */
	struct aux_rm aux;
	uint16_t phys_addr;    /* last value sent to the module */
	bool enabled, snoop;
	uint16_t mask;
	bool tx_pending;
	double tx_started;
	double state_changed;  /* last enable/snoop/mask write */
	unsigned poll_errors;
};

static struct {
	struct rm rm;
	int ctl;
	struct adapter adapters[DISCOVER_MAX];
	struct dp_display scan[DISCOVER_MAX];
	bool irq;              /* RM signals DP IRQ_HPD on rm.ctl_fd (F16) */
	unsigned irq_misses;   /* consecutive adapter events found without an IRQ */
} svc;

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

static void fmt_msg(char *out, size_t size, const uint8_t *msg, unsigned len)
{
	size_t pos = 0;

	out[0] = '\0';
	for (unsigned i = 0; i < len && pos + 4 < size; i++)
		pos += (size_t)snprintf(out + pos, size - pos, "%s%02x", i ? ":" : "", msg[i]);
}

static void send_event(const struct nvdpcec_event *ev)
{
	if (write(svc.ctl, ev, sizeof(*ev)) != (ssize_t)sizeof(*ev))
		log_warn("event to module failed: %s", strerror(errno));
}

static void tx_done(struct adapter *a, uint32_t status)
{
	struct nvdpcec_event ev = { .type = NVDPCEC_EVT_TX_DONE, .id = a->id, .status = status };

	a->tx_pending = false;
	send_event(&ev);
}

static struct adapter *adapter_by_id(uint32_t id)
{
	for (unsigned i = 0; i < DISCOVER_MAX; i++)
		if (svc.adapters[i].used && svc.adapters[i].id == id)
			return &svc.adapters[i];
	return NULL;
}

static void set_phys_addr(struct adapter *a, uint16_t pa)
{
	struct nvdpcec_phys_addr p = { .id = a->id, .phys_addr = pa };

	if (pa == a->phys_addr)
		return;
	if (ioctl(svc.ctl, NVDPCEC_IOC_SET_PHYS_ADDR, &p) < 0) {
		log_warn("adapter %u: set physical address: %s", a->id, strerror(errno));
		return;
	}
	a->phys_addr = pa;
	if (pa == NVDPCEC_PHYS_ADDR_INVALID)
		log_info("adapter %u: display disconnected or no physical address", a->id);
	else
		log_info("adapter %u: physical address %x.%x.%x.%x", a->id, pa >> 12, (pa >> 8) & 0xf,
			 (pa >> 4) & 0xf, pa & 0xf);
}

static struct adapter *add_adapter(const struct dp_display *d)
{
	struct nvdpcec_adapter_add add = {
		.flags = NVDPCEC_ADD_HAS_PCI,
		.pci_domain = d->gpu->pci.domain,
		.pci_bus = d->gpu->pci.bus,
		.pci_devfn = (uint32_t)(d->gpu->pci.slot << 3 | d->gpu->pci.function),
	};
	struct adapter *a = NULL;

	for (unsigned i = 0; i < DISCOVER_MAX && !a; i++)
		if (!svc.adapters[i].used)
			a = &svc.adapters[i];
	if (!a)
		return NULL;

	snprintf(add.key, sizeof(add.key), "%04x:%02x:%02x.%x/dp-0x%08x", d->gpu->pci.domain,
		 d->gpu->pci.bus, d->gpu->pci.slot, d->gpu->pci.function, d->display_id);
	if (d->cec_cap & DP_CEC_SNOOPING_CAPABLE)
		add.caps |= NVDPCEC_CAP_SNOOPING;
	if (d->cec_cap & DP_CEC_MULTIPLE_LA_CAPABLE)
		add.caps |= NVDPCEC_CAP_MULTIPLE_LA;
	if (d->drm_status == 0) {
		const char *conn = strchr(d->drm.name, '-'); /* "card0-DP-1" -> "DP-1" */

		add.flags |= NVDPCEC_ADD_HAS_CONNECTOR;
		add.drm_card_no = d->drm.card_no;
		add.drm_connector_id = d->drm.connector_id;
		snprintf(add.name, sizeof(add.name), "NVIDIA %.20s", conn ? conn + 1 : d->drm.name);
	} else {
		snprintf(add.name, sizeof(add.name), "NVIDIA DP 0x%x", d->display_id);
	}

	if (ioctl(svc.ctl, NVDPCEC_IOC_ADD_ADAPTER, &add) < 0) {
		log_err("register adapter %s: %s", add.key, strerror(errno));
		return NULL;
	}
	memset(a, 0, sizeof(*a));
	a->used = true;
	a->gpu = d->gpu;
	a->display_id = d->display_id;
	a->id = add.id;
	a->phys_addr = NVDPCEC_PHYS_ADDR_INVALID;
	aux_rm_init(&a->aux, &svc.rm, d->gpu, d->display_id);
	log_info("adapter %u: %s (%s)%s", a->id, add.name, add.key,
		 d->drm_status == 0 ? "" : ", DRM connector unknown");
	return a;
}

static void rescan(void)
{
	unsigned n = discover_dp_displays(&svc.rm, svc.scan, DISCOVER_MAX);

	for (unsigned i = 0; i < DISCOVER_MAX; i++)
		svc.adapters[i].present = false;

	for (unsigned i = 0; i < n; i++) {
		const struct dp_display *d = &svc.scan[i];
		struct adapter *a = NULL;
		uint16_t pa = NVDPCEC_PHYS_ADDR_INVALID;

		if (!dp_display_cec_capable(d))
			continue;
		for (unsigned j = 0; j < DISCOVER_MAX && !a; j++)
			if (svc.adapters[j].used && svc.adapters[j].gpu == d->gpu &&
			    svc.adapters[j].display_id == d->display_id)
				a = &svc.adapters[j];
		if (!a)
			a = add_adapter(d);
		if (!a)
			continue;
		a->present = true;
		if (d->edid_len)
			edid_phys_addr(d->edid, d->edid_len, &pa);
		set_phys_addr(a, pa);
	}
	for (unsigned i = 0; i < DISCOVER_MAX; i++) {
		struct adapter *a = &svc.adapters[i];

		if (a->used && !a->present)
			set_phys_addr(a, NVDPCEC_PHYS_ADDR_INVALID);
	}
}

/*
 * Write the tunneling control register, then the logical-address mask: the
 * CH7218 resets the mask to broadcast-only when tunneling is enabled
 * (tracker F13), so the mask must follow every control write.
 */
static int apply_control(struct adapter *a)
{
	int ret = cect_enable(&a->aux.chan, a->enabled, a->snoop);

	if (!ret && a->enabled)
		ret = cect_set_log_addr_mask(&a->aux.chan, a->mask);
	return ret;
}

static void handle_request(const struct nvdpcec_request *r)
{
	struct adapter *a = adapter_by_id(r->id);
	char buf[64];
	int ret = 0;

	if (!a)
		return;
	if (r->type != NVDPCEC_REQ_TRANSMIT)
		a->state_changed = now_s();
	switch (r->type) {
	case NVDPCEC_REQ_ENABLE:
		a->enabled = r->value != 0;
		ret = apply_control(a);
		log_debug("adapter %u: tunneling %s", a->id, a->enabled ? "on" : "off");
		if (!a->enabled && a->tx_pending)
			tx_done(a, NVDPCEC_TX_ERROR);
		break;
	case NVDPCEC_REQ_MONITOR_ALL:
		a->snoop = r->value != 0;
		if (a->enabled)
			ret = apply_control(a);
		break;
	case NVDPCEC_REQ_LOG_ADDR_MASK:
		a->mask = (uint16_t)r->value;
		ret = cect_set_log_addr_mask(&a->aux.chan, a->mask);
		log_debug("adapter %u: logical address mask 0x%04x", a->id, a->mask);
		break;
	case NVDPCEC_REQ_TRANSMIT:
		fmt_msg(buf, sizeof(buf), r->msg, r->len);
		log_debug("adapter %u: tx %s (%u attempts)", a->id, buf, r->attempts);
		if (a->tx_pending) /* the framework sends one message at a time */
			tx_done(a, NVDPCEC_TX_ERROR);
		ret = cect_transmit(&a->aux.chan, r->msg, r->len, r->attempts ? r->attempts : 1);
		if (ret) {
			tx_done(a, NVDPCEC_TX_ERROR);
		} else {
			a->tx_pending = true;
			a->tx_started = now_s();
		}
		break;
	default:
		log_debug("unknown request type %u", r->type);
	}
	if (ret)
		log_warn("adapter %u: request %u failed: %s", a->id, r->type, strerror(-ret));
}

/* Returns true if the adapter had something to report (an IRQ should have fired). */
static bool poll_adapter(struct adapter *a)
{
	static const uint32_t tx_status[] = {
		[CECT_TX_OK] = NVDPCEC_TX_OK,
		[CECT_TX_ERROR] = NVDPCEC_TX_ERROR,
		[CECT_TX_NACK] = NVDPCEC_TX_NACK,
	};
	struct cect_event ev;
	char buf[64];
	int ret = cect_poll(&a->aux.chan, &ev);

	if (ret) {
		if (a->poll_errors++ == 0)
			log_warn("adapter %u: poll failed: %s", a->id, strerror(-ret));
		return false;
	}
	if (a->poll_errors) {
		log_info("adapter %u: polling recovered after %u errors", a->id, a->poll_errors);
		a->poll_errors = 0;
	}
	if (ev.rx_overflow)
		log_warn("adapter %u: received message dropped (overflow)", a->id);
	if (ev.rx) {
		struct nvdpcec_event e = { .type = NVDPCEC_EVT_RX, .id = a->id, .len = (uint8_t)ev.rx_len };

		memcpy(e.msg, ev.rx_msg, ev.rx_len);
		fmt_msg(buf, sizeof(buf), ev.rx_msg, ev.rx_len);
		log_debug("adapter %u: rx %s", a->id, buf);
		send_event(&e);
	}
	if (ev.tx != CECT_TX_NONE && a->tx_pending) {
		log_debug("adapter %u: tx result %d", a->id, ev.tx);
		tx_done(a, tx_status[ev.tx]);
	}
	if (a->tx_pending && now_s() - a->tx_started > SERVICE_TX_TIMEOUT_MS / 1000.0) {
		log_warn("adapter %u: no transmit result from the adapter", a->id);
		tx_done(a, NVDPCEC_TX_ERROR);
	}
	return ev.rx || ev.rx_overflow || ev.tx != CECT_TX_NONE;
}

/*
 * A safety poll found adapter events no IRQ announced. One can race the IRQ;
 * several in a row mean IRQs do not reach us (driver, adapter or no DP
 * library servicing the sink), so poll like before.
 */
static void irq_missed(void)
{
	struct pollfd p = { .fd = svc.rm.ctl_fd, .events = POLLIN };

	if (poll(&p, 1, 0) > 0)
		return; /* the IRQ is just late */
	if (++svc.irq_misses < SERVICE_IRQ_MAX_MISSES)
		return;
	log_warn("DisplayPort IRQ events are not arriving; polling every %d ms", SERVICE_POLL_MS);
	svc.irq = false;
}

static void shutdown_adapters(void)
{
	for (unsigned i = 0; i < DISCOVER_MAX; i++) {
		struct adapter *a = &svc.adapters[i];

		if (!a->used || !a->enabled)
			continue;
		/* idle state as drm_dp_cec.c leaves it; never clear the broadcast bit (F11) */
		cect_enable(&a->aux.chan, false, false);
		cect_set_log_addr_mask(&a->aux.chan, 0);
	}
}

int service_run(void)
{
	struct nvdpcec_hello hello = { .version = NVDPCEC_UAPI_VERSION };
	struct sigaction sa = { .sa_handler = on_signal };
	double next_check = 0, next_scan = 0, next_poll = 0;
	int rc = 0;

	if (geteuid() != 0) {
		log_err("must run as root: the NVIDIA driver only allows DisplayPort AUX access to root");
		return 2;
	}
	if (rm_open(&svc.rm))
		return 2;
	svc.ctl = open(SERVICE_CTL_DEVICE, O_RDWR | O_CLOEXEC | O_NONBLOCK);
	if (svc.ctl < 0) {
		log_err("%s: %s (is nvidia-dp-cec.ko loaded?)", SERVICE_CTL_DEVICE, strerror(errno));
		rm_close(&svc.rm);
		return 2;
	}
	if (ioctl(svc.ctl, NVDPCEC_IOC_HELLO, &hello) < 0) {
		log_err("module rejected interface version %u: %s", NVDPCEC_UAPI_VERSION,
			strerror(errno));
		close(svc.ctl);
		rm_close(&svc.rm);
		return 2;
	}

	sigaction(SIGINT, &sa, NULL);
	sigaction(SIGTERM, &sa, NULL);
	log_info("nvidia-dp-cec helper running (NVIDIA driver %s)", svc.rm.version);
	svc.irq = rm_dp_irq_arm(&svc.rm) > 0;
	if (svc.irq)
		log_info("using DisplayPort IRQ events");
	else
		log_warn("DisplayPort IRQ events unavailable; polling every %d ms", SERVICE_POLL_MS);

	while (!stop) {
		struct pollfd pfd[2] = {
			{ .fd = svc.ctl, .events = POLLIN },
			{ .fd = svc.rm.ctl_fd, .events = POLLIN },
		};
		bool any_enabled = false, any_tx = false, irq = false;
		double t = now_s();
		int timeout;

		if (t >= next_scan) {
			rescan();
			next_scan = t + SERVICE_RESCAN_MS / 1000.0;
		}
		for (unsigned i = 0; i < DISCOVER_MAX; i++) {
			struct adapter *a = &svc.adapters[i];

			any_enabled |= a->used && a->enabled;
			any_tx |= a->used && a->enabled && a->tx_pending;
		}
		if (!any_enabled)
			timeout = SERVICE_IDLE_MS;
		else if (!svc.irq || any_tx)
			timeout = SERVICE_POLL_MS;
		else
			timeout = t >= next_poll ? 0 : (int)((next_poll - t) * 1000.0) + 1;

		if (poll(pfd, svc.irq ? 2 : 1, timeout) < 0) {
			if (errno == EINTR)
				continue;
			log_err("poll: %s", strerror(errno));
			rc = 1;
			break;
		}
		if (svc.irq && (pfd[1].revents & POLLIN)) {
			rm_events_drain(&svc.rm);
			irq = true;
		}
		if (pfd[0].revents & POLLIN) {
			struct nvdpcec_request req[8];
			ssize_t n = read(svc.ctl, req, sizeof(req));

			for (ssize_t i = 0; i < n / (ssize_t)sizeof(req[0]); i++)
				handle_request(&req[i]);
		}

		t = now_s();
		if (!svc.irq || irq || any_tx || t >= next_poll) {
			bool found = false;

			for (unsigned i = 0; i < DISCOVER_MAX; i++) {
				struct adapter *a = &svc.adapters[i];

				if (a->used && a->enabled)
					found |= poll_adapter(a);
			}
			if (svc.irq && !irq && !any_tx && found)
				irq_missed();
			else if (irq && found)
				svc.irq_misses = 0;
			next_poll = t + SERVICE_IRQ_SAFETY_MS / 1000.0;
		}
		if (t >= next_check) {
			for (unsigned i = 0; i < DISCOVER_MAX; i++) {
				struct adapter *a = &svc.adapters[i];
				bool rearmed = false;

				/* the CH7218 can read back stale values right after a write */
				if (a->used && a->enabled &&
				    t - a->state_changed >= SERVICE_STATE_CHECK_MS / 1000.0 &&
				    cect_ensure_state(&a->aux.chan, true, a->snoop, a->mask, &rearmed) == 0 &&
				    rearmed)
					log_info("adapter %u: adapter lost its CEC state, re-armed", a->id);
			}
			next_check = t + SERVICE_STATE_CHECK_MS / 1000.0;
		}
	}

	log_info("stopping");
	shutdown_adapters();
	close(svc.ctl);
	rm_close(&svc.rm);
	return rc;
}
