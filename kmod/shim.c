// SPDX-License-Identifier: GPL-2.0 OR MIT
/*
 * C shim of nvidia-dp-cec.ko: marshals between the Rust part (nvdpcec_rs_*)
 * and kernel C APIs the prebuilt Rust bindings lack (tracker F18): the CEC
 * framework, DRM connector lookup, symbol_get() and the control device's file
 * operations, and the auxiliary devices the CEC adapters hang off. ABI and
 * semantics: shim.h. No decisions are made here
 * (AGENTS.md rule 8).
 *
 * The Rust crate root's module! owns module_init/module_exit, the license and
 * the description; this file adds the "gpu_access" and "unregister_delay"
 * parameters and the softdep to the same module.
 */

#include <linux/auxiliary_bus.h>
#include <linux/device.h>
#include <linux/fs.h>
#include <linux/idr.h>
#include <linux/kconfig.h>
#include <linux/kernel.h>
#include <linux/miscdevice.h>
#include <linux/module.h>
#include <linux/moduleparam.h>
#include <linux/mutex.h>
#include <linux/panic.h>
#include <linux/pci.h>
#include <linux/poll.h>
#include <linux/seq_file.h>
#include <linux/slab.h>
#include <linux/string.h>
#include <linux/uaccess.h>
#include <linux/wait.h>
#include <drm/drm_connector.h>
#include <drm/drm_device.h>
#include <drm/drm_drv.h>
#include <drm/drm_file.h>
#include <drm/drm_ioctl.h>
#include <drm/drm_mode_config.h>
#include <drm/drm_property.h>
#include <media/cec.h>

#include "shim.h"

static_assert(sizeof(struct nvdpcec_hello) == 4);
static_assert(sizeof(struct nvdpcec_display) == 48);
static_assert(__alignof__(struct nvdpcec_display) == 8);
static_assert(sizeof(struct nvdpcec_scan_done) == 8);
static_assert(sizeof(struct nvdpcec_request) == 32);
static_assert(sizeof(struct nvdpcec_event) == 32);
static_assert(NVDPCEC_MAX_MSG == CEC_MAX_MSG_SIZE);

/* -------------------------------------------------------------- module */

static char *gpu_access = "kernel";
module_param(gpu_access, charp, 0444);
MODULE_PARM_DESC(gpu_access,
		 "kernel = the module calls NVIDIA's in-kernel RM itself (default), userspace = /dev/nvidia-dp-cec for nvidia-dp-cec-helper; set by the installer, no fallback");

/* the variable and its default are Rust's (shim.h) */
module_param_named(unregister_delay, nvdpcec_param_unregister_delay, uint, 0444);
MODULE_PARM_DESC(unregister_delay,
		 "seconds a CEC adapter stays registered after its display is gone, 0: unregister at once, >= 1000: never unregister");

/*
 * nvidia.ko first, so kernel GPU access finds nvidia_get_rm_ops(), and
 * nvidia-drm, which attaches the GPUs and provides the DRM connectors
 */
MODULE_SOFTDEP("pre: nvidia nvidia-drm");

const char *nvdpcec_shim_param_gpu_access(void)
{
	return gpu_access;
}

bool nvdpcec_shim_kcfi(void)
{
	/* CONFIG_CFI_CLANG became CONFIG_CFI in 6.18 (arch/Kconfig, v7.3) */
	return IS_ENABLED(CONFIG_CFI) || IS_ENABLED(CONFIG_CFI_CLANG);
}

/* ------------------------------------------------- adapter parent devices */

/*
 * Each CEC adapter's parent is an auxiliary device under the GPU, bound to
 * this driver, so that cec_register_adapter() makes this module the owner of
 * /dev/cecN (shim.h, nvdpcec_shim_cec_add). The devices are created and freed
 * by the auxiliary bus core (auxiliary_device_create/destroy).
 */
#define NVDPCEC_AUX_DEVNAME "cec"

static DEFINE_IDA(nvdpcec_aux_ida);

