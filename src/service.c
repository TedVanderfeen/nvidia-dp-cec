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
#include "pump.h"
#include "rm.h"

struct adapter {
	bool used;
	bool present;          /* seen connected in the last scan */
	struct rm_gpu *gpu;
	uint32_t display_id;
	uint32_t id;           /* module handle */
	struct aux_rm aux;
	uint16_t phys_addr;    /* last value sent to the module */
	struct cect_state state;       /* as the module asked for it */
	struct cect_check_ctx check;
	bool tx_pending;
	uint64_t tx_started;
	uint64_t state_changed;        /* last enable/snoop/mask write */
	unsigned poll_errors;
};

/* A new adapter whose DRM connector does not have its EDID yet (tracker F33). */
struct connector_wait {
	struct rm_gpu *gpu;
	uint32_t display_id;
	uint64_t since;
	bool seen;             /* in the current scan */
};

static struct {
	struct rm rm;
	int ctl;
	unsigned events;       /* RM_EVENT_* armed on ctl_fd */
	struct pump pump;
	struct adapter adapters[DISCOVER_MAX];
	struct dp_display scan[DISCOVER_MAX];
	struct discover_cache cache;
	struct connector_wait waits[DISCOVER_MAX];
	unsigned n_waits;
} svc;

static volatile sig_atomic_t stop;

static void on_signal(int sig)
{
	(void)sig;
	stop = 1;
}

