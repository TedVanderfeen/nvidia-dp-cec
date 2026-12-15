/* SPDX-License-Identifier: MIT */
#include "rm.h"

#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

#include "log.h"

#define NV_IOWR(nr, size) _IOC(_IOC_READ | _IOC_WRITE, NV_IOCTL_MAGIC, (nr), (size))

static int nv_ioctl(int fd, unsigned nr, void *arg, size_t size)
{
	int ret;

	do
		ret = ioctl(fd, NV_IOWR(nr, size), arg);
	while (ret < 0 && errno == EINTR);
	return ret < 0 ? -errno : 0;
}

int rm_parse_driver_version(const char *text, char *out, unsigned out_len, unsigned *major)
{
	/* first whitespace-separated token of the form N.N[.N...] */
	const char *p = text;

	while (*p) {
		while (*p && isspace((unsigned char)*p))
			p++;
		const char *start = p;
		unsigned dots = 0;
		int ok = isdigit((unsigned char)*p);

		while (*p && !isspace((unsigned char)*p)) {
			if (*p == '.')
				dots++;
			else if (!isdigit((unsigned char)*p))
				ok = 0;
			p++;
		}
		if (ok && dots >= 1 && p[-1] != '.') {
			size_t len = (size_t)(p - start);

			if (len >= out_len)
				return -ENAMETOOLONG;
			memcpy(out, start, len);
			out[len] = '\0';
			*major = (unsigned)strtoul(out, NULL, 10);
			return 0;
		}
	}
	return -ENOENT;
}

struct rm_system_ctrl rm_system_ctrl_for_major(unsigned major)
{
	if (major < NV0073_CTRL_SYSTEM_RENUMBERED_MAJOR)
		return (struct rm_system_ctrl){
			.get_supported = NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED_R535,
			.get_connect_state = NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE_R535,
		};
	return (struct rm_system_ctrl){
		.get_supported = NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED_R555,
		.get_connect_state = NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE_R555,
	};
}

static int read_driver_version(char *out, unsigned out_len, unsigned *major)
{
	char line[256];
	FILE *f = fopen("/proc/driver/nvidia/version", "re");
	int ret;

	if (!f) {
		ret = -errno;
		log_err("cannot read /proc/driver/nvidia/version (is the NVIDIA driver loaded?): %s",
			strerror(errno));
		return ret;
	}
	ret = fgets(line, sizeof(line), f) ? rm_parse_driver_version(line, out, out_len, major) : -EIO;
	fclose(f);
	if (ret)
		log_err("cannot parse the driver version from /proc/driver/nvidia/version");
	return ret;
}

uint32_t rm_ctrl(struct rm *rm, uint32_t h_object, uint32_t cmd, void *params, uint32_t size)
{
	struct nvos54_parameters p = {
		.h_client = rm->h_client,
		.h_object = h_object,
		.cmd = cmd,
		.params = (uintptr_t)params,
		.params_size = size,
	};
	int ret = nv_ioctl(rm->ctl_fd, NV_ESC_RM_CONTROL, &p, sizeof(p));

	if (ret) {
		log_err("RM control 0x%08x: ioctl failed: %s", cmd, strerror(-ret));
		return RM_STATUS_IOCTL_FAILED;
	}
	return p.status;
}

static int rm_alloc(struct rm *rm, uint32_t h_parent, uint32_t h_class, void *params,
		    uint32_t size, uint32_t *h_new)
{
	struct nvos64_parameters p = {
		.h_root = rm->h_client,
		.h_object_parent = h_parent,
		.h_class = h_class,
		.p_alloc_parms = (uintptr_t)params,
		.params_size = size,
	};
	int ret = nv_ioctl(rm->ctl_fd, NV_ESC_RM_ALLOC, &p, sizeof(p));

	if (ret) {
		log_err("RM alloc class 0x%x: ioctl failed: %s", h_class, strerror(-ret));
		return ret;
	}
	if (p.status != NV_OK) {
		log_err("RM alloc class 0x%x: status 0x%x", h_class, p.status);
		return -EIO;
	}
	*h_new = p.h_object_new;
	return 0;
}

static void rm_free(struct rm *rm, uint32_t h_parent, uint32_t h_object)
{
	struct nvos00_parameters p = {
		.h_root = rm->h_client,
		.h_object_parent = h_parent,
		.h_object_old = h_object,
	};

	if (nv_ioctl(rm->ctl_fd, NV_ESC_RM_FREE, &p, sizeof(p)) || p.status != NV_OK)
		log_debug("RM free 0x%x failed (status 0x%x)", h_object, p.status);
}

