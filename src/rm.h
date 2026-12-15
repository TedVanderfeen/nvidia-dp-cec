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

struct rm_gpu {
	uint32_t gpu_id;
	uint32_t minor;
	uint32_t device_instance;
	uint32_t sub_device_instance;
	struct nv_pci_info pci;
	int dev_fd;
	uint32_t h_device;
	uint32_t h_disp;      /* NV04_DISPLAY_COMMON */
	uint32_t h_subdev;    /* NV20_SUBDEVICE_0, set by rm_dp_irq_arm() */
};

struct rm {
	int ctl_fd;
	char version[NV_RM_API_VERSION_STRING_LENGTH];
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
 * Have the RM signal ctl_fd (POLLIN) on every DisplayPort IRQ_HPD of every
 * GPU (NV2080_NOTIFIERS_DP_IRQ). The event does not say which display.
 * Returns the number of GPUs armed; 0 means the caller has to poll.
 */
unsigned rm_dp_irq_arm(struct rm *rm);

/* Discard every queued RM event on ctl_fd; returns how many there were. */
unsigned rm_events_drain(struct rm *rm);

/* Parse "620.85.02" style versions from /proc/driver/nvidia/version text. */
int rm_parse_driver_version(const char *text, char *out, unsigned out_len, unsigned *major);

#endif