static uint64_t now_ms(void)
{
	struct timespec ts;

	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (uint64_t)ts.tv_sec * 1000u + (uint64_t)ts.tv_nsec / 1000000u;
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

/*
 * A new adapter is registered once its DRM connector has the display's EDID:
 * the RM reports a display before nvidia-drm has read it (tracker F33), and
 * the module fixes the connector info at registration. Returns true while d
 * should wait (rescanning every SERVICE_CONNECTOR_RESCAN_MS), at most
 * SERVICE_CONNECTOR_WAIT_MS.
 */
static bool connector_wait(const struct dp_display *d, uint64_t now)
{
	struct connector_wait *w = NULL;

	if (d->drm_status != -ENOENT)
		return false;
	for (unsigned i = 0; i < svc.n_waits && !w; i++)
		if (svc.waits[i].gpu == d->gpu && svc.waits[i].display_id == d->display_id)
			w = &svc.waits[i];
	if (!w) {
		if (svc.n_waits == DISCOVER_MAX)
			return false;
		w = &svc.waits[svc.n_waits++];
		*w = (struct connector_wait){ .gpu = d->gpu, .display_id = d->display_id, .since = now };
		log_info("display 0x%x: no DRM connector has its EDID yet; waiting up to %d s for it",
			 d->display_id, SERVICE_CONNECTOR_WAIT_MS / 1000);
	}
	if (now - w->since >= SERVICE_CONNECTOR_WAIT_MS) {
		*w = svc.waits[--svc.n_waits];
		return false;
	}
	w->seen = true;
	pump_scan_by(&svc.pump, now + SERVICE_CONNECTOR_RESCAN_MS);
	return true;
}

static void rescan(uint64_t now)
{
	unsigned n = discover_dp_displays(&svc.rm, svc.scan, DISCOVER_MAX, &svc.cache);

	for (unsigned i = 0; i < DISCOVER_MAX; i++)
		svc.adapters[i].present = false;

	for (unsigned i = 0; i < n; i++) {
		struct dp_display *d = &svc.scan[i];
		struct adapter *a = NULL;
		uint16_t pa = NVDPCEC_PHYS_ADDR_INVALID;

		if (!dp_display_cec_capable(d))
			continue;
		for (unsigned j = 0; j < DISCOVER_MAX && !a; j++)
			if (svc.adapters[j].used && svc.adapters[j].gpu == d->gpu &&
			    svc.adapters[j].display_id == d->display_id)
				a = &svc.adapters[j];
		if (!a) {
			dp_display_find_connector(d);
			if (connector_wait(d, now))
				continue;
			a = add_adapter(d);
		}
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
	for (unsigned i = 0; i < svc.n_waits;) {
		if (svc.waits[i].seen)
			svc.waits[i++].seen = false;
		else
			svc.waits[i] = svc.waits[--svc.n_waits]; /* display gone or registered */
	}
}

/*
 * Write the tunneling control register, then the logical-address mask: the
 * CH7218 resets the mask to broadcast-only when tunneling is enabled
 * (tracker F13), so the mask must follow every control write.
 */
static int apply_control(struct adapter *a)
{
	int ret = cect_enable(&a->aux.chan, a->state.enable, a->state.snoop);

	if (!ret && a->state.enable)
		ret = cect_set_log_addr_mask(&a->aux.chan, a->state.mask);
	return ret;
}

static void handle_request(const struct nvdpcec_request *r, uint64_t now)
{
	struct adapter *a = adapter_by_id(r->id);
	int ret = 0;

	if (!a)
		return;
	if (r->type != NVDPCEC_REQ_TRANSMIT)
		a->state_changed = now;
	switch (r->type) {
	case NVDPCEC_REQ_ENABLE:
		a->state.enable = r->value != 0;
		ret = apply_control(a);
		log_debug("adapter %u: tunneling %s", a->id, a->state.enable ? "on" : "off");
		if (!a->state.enable && a->tx_pending)
			tx_done(a, NVDPCEC_TX_ERROR);
		break;
	case NVDPCEC_REQ_MONITOR_ALL:
		a->state.snoop = r->value != 0;
		if (a->state.enable)
			ret = apply_control(a);
		break;
	case NVDPCEC_REQ_LOG_ADDR_MASK:
		a->state.mask = (uint16_t)r->value;
		ret = cect_set_log_addr_mask(&a->aux.chan, a->state.mask);
		log_debug("adapter %u: logical address mask 0x%04x", a->id, a->state.mask);
		break;
	case NVDPCEC_REQ_TRANSMIT:
		if (log_enabled(LOG_DEBUG)) {
			char buf[64];

			fmt_msg(buf, sizeof(buf), r->msg, r->len);
			log_debug("adapter %u: tx %s (%u attempts)", a->id, buf, r->attempts);
		}
		if (a->tx_pending) /* the framework sends one message at a time */
			tx_done(a, NVDPCEC_TX_ERROR);
		ret = cect_transmit(&a->aux.chan, r->msg, r->len, r->attempts ? r->attempts : 1);
		if (ret) {
			tx_done(a, NVDPCEC_TX_ERROR);
		} else {
			a->tx_pending = true;
			a->tx_started = now;
		}
		break;
	default:
		log_debug("unknown request type %u", r->type);
	}
	if (ret)
		log_warn("adapter %u: request %u failed: %s", a->id, r->type, strerror(-ret));
}

/*
 * Poll one adapter; check: also verify its state (cect_check()). Returns true
 * if the adapter had something to report (an IRQ should have fired).
 */
static bool poll_adapter(struct adapter *a, bool check, uint64_t now)
{
	static const uint32_t tx_status[] = {
		[CECT_TX_OK] = NVDPCEC_TX_OK,
		[CECT_TX_ERROR] = NVDPCEC_TX_ERROR,
		[CECT_TX_NACK] = NVDPCEC_TX_NACK,
	};
	bool no_block = a->check.no_block, rearmed = false;
	struct cect_event ev;
	int ret = check ? cect_check(&a->aux.chan, &a->check, &a->state, &ev, &rearmed)
			: cect_poll(&a->aux.chan, &ev);

	if (a->check.no_block && !no_block)
		log_info("adapter %u: %u-byte reads of 0x%04x fail or disagree with single reads; "
			 "reading the registers one by one", a->id, CECT_BLOCK_LEN,
			 DP_CEC_TUNNELING_CONTROL);
	if (ret) {
		if (a->poll_errors++ == 0)
			log_warn("adapter %u: poll failed: %s", a->id, strerror(-ret));
		return false;
	}
	if (a->poll_errors) {
		log_info("adapter %u: polling recovered after %u errors", a->id, a->poll_errors);
		a->poll_errors = 0;
	}
	if (rearmed) {
		log_info("adapter %u: adapter lost its CEC state, re-armed", a->id);
		a->state_changed = now;
	}
	if (ev.rx_overflow)
		log_warn("adapter %u: received message dropped (overflow)", a->id);
	if (ev.rx) {
		struct nvdpcec_event e = { .type = NVDPCEC_EVT_RX, .id = a->id, .len = (uint8_t)ev.rx_len };

		memcpy(e.msg, ev.rx_msg, ev.rx_len);
		if (log_enabled(LOG_DEBUG)) {
			char buf[64];

			fmt_msg(buf, sizeof(buf), ev.rx_msg, ev.rx_len);
			log_debug("adapter %u: rx %s", a->id, buf);
		}
		send_event(&e);
	}
	if (ev.tx != CECT_TX_NONE && a->tx_pending) {
		log_debug("adapter %u: tx result %d", a->id, ev.tx);
		tx_done(a, tx_status[ev.tx]);
	}
	if (a->tx_pending && now - a->tx_started > SERVICE_TX_TIMEOUT_MS) {
		log_warn("adapter %u: no transmit result from the adapter", a->id);
		tx_done(a, NVDPCEC_TX_ERROR);
	}
	return ev.rx || ev.rx_overflow || ev.tx != CECT_TX_NONE;
}

/* Take the RM's queued events off ctl_fd; a hotplug rescans everything at once. */
static unsigned take_rm_events(void)
{
	unsigned kinds = rm_events_drain(&svc.rm);

	if (kinds & RM_EVENT_HOTPLUG) {
		log_debug("display hotplug");
		discover_cache_forget(&svc.cache);
		pump_request_scan(&svc.pump);
	}
	return kinds;
}

/* A DP IRQ is queued that raced the poll just done. */
static bool irq_since(void)
{
	struct pollfd p = { .fd = svc.rm.ctl_fd, .events = POLLIN };

	return poll(&p, 1, 0) > 0 && (take_rm_events() & RM_EVENT_DP_IRQ);
}

static void poll_adapters(bool check, uint64_t now)
{
	bool found = false;

	for (unsigned i = 0; i < DISCOVER_MAX; i++) {
		struct adapter *a = &svc.adapters[i];

		if (a->used && a->state.enable)
			found |= poll_adapter(a, check && pump_state_settled(now, a->state_changed), now);
	}
	if (pump_polled(&svc.pump, found, found && pump_unannounced(&svc.pump) && irq_since()))
		log_warn("DisplayPort IRQ events are not arriving; polling every %d ms", PUMP_POLL_MS);
}

static struct pump_activity activity(void)
{
	struct pump_activity act = { 0 };

	for (unsigned i = 0; i < DISCOVER_MAX; i++) {
		const struct adapter *a = &svc.adapters[i];

		act.any_enabled |= a->used && a->state.enable;
		act.any_tx |= a->used && a->state.enable && a->tx_pending;
	}
	return act;
}

static void shutdown_adapters(void)
{
	for (unsigned i = 0; i < DISCOVER_MAX; i++) {
		struct adapter *a = &svc.adapters[i];

		if (!a->used || !a->state.enable)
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
	struct pump_activity act;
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
	svc.events = rm_events_arm(&svc.rm);
	pump_init(&svc.pump, svc.events & RM_EVENT_DP_IRQ);
	if (svc.events & RM_EVENT_DP_IRQ)
		log_info("using DisplayPort IRQ events");
	else
		log_warn("DisplayPort IRQ events unavailable; polling every %d ms", PUMP_POLL_MS);
	if (svc.events & RM_EVENT_HOTPLUG)
		log_info("using display hotplug events");
	else
		log_warn("display hotplug events unavailable; rescanning every %d s",
			 PUMP_RESCAN_MS / 1000);

	act = activity();
	while (!stop) {
		struct pollfd pfd[2] = {
			{ .fd = svc.ctl, .events = POLLIN },
			{ .fd = svc.rm.ctl_fd, .events = POLLIN },
		};
		uint64_t now = now_ms(), wake = pump_next_wake(&svc.pump, now, act);
		bool irq = false;
		struct pump_due due;

		if (poll(pfd, svc.events ? 2 : 1, (int)(wake - now)) < 0) {
			if (errno == EINTR)
				continue;
			log_err("poll: %s", strerror(errno));
			rc = 1;
			break;
		}
		/* drained even after falling back to polling: the kernel queues every event */
		if (svc.events && (pfd[1].revents & POLLIN))
			irq = take_rm_events() & RM_EVENT_DP_IRQ;
		now = now_ms();
		if (pfd[0].revents & POLLIN) {
			struct nvdpcec_request req[8];
			ssize_t n = read(svc.ctl, req, sizeof(req));

			for (ssize_t i = 0; i < n / (ssize_t)sizeof(req[0]); i++)
				handle_request(&req[i], now);
		}

		/*
		 * act is from before the wait: a transmit requested just now is
		 * polled PUMP_POLL_MS later, not at once.
		 */
		due = pump_begin(&svc.pump, now, act, irq);
		if (due.scan)
			rescan(now);
		if (due.poll)
			poll_adapters(due.check, now);
		act = activity();
	}

	log_info("stopping");
	shutdown_adapters();
	close(svc.ctl);
	rm_close(&svc.rm);
	return rc;
}