static int gpu_setup(struct rm *rm, struct rm_gpu *gpu)
{
	struct nv0000_ctrl_gpu_get_id_info_v2_params id = { .gpu_id = gpu->gpu_id };
	struct nv_ioctl_register_fd reg = { .ctl_fd = rm->ctl_fd };
	char path[32];
	uint32_t st;
	int ret;

	snprintf(path, sizeof(path), "/dev/nvidia%u", gpu->minor);
	gpu->dev_fd = open(path, O_RDWR | O_CLOEXEC);
	if (gpu->dev_fd < 0) {
		ret = -errno;
		log_err("%s: %s", path, strerror(errno));
		return ret;
	}
	ret = nv_ioctl(gpu->dev_fd, NV_ESC_REGISTER_FD, &reg, sizeof(reg));
	if (ret) {
		log_err("%s: register fd: %s", path, strerror(-ret));
		return ret;
	}

	st = rm_ctrl(rm, rm->h_client, NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, &id, sizeof(id));
	if (st != NV_OK) {
		log_err("GPU 0x%x: GET_ID_INFO_V2 status 0x%x", gpu->gpu_id, st);
		return -EIO;
	}
	gpu->device_instance = id.device_instance;
	gpu->sub_device_instance = id.sub_device_instance;

	/* GPUs linked into one device (SLI) share its device and display objects */
	for (unsigned i = 0; i < rm->n_gpus; i++) {
		struct rm_gpu *other = &rm->gpus[i];

		if (other != gpu && other->h_device && other->device_instance == gpu->device_instance) {
			gpu->h_device = other->h_device;
			gpu->h_disp = other->h_disp;
			return 0;
		}
	}

	struct nv0080_alloc_parameters dev = {
		.device_id = gpu->device_instance,
		.h_client_share = rm->h_client,
	};
	ret = rm_alloc(rm, rm->h_client, NV01_DEVICE_0, &dev, sizeof(dev), &gpu->h_device);
	if (ret)
		return ret;
	ret = rm_alloc(rm, gpu->h_device, NV04_DISPLAY_COMMON, NULL, 0, &gpu->h_disp);
	if (ret) {
		rm_free(rm, rm->h_client, gpu->h_device);
		gpu->h_device = 0;
	}
	return ret;
}

int rm_open(struct rm *rm)
{
	struct nv_ioctl_card_info cards[RM_MAX_GPUS];
	struct nv_ioctl_rm_api_version ver = { .cmd = NV_RM_API_VERSION_CMD_STRICT };
	uint32_t ids[RM_MAX_GPUS];
	unsigned major = 0, n_ids = 0, n_ok = 0;
	int ret;

	memset(rm, 0, sizeof(*rm));
	rm->ctl_fd = -1;

	ret = read_driver_version(rm->version, sizeof(rm->version), &major);
	if (ret)
		return ret;
	if (major < NVRM_MIN_DRIVER_MAJOR) {
		log_err("NVIDIA driver %s is too old: %u or newer is required", rm->version,
			NVRM_MIN_DRIVER_MAJOR);
		return -ENOTSUP;
	}
	rm->sys = rm_system_ctrl_for_major(major);

	rm->ctl_fd = open("/dev/nvidiactl", O_RDWR | O_CLOEXEC);
	if (rm->ctl_fd < 0) {
		ret = -errno;
		log_err("/dev/nvidiactl: %s", strerror(errno));
		return ret;
	}

	memcpy(ver.version_string, rm->version, strlen(rm->version) + 1);
	ret = nv_ioctl(rm->ctl_fd, NV_ESC_CHECK_VERSION_STR, &ver, sizeof(ver));
	if (ret || ver.reply != NV_RM_API_VERSION_REPLY_RECOGNIZED) {
		log_err("RM API version check for %s failed", rm->version);
		rm_close(rm);
		return ret ? ret : -EPROTO;
	}

	memset(cards, 0, sizeof(cards));
	ret = nv_ioctl(rm->ctl_fd, NV_ESC_CARD_INFO, cards, sizeof(cards));
	if (ret) {
		log_err("card info: %s", strerror(-ret));
		rm_close(rm);
		return ret;
	}
	for (unsigned i = 0; i < RM_MAX_GPUS; i++) {
		if (!cards[i].valid)
			continue;
		struct rm_gpu *gpu = &rm->gpus[rm->n_gpus++];

		gpu->gpu_id = cards[i].gpu_id;
		gpu->minor = cards[i].minor_number;
		gpu->pci = cards[i].pci_info;
		gpu->dev_fd = -1;
		ids[n_ids++] = cards[i].gpu_id;
	}
	if (!rm->n_gpus) {
		log_err("no NVIDIA GPU found");
		rm_close(rm);
		return -ENODEV;
	}

	ret = nv_ioctl(rm->ctl_fd, NV_ESC_ATTACH_GPUS_TO_FD, ids, n_ids * sizeof(ids[0]));
	if (ret) {
		log_err("attach GPUs: %s", strerror(-ret));
		rm_close(rm);
		return ret;
	}

	struct nvos64_parameters client = { .h_class = NV01_ROOT_CLIENT };
	ret = nv_ioctl(rm->ctl_fd, NV_ESC_RM_ALLOC, &client, sizeof(client));
	if (ret || client.status != NV_OK) {
		log_err("RM client alloc failed (status 0x%x)", client.status);
		rm_close(rm);
		return ret ? ret : -EIO;
	}
	rm->h_client = client.h_object_new;

	for (unsigned i = 0; i < rm->n_gpus; i++) {
		struct rm_gpu *gpu = &rm->gpus[i];

		if (gpu_setup(rm, gpu) == 0)
			n_ok++;
		else
			log_warn("skipping GPU %04x:%02x:%02x.%u", gpu->pci.domain, gpu->pci.bus,
				 gpu->pci.slot, gpu->pci.function);
	}
	if (!n_ok) {
		rm_close(rm);
		return -ENODEV;
	}
	return 0;
}