static int nvdpcec_aux_probe(struct auxiliary_device *auxdev, const struct auxiliary_device_id *id)
{
	return 0;
}

static const struct auxiliary_device_id nvdpcec_aux_ids[] = {
	{ .name = KBUILD_MODNAME "." NVDPCEC_AUX_DEVNAME },
	{}
};

static struct auxiliary_driver nvdpcec_aux_driver = {
	.name = NVDPCEC_AUX_DEVNAME,
	.probe = nvdpcec_aux_probe,
	.id_table = nvdpcec_aux_ids,
};

int nvdpcec_shim_init(void)
{
	return auxiliary_driver_register(&nvdpcec_aux_driver);
}

void nvdpcec_shim_exit(void)
{
	auxiliary_driver_unregister(&nvdpcec_aux_driver);
	ida_destroy(&nvdpcec_aux_ida);
}

/* ---------------------------------------------------------- CEC adapters */

struct nvdpcec_cec {
	struct cec_adapter *adap;          /* drvdata: the Rust priv */
	struct auxiliary_device *auxdev;   /* parent, bound to nvdpcec_aux_driver */
	int id;                            /* auxdev id from nvdpcec_aux_ida */
};

static int nvdpcec_cec_enable(struct cec_adapter *adap, bool enable)
{
	return nvdpcec_rs_adap_enable(cec_get_drvdata(adap), enable);
}

static int nvdpcec_cec_monitor_all_enable(struct cec_adapter *adap, bool enable)
{
	return nvdpcec_rs_adap_monitor_all(cec_get_drvdata(adap), enable);
}

static int nvdpcec_cec_log_addr(struct cec_adapter *adap, u8 addr)
{
	/* as drm_dp_cec_adap_log_addr(): the broadcast address is always set */
	u16 mask = BIT(CEC_LOG_ADDR_BROADCAST);
	bool valid = addr != CEC_LOG_ADDR_INVALID;

	if (valid)
		mask |= adap->log_addrs.log_addr_mask | BIT(addr);
	return nvdpcec_rs_adap_log_addr(cec_get_drvdata(adap), mask, valid);
}

static int nvdpcec_cec_transmit(struct cec_adapter *adap, u8 attempts, u32 signal_free_time,
				struct cec_msg *msg)
{
	return nvdpcec_rs_adap_transmit(cec_get_drvdata(adap), attempts, msg->msg, msg->len);
}

static void nvdpcec_cec_status(struct cec_adapter *adap, struct seq_file *file)
{
	char buf[192];
	size_t n = nvdpcec_rs_adap_status(cec_get_drvdata(adap), buf, sizeof(buf));

	seq_write(file, buf, n);
}

static const struct cec_adap_ops nvdpcec_cec_ops = {
	.adap_enable = nvdpcec_cec_enable,
	.adap_monitor_all_enable = nvdpcec_cec_monitor_all_enable,
	.adap_log_addr = nvdpcec_cec_log_addr,
	.adap_transmit = nvdpcec_cec_transmit,
	.adap_status = nvdpcec_cec_status,
};

