/* SPDX-License-Identifier: MIT */
/*
 * NVIDIA Resource Manager session: one RM client on /dev/nvidiactl with a
 * device and a display-common object per GPU.
 */
#ifndef RM_H
#define RM_H

#include <stdint.h>

#include "nvrm/nvrm.h"

#define RM_MAX_GPUS 32u

/* rm_ctrl() result when the ioctl itself failed (errno is logged) */
#define RM_STATUS_IOCTL_FAILED 0xffffffffu

/* RM event kinds (rm_events_arm(), rm_events_drain(), rm_gpu.events) */
#define RM_EVENT_DP_IRQ  (1u << 0)  /* NV2080_NOTIFIERS_DP_IRQ: DisplayPort IRQ_HPD */
#define RM_EVENT_HOTPLUG (1u << 1)  /* NV2080_NOTIFIERS_HOTPLUG: connect/disconnect */

struct rm_gpu {
	uint32_t gpu_id;
	uint32_t minor;
	uint32_t device_instance;
	uint32_t sub_device_instance;
	struct nv_pci_info pci;
	int dev_fd;
	uint32_t h_device;
	uint32_t h_disp;      /* NV04_DISPLAY_COMMON */
	uint32_t h_subdev;    /* NV20_SUBDEVICE_0, set by rm_events_arm() */
	unsigned events;      /* RM_EVENT_* armed for this GPU */
};

/* The NV0073 system control ids, which depend on the driver branch (nvrm.h) */
struct rm_system_ctrl {
	uint32_t get_supported;
	uint32_t get_connect_state;
};

struct rm {
	int ctl_fd;
	char version[NV_RM_API_VERSION_STRING_LENGTH];
	struct rm_system_ctrl sys;  /* for this driver's major */
	uint32_t h_client;
	unsigned n_gpus;
	struct rm_gpu gpus[RM_MAX_GPUS];
};

/*
 * Open the RM and set up every NVIDIA GPU that can be initialised. GPUs that
 * fail are logged and skipped. Returns 0 if at least one GPU is usable,
 * otherwise a negative errno.
 */
int rm_open(struct rm *rm);
void rm_close(struct rm *rm);

/* One RM control call. Returns the RM status (NV_OK on success). */
uint32_t rm_ctrl(struct rm *rm, uint32_t h_object, uint32_t cmd, void *params, uint32_t size);

/*
 * Have the RM signal ctl_fd (POLLIN) on every DisplayPort IRQ_HPD and every
 * display connect/disconnect of every GPU. Neither event says which display.
 * Both are broadcast notifications (tracker F16, F26); never call the
 * read-and-clear NV0073_CTRL_CMD_SYSTEM_GET_HOTPLUG_UNPLUG_STATE (rule 3).
 * Sets each GPU's events; returns the RM_EVENT_* kinds armed on at least one
 * GPU.
 */
unsigned rm_events_arm(struct rm *rm);

/*
 * Take every queued RM event off ctl_fd. Each one is kept by the kernel until
 * read, so call this whenever ctl_fd is readable. Returns the RM_EVENT_*
 * kinds seen.
 */
unsigned rm_events_drain(struct rm *rm);

/* Parse "620.85.02" style versions from /proc/driver/nvidia/version text. */
int rm_parse_driver_version(const char *text, char *out, unsigned out_len, unsigned *major);

/* The NV0073 system control ids of driver branch major (tracker F64). */
struct rm_system_ctrl rm_system_ctrl_for_major(unsigned major);

#endif
