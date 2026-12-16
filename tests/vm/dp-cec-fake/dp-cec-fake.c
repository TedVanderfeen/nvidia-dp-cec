// SPDX-License-Identifier: GPL-2.0-or-later
/*
 * dp-cec-fake: test module for tests/vm, never shipped. It drives the kernel's
 * own DisplayPort CEC-Tunneling-over-AUX code (drivers/gpu/drm/display/
 * drm_dp_cec.c, shared by amdgpu, i915 and nouveau) through an emulated DPCD
 * instead of a GPU, and logs every access to DP_CEC_TUNNELING_CONTROL (0x3001).
 *
 * The emulated branch device has CEC tunneling with snooping. A transmit
 * completes at once: polls are NACKed, anything else is sent. With HPD low,
 * the CEC registers after the capability byte fail with -EIO, as a DP-to-HDMI
 * adapter does while the sink is gone.
 *
 * /sys/kernel/debug/dp_cec_fake/hpd: write 1 for a sink with physical address
 * 1.0.0.0 (drm_dp_cec_attach()), 0 for HPD low (drm_dp_cec_unset_edid()).
 */

#define pr_fmt(fmt) KBUILD_MODNAME ": " fmt

#include <linux/debugfs.h>
#include <linux/kstrtox.h>
#include <linux/module.h>
#include <linux/platform_device.h>
#include <linux/slab.h>
#include <linux/workqueue.h>
#include <drm/display/drm_dp_helper.h>
#include <drm/drm_connector.h>
#include <drm/drm_device.h>
#include <drm/drm_file.h>
#include <media/cec.h>

static u8 dpcd[0x3100];         /* guarded by aux.hw_mutex, held around every transfer */
static bool hpd;
static struct drm_dp_aux aux;
static struct drm_device *drm;
static struct drm_minor *minor;
static struct drm_connector *connector;
static struct platform_device *pdev;
static struct work_struct irq_work;
static struct dentry *dir;

/* What a driver does on IRQ_HPD */
static void irq_fn(struct work_struct *work)
{
	drm_dp_cec_irq(&aux);
}

static void write_byte(unsigned int addr, u8 val)
{
	switch (addr) {
	case DP_DEVICE_SERVICE_IRQ_VECTOR_ESI1:
	case DP_CEC_TUNNELING_IRQ_FLAGS:
		dpcd[addr] &= ~val;     /* write 1 to clear */
		return;
	case DP_CEC_TUNNELING_CONTROL:
		pr_info("0x3001 <- 0x%02x (tunneling %s, snooping %s)\n", val,
			str_on_off(val & DP_CEC_TUNNELING_ENABLE),
			str_on_off(val & DP_CEC_SNOOPING_ENABLE));
		break;
	case DP_CEC_TX_MESSAGE_INFO:
		if (val & DP_CEC_TX_MESSAGE_SEND) {
			bool poll = !(val & DP_CEC_TX_MESSAGE_LEN_MASK);

			dpcd[DP_CEC_TUNNELING_IRQ_FLAGS] |=
				poll ? DP_CEC_TX_ADDRESS_NACK_ERROR : DP_CEC_TX_MESSAGE_SENT;
			dpcd[DP_DEVICE_SERVICE_IRQ_VECTOR_ESI1] |= DP_CEC_IRQ;
			val &= ~DP_CEC_TX_MESSAGE_SEND;
			schedule_work(&irq_work);
		}
		break;
	}
	dpcd[addr] = val;
}

