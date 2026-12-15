/* SPDX-License-Identifier: GPL-2.0 OR MIT */
/*
 * ABI between the Rust part of nvidia-dp-cec.ko (nvidia_dp_cec.rs and its
 * modules) and the C shim (shim.c). The shim only marshals calls to kernel C
 * APIs that the prebuilt Rust bindings lack (tracker F18): the CEC framework,
 * DRM connector lookup, symbol_get and the control device's file operations.
 * Every decision lives in Rust (AGENTS.md rule 8).
 *
 * nvdpcec_shim_*: implemented in C, called from Rust.
 * nvdpcec_rs_*:   implemented in Rust (#[no_mangle] extern "C"), called from C.
 *
 * Rust mirrors these declarations by hand; keep both sides identical.
 */
#ifndef NVDPCEC_SHIM_H
#define NVDPCEC_SHIM_H

#include <linux/types.h>

#include "nvidia-dp-cec.h"

/* -------------------------------------------------------------------------
 * Module parameter
 */

enum nvdpcec_backend_param {
	NVDPCEC_BACKEND_AUTO = 0,   /* in-kernel RM if usable, else helper */
	NVDPCEC_BACKEND_RM = 1,     /* in-kernel RM only; fail to load otherwise */
	NVDPCEC_BACKEND_HELPER = 2, /* helper only, even if RM is usable */
};

/* Value of the "backend" module parameter (read-only after load). */
int nvdpcec_shim_param_backend(void);

/* -------------------------------------------------------------------------
 * CEC adapters (struct cec_adapter wrapper)
 */

struct nvdpcec_cec; /* opaque */

struct nvdpcec_cec_desc {
	const char *name;      /* NUL-terminated, at most 31 characters */
	bool monitor_all;      /* adapter can snoop: add CEC_CAP_MONITOR_ALL */
	bool multiple_la;      /* CEC_MAX_LOG_ADDRS logical addresses instead of 1 */
	bool has_connector;    /* drm_* valid: CEC_CAP_CONNECTOR_INFO + DRM conn info */
	u32 drm_card_no;
	u32 drm_connector_id;
	bool has_pci;          /* pci_* valid: the GPU becomes the sysfs parent */
	u32 pci_domain;
	u32 pci_bus;
	u32 pci_devfn;
};

/*
 * Allocate and register a CEC adapter with caps CEC_CAP_DEFAULTS |
 * CEC_CAP_NEEDS_HPD plus what desc asks for (as drm_dp_cec_attach()). priv is
 * passed back to every nvdpcec_rs_adap_* call for this adapter. Returns NULL
 * and sets *err to a negative errno on failure.
 */
struct nvdpcec_cec *nvdpcec_shim_cec_add(const struct nvdpcec_cec_desc *desc, void *priv,
					 int *err);

/*
 * cec_unregister_adapter(). The framework may still call
 * nvdpcec_rs_adap_enable(priv, false) from inside this call, so the caller
 * must not hold a lock that callback takes. No nvdpcec_rs_adap_* call for this
 * adapter happens after it returns. Releases the PCI reference.
 */
void nvdpcec_shim_cec_remove(struct nvdpcec_cec *cec);

/* cec_s_phys_addr(adap, pa, false); NVDPCEC_PHYS_ADDR_INVALID unsets it. */
void nvdpcec_shim_cec_set_phys_addr(struct nvdpcec_cec *cec, u16 pa);

/* cec_received_msg() for msg[0..len), len 1..NVDPCEC_MAX_MSG. */
void nvdpcec_shim_cec_received(struct nvdpcec_cec *cec, const u8 *msg, u8 len);

/*
 * cec_transmit_attempt_done() for the pending transmit, status one of
 * enum nvdpcec_tx_status, mapped as drm_dp_cec_handle_irq() does:
 * OK -> CEC_TX_STATUS_OK, NACK -> NACK | MAX_RETRIES, else ERROR | MAX_RETRIES.
 */
void nvdpcec_shim_cec_tx_done(struct nvdpcec_cec *cec, u32 status);

/*
 * The shim's struct cec_adap_ops call these with the adapter lock held, in
 * process context; they may sleep (AUX I/O). They must not call
 * nvdpcec_shim_cec_received/tx_done synchronously. Return 0 or a negative
 * errno; the shim returns it to the framework unchanged.
 */