struct nvdpcec_cec *nvdpcec_shim_cec_add(const struct nvdpcec_cec_desc *desc, void *priv,
					 int *err)
{
	/* capabilities as in drm_dp_cec_attach() */
	u32 caps = CEC_CAP_DEFAULTS | CEC_CAP_NEEDS_HPD;
	struct nvdpcec_cec *cec;
	struct pci_dev *pdev;
	int ret;

	/* cec_register_adapter() WARNs on a NULL parent */
	pdev = pci_get_domain_bus_and_slot(desc->pci_domain, desc->pci_bus, desc->pci_devfn);
	if (!pdev) {
		*err = -ENODEV;
		return NULL;
	}
	cec = kzalloc(sizeof(*cec), GFP_KERNEL);
	if (!cec) {
		ret = -ENOMEM;
		goto err_pdev;
	}
	cec->id = ida_alloc(&nvdpcec_aux_ida, GFP_KERNEL);
	if (cec->id < 0) {
		ret = cec->id;
		goto err_free;
	}
	/* the device holds its own reference on the parent */
	cec->auxdev = auxiliary_device_create(&pdev->dev, KBUILD_MODNAME, NVDPCEC_AUX_DEVNAME,
					      NULL, cec->id);
	if (!cec->auxdev) {
		ret = -ENOMEM;
		goto err_ida;
	}
	/* bound synchronously when created; the adapter's owner is its driver's */
	if (!cec->auxdev->dev.driver) {
		ret = -ENODEV;
		goto err_auxdev;
	}

	if (desc->monitor_all)
		caps |= CEC_CAP_MONITOR_ALL;
	if (desc->has_connector)
		caps |= CEC_CAP_CONNECTOR_INFO;
	cec->adap = cec_allocate_adapter(&nvdpcec_cec_ops, priv, desc->name, caps,
					 desc->multiple_la ? CEC_MAX_LOG_ADDRS : 1);
	if (IS_ERR(cec->adap)) {
		ret = PTR_ERR(cec->adap);
		goto err_auxdev;
	}

	if (desc->has_connector) {
		struct cec_connector_info conn = {
			.type = CEC_CONNECTOR_TYPE_DRM,
			.drm.card_no = desc->drm_card_no,
			.drm.connector_id = desc->drm_connector_id,
		};

		cec_s_conn_info(cec->adap, &conn);
	}

	ret = cec_register_adapter(cec->adap, &cec->auxdev->dev);
	if (ret) {
		cec_delete_adapter(cec->adap);
		goto err_auxdev;
	}
	pci_dev_put(pdev);
	return cec;

err_auxdev:
	auxiliary_device_destroy(cec->auxdev);
err_ida:
	ida_free(&nvdpcec_aux_ida, cec->id);
err_free:
	kfree(cec);
err_pdev:
	pci_dev_put(pdev);
	*err = ret;
	return NULL;
}

void nvdpcec_shim_cec_remove(struct nvdpcec_cec *cec)
{
	cec_unregister_adapter(cec->adap);
	/*
	 * Unregisters the parent; open /dev/cecN handles keep its memory (freed by
	 * the auxiliary bus core) and this module until they are closed.
	 */
	auxiliary_device_destroy(cec->auxdev);
	ida_free(&nvdpcec_aux_ida, cec->id);
	kfree(cec);
}

void nvdpcec_shim_cec_set_phys_addr(struct nvdpcec_cec *cec, u16 pa)
{
	cec_s_phys_addr(cec->adap, pa, false);
}

void nvdpcec_shim_cec_received(struct nvdpcec_cec *cec, const u8 *msg, u8 len)
{
	struct cec_msg m = { .len = len };

	if (WARN_ON_ONCE(!len || len > CEC_MAX_MSG_SIZE))
		return;
	memcpy(m.msg, msg, len);
	cec_received_msg(cec->adap, &m);
}

void nvdpcec_shim_cec_tx_done(struct nvdpcec_cec *cec, u32 status)
{
	/* same statuses as drm_dp_cec_handle_irq() */
	u8 st;

	if (status == NVDPCEC_TX_OK)
		st = CEC_TX_STATUS_OK;
	else if (status == NVDPCEC_TX_NACK)
		st = CEC_TX_STATUS_NACK | CEC_TX_STATUS_MAX_RETRIES;
	else
		st = CEC_TX_STATUS_ERROR | CEC_TX_STATUS_MAX_RETRIES;
	cec_transmit_attempt_done(cec->adap, st);
}

/* --------------------------------------------------------------- NVIDIA RM */

/*
 * Local declaration so this file builds without NVIDIA headers. Source:
 * kernel-open/common/inc/nv-modeset-interface.h,
 *   NV_STATUS nvidia_get_rm_ops(nvidia_modeset_rm_ops_t *rm_ops);
 * NV_STATUS is NvU32 (src/common/sdk/nvidia/inc/nvstatus.h); unchanged in
 * 565.57.01 and 620.85.02. Only used through symbol_get(), so the module has
 * no link-time reference to nvidia.ko (AGENTS.md rule 5).
 */