static int gpu_arm_event(struct rm *rm, struct rm_gpu *gpu, uint32_t notify_index)
{
	struct nv2080_alloc_parameters sub = { .sub_device_id = gpu->sub_device_instance };
	struct nv0005_alloc_parameters ev = {
		.h_parent_client = rm->h_client,
		.h_class = NV01_EVENT_OS_EVENT,
		.notify_index = notify_index,
		.data = (uint64_t)rm->ctl_fd,
	};
	struct nv2080_ctrl_event_set_notification_params sn = {
		.event = notify_index,
		.action = NV2080_CTRL_EVENT_SET_NOTIFICATION_ACTION_REPEAT,
	};
	uint32_t h_event, st;
	int ret;

	if (!gpu->h_subdev) {
		ret = rm_alloc(rm, gpu->h_device, NV20_SUBDEVICE_0, &sub, sizeof(sub), &gpu->h_subdev);
		if (ret)
			return ret;
	}
	ev.h_src_resource = gpu->h_subdev;
	ret = rm_alloc(rm, gpu->h_subdev, NV01_EVENT_OS_EVENT, &ev, sizeof(ev), &h_event);
	if (ret)
		return ret;
	st = rm_ctrl(rm, gpu->h_subdev, NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION, &sn, sizeof(sn));
	if (st != NV_OK) {
		log_err("GPU 0x%x: enabling RM event %u: status 0x%x", gpu->gpu_id, notify_index, st);
		rm_free(rm, gpu->h_subdev, h_event);
		return -EIO;
	}
	return 0;
}

unsigned rm_events_arm(struct rm *rm)
{
	struct nv_ioctl_alloc_os_event os = { .h_client = rm->h_client, .fd = (uint32_t)rm->ctl_fd };
	unsigned kinds = 0;
	int ret = nv_ioctl(rm->ctl_fd, NV_ESC_ALLOC_OS_EVENT, &os, sizeof(os));

	if (ret || os.status != NV_OK) {
		log_err("RM OS event setup failed: %s (status 0x%x)", ret ? strerror(-ret) : "rejected",
			os.status);
		return 0;
	}
	for (unsigned i = 0; i < rm->n_gpus; i++) {
		struct rm_gpu *gpu = &rm->gpus[i];

		if (!gpu->h_disp)
			continue;
		if (gpu_arm_event(rm, gpu, NV2080_NOTIFIERS_DP_IRQ) == 0)
			gpu->events |= RM_EVENT_DP_IRQ;
		if (gpu_arm_event(rm, gpu, NV2080_NOTIFIERS_HOTPLUG) == 0)
			gpu->events |= RM_EVENT_HOTPLUG;
		kinds |= gpu->events;
	}
	return kinds;
}

unsigned rm_events_drain(struct rm *rm)
{
	unsigned kinds = 0;

	for (;;) {
		struct nv_unix_event ev;
		struct nvos41_parameters p = { .p_event = (uintptr_t)&ev };

		if (nv_ioctl(rm->ctl_fd, NV_ESC_RM_GET_EVENT_DATA, &p, sizeof(p)) || p.status != NV_OK)
			return kinds;
		/* RM posts the notifier index the event was allocated with (os.c osNotifyEvent) */
		if (ev.notify_index == NV2080_NOTIFIERS_DP_IRQ)
			kinds |= RM_EVENT_DP_IRQ;
		else if (ev.notify_index == NV2080_NOTIFIERS_HOTPLUG)
			kinds |= RM_EVENT_HOTPLUG;
		if (!p.more_events)
			return kinds;
	}
}

void rm_close(struct rm *rm)
{
	if (rm->ctl_fd >= 0 && rm->h_client)
		rm_free(rm, rm->h_client, rm->h_client); /* frees the whole object tree */
	for (unsigned i = 0; i < rm->n_gpus; i++)
		if (rm->gpus[i].dev_fd >= 0)
			close(rm->gpus[i].dev_fd);
	if (rm->ctl_fd >= 0)
		close(rm->ctl_fd);
	memset(rm, 0, sizeof(*rm));
	rm->ctl_fd = -1;
}
