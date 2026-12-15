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
 * Rust mirrors these declarations by hand in shim.rs; keep both sides
 * identical.
 */
#ifndef NVDPCEC_SHIM_H
#define NVDPCEC_SHIM_H

#include <linux/types.h>

#include "nvidia-dp-cec.h"

/* -------------------------------------------------------------------------
 * Module parameter
 */

/*
 * Value of the "gpu_access" module parameter: a NUL-terminated string, never
 * NULL, fixed while the module is loaded (charp, 0444, default "kernel").
 * Rust parses it ("kernel" or "userspace").
 */
const char *nvdpcec_shim_param_gpu_access(void);

/*
 * The "unregister_delay" module parameter (uint, 0444, seconds), as
 * drm_dp_cec_unregister_delay: 0 = unregister at once, >= 1000 = never. The
 * variable is defined in Rust (shim.rs), which owns its default; shim.c only
 * declares the parameter on it. Written by the kernel only while loading.
 */
extern unsigned int nvdpcec_param_unregister_delay;

/*
 * Kernel control-flow integrity (CONFIG_CFI, called CONFIG_CFI_CLANG before
 * 6.18) is enabled. Rust calls nvidia.ko's ops through function pointers whose
 * kCFI type hashes need not match nvidia's C prototypes, so kernel GPU access
 * is refused on such kernels.
 */
bool nvdpcec_shim_kcfi(void);

/*
 * First and last calls of module init/exit: register/unregister the auxiliary
 * driver that owns the CEC adapters' parent devices (see nvdpcec_shim_cec_add).
 */
int nvdpcec_shim_init(void);
void nvdpcec_shim_exit(void);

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
	/* the GPU, the parent's parent in sysfs */
	u32 pci_domain;
	u32 pci_bus;
	u32 pci_devfn;
};

/*
 * Allocate and register a CEC adapter with caps CEC_CAP_DEFAULTS |
 * CEC_CAP_NEEDS_HPD plus what desc asks for (as drm_dp_cec_attach()). priv is
 * passed back to every nvdpcec_rs_adap_* call for this adapter. Returns NULL
 * and sets *err to a negative errno on failure: -ENODEV if the PCI device does
 * not exist.
 *
 * The adapter's parent is an auxiliary device "nvidia_dp_cec.cec.N" under the
 * GPU, bound to this module's auxiliary driver. cec_register_adapter() takes
 * the /dev/cecN owner from the parent's driver, so an open /dev/cecN pins this
 * module, whose cec_adap_ops the framework reads until the last file handle
 * is closed (cec_release(), cec_delete_adapter()). With the GPU itself as the
 * parent it would pin nvidia.ko instead.
 */
struct nvdpcec_cec *nvdpcec_shim_cec_add(const struct nvdpcec_cec_desc *desc, void *priv,
					 int *err);

/*
 * cec_unregister_adapter(), then removes the parent device. No
 * nvdpcec_rs_adap_* call for this adapter happens after it returns. The
 * framework marks the adapter unregistered before it disables it, so in
 * 6.17-7.3 it does not call nvdpcec_rs_adap_enable(priv, false) from here: the
 * caller leaves the hardware idle itself. It still takes the adapter lock, so
 * the caller must not hold a lock that the nvdpcec_rs_adap_* callbacks take.
 */
void nvdpcec_shim_cec_remove(struct nvdpcec_cec *cec);

/*
 * nvdpcec_shim_cec_set_phys_addr/received/tx_done take the adapter lock: never
 * call them while holding a lock that the nvdpcec_rs_adap_* callbacks take.
 */

/* cec_s_phys_addr(adap, pa, false); CEC_PHYS_ADDR_INVALID unsets it. */
void nvdpcec_shim_cec_set_phys_addr(struct nvdpcec_cec *cec, u16 pa);

/* cec_received_msg() for msg[0..len), len 1..NVDPCEC_MAX_MSG; others are dropped with a WARN. */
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
/*
 * adap_status() (debugfs /sys/kernel/debug/cec/cecN/status): writes the
 * adapter's status lines into buf[0..len) and returns their length (no NUL),
 * truncated to fit. Takes no lock and does no AUX I/O.
 */