u32 nvidia_get_rm_ops(void *rm_ops);

nvdpcec_get_rm_ops_fn nvdpcec_shim_rm_get(int *err)
{
	nvdpcec_get_rm_ops_fn fn;

	if (test_taint(TAINT_PROPRIETARY_MODULE)) {
		*err = -EPERM;
		return NULL;
	}
	fn = symbol_get(nvidia_get_rm_ops);
	if (!fn)
		*err = -ENOENT;
	return fn;
}

void nvdpcec_shim_rm_put(void)
{
	symbol_put(nvidia_get_rm_ops);
}

/* -------------------------------------------------------------------- DRM */

/*
 * device_for_each_child() callback: the DRM primary minor among the PCI
 * device's children. A minor's kdev has DRM_MAJOR and its drvdata is the
 * struct drm_minor (drm_sysfs_minor_alloc()); the minor lives as long as its
 * drm_device, on which we take a reference.
 */
static int nvdpcec_drm_primary(struct device *dev, void *data)
{
	struct drm_minor **out = data;
	struct drm_minor *minor;

	if (MAJOR(dev->devt) != DRM_MAJOR)
		return 0;
	minor = dev_get_drvdata(dev);
	if (!minor || minor->type != DRM_MINOR_PRIMARY)
		return 0;
	drm_dev_get(minor->dev);
	*out = minor;
	return 1;
}

int nvdpcec_shim_drm_find_connector(u32 pci_domain, u32 pci_bus, u32 pci_devfn,
				    const u8 *edid, size_t edid_len, u32 *card_no,
				    u32 *connector_id, char *name, size_t name_len)
{
	struct drm_connector_list_iter iter;
	struct drm_connector *connector;
	struct drm_minor *minor = NULL;
	struct pci_dev *pdev;
	struct drm_device *drm;
	unsigned int matches = 0;
	u32 card, id = 0;
	char conn_name[32] = "";

	pdev = pci_get_domain_bus_and_slot(pci_domain, pci_bus, pci_devfn);
	if (!pdev)
		return -ENODEV;
	device_for_each_child(&pdev->dev, &minor, nvdpcec_drm_primary);
	pci_dev_put(pdev);
	if (!minor)
		return -ENODEV;
	drm = minor->dev;
	if (!edid_len) {
		drm_dev_put(drm);
		return -ENOENT;
	}

	/*
	 * edid_blob_ptr is what the connector's sysfs "edid" file shows (as
	 * drm_edid_connector_property_show(), which is not exported); it is
	 * protected by mode_config.mutex.
	 */
	mutex_lock(&drm->mode_config.mutex);
	drm_connector_list_iter_begin(drm, &iter);
	drm_for_each_connector_iter(connector, &iter) {
		const struct drm_property_blob *blob = connector->edid_blob_ptr;

		if (blob && blob->length == edid_len && !memcmp(blob->data, edid, edid_len)) {
			matches++;
			id = connector->base.id;
			strscpy(conn_name, connector->name, sizeof(conn_name));
		}
	}
	drm_connector_list_iter_end(&iter);
	mutex_unlock(&drm->mode_config.mutex);

	card = minor->index;
	drm_dev_put(drm);
	if (matches > 1)
		return -EEXIST;
	if (!matches)
		return -ENOENT;
	*card_no = card;
	*connector_id = id;
	strscpy(name, conn_name, name_len);
	return 0;
}

/* ---------------------------------------------------------- debug messages */

void nvdpcec_shim_debug_dp_irq(u32 gpu, u32 display_id)
{
	pr_debug(KBUILD_MODNAME ": DP IRQ, GPU %u display %#x\n", gpu, display_id);
}

/* --------------------------------------------------------- control device */

#define NVDPCEC_READ_BATCH 8

static DECLARE_WAIT_QUEUE_HEAD(nvdpcec_ctl_wait);

/* kernel copy of an ioctl argument: large enough and aligned for every uapi v2 ioctl */
union nvdpcec_ioctl_arg {
	struct nvdpcec_hello hello;
	struct nvdpcec_display display;
	struct nvdpcec_scan_done scan_done;
};