int nvdpcec_rs_adap_enable(void *priv, bool enable);
int nvdpcec_rs_adap_monitor_all(void *priv, bool enable);
/*
 * adap_log_addr(): mask is BIT(CEC_LOG_ADDR_BROADCAST), plus
 * adap->log_addrs.log_addr_mask | BIT(addr) when addr_valid (addr !=
 * CEC_LOG_ADDR_INVALID), as drm_dp_cec_adap_log_addr() computes it.
 */
int nvdpcec_rs_adap_log_addr(void *priv, u16 mask, bool addr_valid);
int nvdpcec_rs_adap_transmit(void *priv, u8 attempts, const u8 *msg, u8 len);

/* -------------------------------------------------------------------------
 * NVIDIA RM entry point (tracker F17, D19; AGENTS.md rule 5)
 */

/* Signature of nvidia.ko's nvidia_get_rm_ops(); rm_ops is nvidia_modeset_rm_ops_t. */
typedef u32 (*nvdpcec_get_rm_ops_fn)(void *rm_ops);

/*
 * symbol_get(nvidia_get_rm_ops). Returns NULL and sets *err to:
 *   -EPERM  if a proprietary module taints the kernel (test_taint(
 *           TAINT_PROPRIETARY_MODULE)); conservative stand-in for "nvidia.ko
 *           is the closed driver", since the owner's taint is not reachable
 *           through exported APIs;
 *   -ENOENT if nvidia.ko is not loaded or the export is not GPL-only
 *           (drivers before 565).
 * On success the caller holds a reference on nvidia.ko until
 * nvdpcec_shim_rm_put().
 */
nvdpcec_get_rm_ops_fn nvdpcec_shim_rm_get(int *err);
void nvdpcec_shim_rm_put(void);

/* -------------------------------------------------------------------------
 * DRM connector lookup (tracker D11, F10)
 */

/*
 * Find the DRM connector on the PCI device's DRM card (nvidia-drm) whose
 * current EDID is byte-identical to edid[0..edid_len). Returns 0 and fills
 * *card_no (primary minor index, N in /dev/dri/cardN) and *connector_id (DRM
 * object id) on a unique match; -ENOENT if none matches; -EEXIST if several
 * do; -ENODEV if the PCI device has no DRM card yet.
 */
int nvdpcec_shim_drm_find_connector(u32 pci_domain, u32 pci_bus, u32 pci_devfn,
				    const u8 *edid, size_t edid_len, u32 *card_no,
				    u32 *connector_id);

/* -------------------------------------------------------------------------
 * Control device /dev/nvidia-dp-cec (helper backend, include/uapi v1)
 *
 * The shim owns the miscdevice, the wait queue, copy_{to,from}_user and
 * blocking; Rust owns the queue and all state. File semantics match the C
 * module at commit 66794f5 (kmod/nvidia-dp-cec.c): single opener, read()
 * returns whole struct nvdpcec_request records (at most 8 per call, -EINVAL
 * if len < one record, -EAGAIN if empty with O_NONBLOCK, else blocks),
 * write() takes whole struct nvdpcec_event records (-EINVAL otherwise),
 * poll() reports EPOLLIN while requests are queued.
 */

int nvdpcec_shim_ctl_register(void);   /* misc_register(), mode 0600 */
void nvdpcec_shim_ctl_unregister(void);
void nvdpcec_shim_ctl_wake(void);      /* requests were queued: wake readers/pollers */

int nvdpcec_rs_ctl_open(void);         /* 0, or -EBUSY if already open */
void nvdpcec_rs_ctl_release(void);
/* Move up to max queued requests into out; returns how many (0 if none). */
u32 nvdpcec_rs_ctl_pop(struct nvdpcec_request *out, u32 max);
bool nvdpcec_rs_ctl_readable(void);
/* Handle one event record; 0 or a negative errno (-EPROTO before HELLO). */
int nvdpcec_rs_ctl_event(const struct nvdpcec_event *ev);
/*
 * Handle one ioctl. arg points to a kernel copy of _IOC_SIZE(cmd) bytes; the
 * shim copies it in for _IOC_WRITE and back out for _IOC_READ when this
 * returns 0. Unknown cmd: -ENOTTY.
 */
long nvdpcec_rs_ctl_ioctl(u32 cmd, void *arg);

#endif /* NVDPCEC_SHIM_H */