static ssize_t fake_transfer(struct drm_dp_aux *a, struct drm_dp_aux_msg *msg)
{
	bool read = msg->request == DP_AUX_NATIVE_READ;
	unsigned int addr = msg->address, i;
	u8 *buf = msg->buffer;

	if (!read && msg->request != DP_AUX_NATIVE_WRITE)
		return -EIO;            /* no I2C over AUX */
	if (!hpd && addr <= DP_CEC_TUNNELING_CONTROL + 0xff &&
	    addr + msg->size > DP_CEC_TUNNELING_CONTROL) {
		pr_info("%s 0x%04x with HPD low: -EIO\n", read ? "read" : "write", addr);
		return -EIO;
	}
	for (i = 0; i < msg->size; i++) {
		unsigned int at = addr + i;

		if (at >= sizeof(dpcd)) {
			if (read)
				buf[i] = 0;
		} else if (read) {
			buf[i] = dpcd[at];
		} else {
			write_byte(at, buf[i]);
		}
	}
	if (read && addr <= DP_CEC_TUNNELING_CONTROL && addr + msg->size > DP_CEC_TUNNELING_CONTROL)
		pr_info("0x3001 read 0x%02x\n", dpcd[DP_CEC_TUNNELING_CONTROL]);
	msg->reply = DP_AUX_NATIVE_REPLY_ACK;
	return msg->size;
}

static ssize_t hpd_write(struct file *file, const char __user *ubuf, size_t count,
			 loff_t *ppos)
{
	bool on;
	int ret = kstrtobool_from_user(ubuf, count, &on);

	if (ret)
		return ret;
	pr_info("HPD %s\n", on ? "high" : "low");
	if (on) {
		hpd = true;
		drm_dp_cec_attach(&aux, 0x1000);
	} else {
		hpd = false;
		drm_dp_cec_unset_edid(&aux);
	}
	return count;
}

static const struct file_operations hpd_fops = {
	.owner = THIS_MODULE,
	.write = hpd_write,
};

/* The parent of /dev/cecN must be bound: the CEC core takes its driver's owner */
static int fake_probe(struct platform_device *p)
{
	return 0;
}

static struct platform_driver fake_driver = {
	.probe = fake_probe,
	.driver.name = KBUILD_MODNAME,
};

static int __init fake_init(void)
{
	int ret = platform_driver_register(&fake_driver);

	if (ret)
		return ret;
	pdev = platform_device_register_simple(KBUILD_MODNAME, -1, NULL, 0);
	if (IS_ERR(pdev)) {
		ret = PTR_ERR(pdev);
		goto err_drv;
	}
	ret = -ENOMEM;
	drm = kzalloc(sizeof(*drm), GFP_KERNEL);
	minor = kzalloc(sizeof(*minor), GFP_KERNEL);
	connector = kzalloc(sizeof(*connector), GFP_KERNEL);
	if (!drm || !minor || !connector)
		goto err_free;
	/* what cec_fill_conn_info_from_drm() and drm_dp_cec_attach() read */
	drm->dev = &pdev->dev;
	drm->primary = minor;
	connector->dev = drm;
	connector->name = "DP-1";
	connector->base.id = 42;

	dpcd[DP_DPCD_REV] = 0x12;
	dpcd[DP_CEC_TUNNELING_CAPABILITY] = DP_CEC_TUNNELING_CAPABLE | DP_CEC_SNOOPING_CAPABLE;
	INIT_WORK(&irq_work, irq_fn);
	aux.name = KBUILD_MODNAME;
	aux.dev = &pdev->dev;
	aux.transfer = fake_transfer;
	drm_dp_aux_init(&aux);
	drm_dp_cec_register_connector(&aux, connector);
	dir = debugfs_create_dir(KBUILD_MODNAME, NULL);
	debugfs_create_file("hpd", 0200, dir, NULL, &hpd_fops);
	return 0;

err_free:
	kfree(connector);
	kfree(minor);
	kfree(drm);
	platform_device_unregister(pdev);
err_drv:
	platform_driver_unregister(&fake_driver);
	return ret;
}

static void __exit fake_exit(void)
{
	debugfs_remove_recursive(dir);
	drm_dp_cec_unregister_connector(&aux);
	cancel_work_sync(&irq_work);
	kfree(connector);
	kfree(minor);
	kfree(drm);
	platform_device_unregister(pdev);
	platform_driver_unregister(&fake_driver);
}

module_init(fake_init);
module_exit(fake_exit);

MODULE_DESCRIPTION("tests/vm: drm_dp_cec.c on an emulated DPCD");
MODULE_LICENSE("GPL");