size_t nvdpcec_rs_adap_status(void *priv, char *buf, size_t len);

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
 * current EDID is byte-identical to edid[0..edid_len), compared the way the
 * connector's sysfs "edid" file reads it. Returns 0 and fills *card_no
 * (primary minor index, N in /dev/dri/cardN), *connector_id (DRM object id)
 * and name[0..name_len) (connector name such as "DP-1", NUL-terminated,
 * truncated) on a unique match; -ENOENT if none matches (always for an empty
 * EDID); -EEXIST if several do; -ENODEV if the PCI device or its DRM card does
 * not exist (yet).
 */
int nvdpcec_shim_drm_find_connector(u32 pci_domain, u32 pci_bus, u32 pci_devfn,
				    const u8 *edid, size_t edid_len, u32 *card_no,
				    u32 *connector_id, char *name, size_t name_len);

/* -------------------------------------------------------------------------
 * Debug messages
 */

/*
 * pr_debug() of one RM DP IRQ callback (GPU index, display id), which the Rust
 * pr_debug! can't do: it has no dynamic debug. Enable with
 *   echo 'module nvidia_dp_cec +p' > /sys/kernel/debug/dynamic_debug/control
 * Callable from the RM event callback (no locks, no sleeping).
 */
void nvdpcec_shim_debug_dp_irq(u32 gpu, u32 display_id);

/* -------------------------------------------------------------------------
 * Control device /dev/nvidia-dp-cec (userspace GPU access, include/uapi v2)
 *
 * The shim owns the miscdevice, the wait queue, copy_{to,from}_user and
 * blocking; Rust owns the queue and all state. File semantics match the C
 * module at commit 66794f5 (kmod/nvidia-dp-cec.c): single opener, read()
 * returns whole struct nvdpcec_request records (at most 8 per call, -EINVAL
 * if len < one record, -EAGAIN if empty with O_NONBLOCK, else blocks),
 * write() takes whole struct nvdpcec_event records (-EINVAL otherwise),
 * poll() reports EPOLLIN while requests are queued.
 *
 * Differences from that module, all before Rust is called:
 * - write() of 0 bytes returns 0, even before HELLO (was -EPROTO);
 * - write() hands records to nvdpcec_rs_ctl_event() one at a time and
 *   returns the bytes done so far, or the first record's errno;
 * - ioctl: the kernel copy holds at most 48 bytes (sizeof(struct
 *   nvdpcec_display)); a cmd with a larger _IOC_SIZE gets -ENOTTY, even
 *   before HELLO (was -EPROTO); a copy-in fault gets -EFAULT.
 */

int nvdpcec_shim_ctl_register(void);   /* misc_register(), mode 0600 */
void nvdpcec_shim_ctl_unregister(void);
void nvdpcec_shim_ctl_wake(void);      /* requests were queued: wake readers/pollers */
/*
 * copy_from_user(dst, u64_to_user_ptr(uptr), len) during an ioctl (the
 * EDID of NVDPCEC_IOC_DISPLAY); 0 or -EFAULT. Process context, may sleep.
 */
int nvdpcec_shim_copy_from_user(void *dst, u64 uptr, u32 len);

int nvdpcec_rs_ctl_open(void);         /* 0, or -EBUSY if already open */
void nvdpcec_rs_ctl_release(void);
/* Move up to max queued requests into out; returns how many (0 if none). */
u32 nvdpcec_rs_ctl_pop(struct nvdpcec_request *out, u32 max);
/*
 * Requests are queued. Runs as the wait_event_interruptible() condition (task
 * state TASK_INTERRUPTIBLE) and from poll(): must not sleep.
 */
bool nvdpcec_rs_ctl_readable(void);
/*
 * Handle one event record; 0 or a negative errno (-EPROTO before HELLO).
 * Records for unknown adapter ids are ignored (0).
 */
int nvdpcec_rs_ctl_event(const struct nvdpcec_event *ev);
/*
 * Handle one ioctl. arg points to a kernel copy of _IOC_SIZE(cmd) bytes; the
 * shim copies it in for _IOC_WRITE and back out for _IOC_READ when this
 * returns 0. Unknown cmd: -ENOTTY.
 */
long nvdpcec_rs_ctl_ioctl(u32 cmd, void *arg);

#endif /* NVDPCEC_SHIM_H */