static int nvdpcec_ctl_open(struct inode *inode, struct file *file)
{
	int ret = nvdpcec_rs_ctl_open();

	return ret ? ret : stream_open(inode, file);
}

static int nvdpcec_ctl_release(struct inode *inode, struct file *file)
{
	nvdpcec_rs_ctl_release();
	return 0;
}

static ssize_t nvdpcec_ctl_read(struct file *file, char __user *buf, size_t len, loff_t *ppos)
{
	struct nvdpcec_request batch[NVDPCEC_READ_BATCH];
	u32 max = min(len / sizeof(batch[0]), ARRAY_SIZE(batch));
	u32 n;
	int ret;

	if (!max)
		return -EINVAL;
	while (!(n = nvdpcec_rs_ctl_pop(batch, max))) {
		if (file->f_flags & O_NONBLOCK)
			return -EAGAIN;
		ret = wait_event_interruptible(nvdpcec_ctl_wait, nvdpcec_rs_ctl_readable());
		if (ret)
			return ret;
	}
	if (copy_to_user(buf, batch, n * sizeof(batch[0])))
		return -EFAULT;
	return n * sizeof(batch[0]);
}

static ssize_t nvdpcec_ctl_write(struct file *file, const char __user *buf, size_t len,
				 loff_t *ppos)
{
	struct nvdpcec_event ev;
	size_t done = 0;
	int ret;

	if (len % sizeof(ev))
		return -EINVAL;
	while (done < len) {
		if (copy_from_user(&ev, buf + done, sizeof(ev)))
			return done ? done : -EFAULT;
		ret = nvdpcec_rs_ctl_event(&ev);
		if (ret)
			return done ? done : ret;
		done += sizeof(ev);
	}
	return done;
}

static __poll_t nvdpcec_ctl_poll(struct file *file, poll_table *wait)
{
	poll_wait(file, &nvdpcec_ctl_wait, wait);
	return nvdpcec_rs_ctl_readable() ? EPOLLIN | EPOLLRDNORM : 0;
}

static long nvdpcec_ctl_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
	union nvdpcec_ioctl_arg karg = {};
	void __user *uarg = (void __user *)arg;
	unsigned int size = _IOC_SIZE(cmd);
	long ret;

	if (size > sizeof(karg))
		return -ENOTTY;
	if ((_IOC_DIR(cmd) & _IOC_WRITE) && copy_from_user(&karg, uarg, size))
		return -EFAULT;
	ret = nvdpcec_rs_ctl_ioctl(cmd, &karg);
	if (!ret && (_IOC_DIR(cmd) & _IOC_READ) && copy_to_user(uarg, &karg, size))
		return -EFAULT;
	return ret;
}

static const struct file_operations nvdpcec_ctl_fops = {
	.owner = THIS_MODULE,
	.open = nvdpcec_ctl_open,
	.release = nvdpcec_ctl_release,
	.read = nvdpcec_ctl_read,
	.write = nvdpcec_ctl_write,
	.poll = nvdpcec_ctl_poll,
	.unlocked_ioctl = nvdpcec_ctl_ioctl,
	.compat_ioctl = compat_ptr_ioctl,
};

static struct miscdevice nvdpcec_ctl_misc = {
	.minor = MISC_DYNAMIC_MINOR,
	.name = NVDPCEC_DEVICE_NAME,
	.fops = &nvdpcec_ctl_fops,
	.mode = 0600,
};

int nvdpcec_shim_ctl_register(void)
{
	return misc_register(&nvdpcec_ctl_misc);
}

void nvdpcec_shim_ctl_unregister(void)
{
	misc_deregister(&nvdpcec_ctl_misc);
}

void nvdpcec_shim_ctl_wake(void)
{
	wake_up_interruptible(&nvdpcec_ctl_wait);
}

int nvdpcec_shim_copy_from_user(void *dst, u64 uptr, u32 len)
{
	return copy_from_user(dst, u64_to_user_ptr(uptr), len) ? -EFAULT : 0;
}
