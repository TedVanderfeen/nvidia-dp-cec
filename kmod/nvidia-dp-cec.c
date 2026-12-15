// SPDX-License-Identifier: GPL-2.0 OR MIT
/*
 * nvidia-dp-cec: registers kernel CEC adapters for DisplayPort CEC-Tunneling-
 * over-AUX adapters attached to NVIDIA GPUs. The AUX I/O is done by the
 * userspace helper through the NVIDIA driver's RM API; this module only
 * bridges the CEC framework and the helper over /dev/nvidia-dp-cec
 * (include/uapi/nvidia-dp-cec.h). It uses no NVIDIA symbols.
 *
 * Adapter behaviour follows drivers/gpu/drm/display/drm_dp_cec.c.
 */

#include <linux/delay.h>
#include <linux/fs.h>
#include <linux/list.h>
#include <linux/miscdevice.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/poll.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/uaccess.h>
#include <linux/wait.h>
#include <linux/workqueue.h>
#include <media/cec.h>

#include "nvidia-dp-cec.h"

#define NVDPCEC_QUEUE_LEN 64

static_assert(sizeof(struct nvdpcec_request) == 32);
static_assert(sizeof(struct nvdpcec_event) == 32);
static_assert(sizeof(struct nvdpcec_adapter_add) == 128);

struct nvdpcec_adapter {
	struct list_head node;
	u32 id;
	char key[64];
	struct cec_adapter *cec;
	struct pci_dev *pdev;   /* reference held while registered */
	bool orphaned;          /* helper went away; removed unless re-added */
	bool tx_pending;        /* protected by queue_lock */
	/* last state requested by the CEC framework, replayed to a restarted helper */
	bool enabled, monitor_all;
	u16 log_addr_mask;
};

static struct {
	struct mutex lock;      /* adapters, next_id, open, hello */
	struct list_head adapters;
	u32 next_id;
	bool open;
	bool hello;

	spinlock_t queue_lock;
	struct nvdpcec_request queue[NVDPCEC_QUEUE_LEN];
	unsigned int head, count;
	wait_queue_head_t wait;
	bool helper_present;    /* READ_ONCE in CEC ops; set under queue_lock */

	struct workqueue_struct *wq;   /* own queue: system_wq is deprecated in 7.2+ */
	struct delayed_work orphan_work;
} st;

/* ---------------------------------------------------------------- queue */

/* tx_pending, if given, is set in the same critical section as the enqueue */
static int queue_request(const struct nvdpcec_request *req, bool *tx_pending)
{
	unsigned long flags;
	int ret = 0;

	spin_lock_irqsave(&st.queue_lock, flags);
	if (!st.helper_present) {
		ret = -ENODEV;
	} else if (st.count == NVDPCEC_QUEUE_LEN) {
		ret = -EBUSY;
	} else {
		st.queue[(st.head + st.count++) % NVDPCEC_QUEUE_LEN] = *req;
		if (tx_pending)
			*tx_pending = true;
	}
	spin_unlock_irqrestore(&st.queue_lock, flags);
	if (!ret)
		wake_up_interruptible(&st.wait);
	return ret;
}

/* ------------------------------------------------------------- CEC ops */

static int nvdpcec_adap_enable(struct cec_adapter *adap, bool enable)
{
	struct nvdpcec_adapter *a = cec_get_drvdata(adap);
	struct nvdpcec_request req = { .type = NVDPCEC_REQ_ENABLE, .id = a->id, .value = enable };
	int ret;

	WRITE_ONCE(a->enabled, enable);
	ret = queue_request(&req, NULL);

	/* disabling without a helper is fine: nothing is listening anyway */
	return enable ? ret : 0;
}

static int nvdpcec_adap_monitor_all_enable(struct cec_adapter *adap, bool enable)
{
	struct nvdpcec_adapter *a = cec_get_drvdata(adap);
	struct nvdpcec_request req = { .type = NVDPCEC_REQ_MONITOR_ALL, .id = a->id, .value = enable };
	int ret;

	WRITE_ONCE(a->monitor_all, enable);
	ret = queue_request(&req, NULL);

	return enable ? ret : 0;
}

static int nvdpcec_adap_log_addr(struct cec_adapter *adap, u8 addr)
{
	struct nvdpcec_adapter *a = cec_get_drvdata(adap);
	/* as drm_dp_cec_adap_log_addr(): the broadcast address is always set */
	u16 mask = 1 << CEC_LOG_ADDR_BROADCAST;
	struct nvdpcec_request req = { .type = NVDPCEC_REQ_LOG_ADDR_MASK, .id = a->id };
	int ret;

	if (addr != CEC_LOG_ADDR_INVALID)
		mask |= adap->log_addrs.log_addr_mask | (1 << addr);
	req.value = mask;
	WRITE_ONCE(a->log_addr_mask, mask);
	ret = queue_request(&req, NULL);
	return addr != CEC_LOG_ADDR_INVALID ? ret : 0;
}

static int nvdpcec_adap_transmit(struct cec_adapter *adap, u8 attempts, u32 signal_free_time,
				 struct cec_msg *msg)
{
	struct nvdpcec_adapter *a = cec_get_drvdata(adap);
	struct nvdpcec_request req = {
		.type = NVDPCEC_REQ_TRANSMIT,
		.id = a->id,
		.attempts = attempts,
		.len = msg->len,
	};

	if (msg->len < 1 || msg->len > NVDPCEC_MAX_MSG)
		return -EINVAL;
	memcpy(req.msg, msg->msg, msg->len);
	return queue_request(&req, &a->tx_pending);
}

static const struct cec_adap_ops nvdpcec_ops = {
	.adap_enable = nvdpcec_adap_enable,
	.adap_monitor_all_enable = nvdpcec_adap_monitor_all_enable,
	.adap_log_addr = nvdpcec_adap_log_addr,
	.adap_transmit = nvdpcec_adap_transmit,
};

/* ------------------------------------------------------------ adapters */

static struct nvdpcec_adapter *find_adapter(u32 id)
{
	struct nvdpcec_adapter *a;

	list_for_each_entry(a, &st.adapters, node)
		if (a->id == id)
			return a;
	return NULL;
}

/* Called with st.lock held. */
static void remove_adapter(struct nvdpcec_adapter *a)
{
	list_del(&a->node);
	cec_unregister_adapter(a->cec);
	pci_dev_put(a->pdev);
	kfree(a);
}

static int add_adapter(struct nvdpcec_adapter_add *add)
{
	u32 caps = CEC_CAP_DEFAULTS | CEC_CAP_NEEDS_HPD;
	u8 num_las = 1;
	struct cec_connector_info conn = {};
	struct nvdpcec_adapter *a;
	char name[sizeof(add->name)];
	int ret;

	add->key[sizeof(add->key) - 1] = '\0';
	strscpy(name, add->name, sizeof(name));
	if (!add->key[0])
		return -EINVAL;

	list_for_each_entry(a, &st.adapters, node) {
		if (strcmp(a->key, add->key) == 0) {
			/* a restarted helper reattaching: bring the adapter back to the
			 * state the framework last asked for, in the framework's order
			 * (enable before logical addresses) */
			struct nvdpcec_request req = { .id = a->id };

			a->orphaned = false;
			add->id = a->id;
			req.type = NVDPCEC_REQ_ENABLE;
			req.value = READ_ONCE(a->enabled);
			queue_request(&req, NULL);
			req.type = NVDPCEC_REQ_MONITOR_ALL;
			req.value = READ_ONCE(a->monitor_all);
			queue_request(&req, NULL);
			req.type = NVDPCEC_REQ_LOG_ADDR_MASK;
			req.value = READ_ONCE(a->log_addr_mask) | 1 << CEC_LOG_ADDR_BROADCAST;
			queue_request(&req, NULL);
			return 0;
		}
	}

	a = kzalloc(sizeof(*a), GFP_KERNEL);
	if (!a)
		return -ENOMEM;
	a->id = ++st.next_id;
	strscpy(a->key, add->key, sizeof(a->key));

	/* capabilities as in drm_dp_cec_attach() */
	if (add->caps & NVDPCEC_CAP_SNOOPING)
		caps |= CEC_CAP_MONITOR_ALL;
	if (add->caps & NVDPCEC_CAP_MULTIPLE_LA)
		num_las = CEC_MAX_LOG_ADDRS;
	if (add->flags & NVDPCEC_ADD_HAS_CONNECTOR)
		caps |= CEC_CAP_CONNECTOR_INFO;

	a->cec = cec_allocate_adapter(&nvdpcec_ops, a, name[0] ? name : NVDPCEC_DEVICE_NAME,
				      caps, num_las);
	if (IS_ERR(a->cec)) {
		ret = PTR_ERR(a->cec);
		kfree(a);
		return ret;
	}

	if (add->flags & NVDPCEC_ADD_HAS_CONNECTOR) {
		conn.type = CEC_CONNECTOR_TYPE_DRM;
		conn.drm.card_no = add->drm_card_no;
		conn.drm.connector_id = add->drm_connector_id;
		cec_s_conn_info(a->cec, &conn);
	}
	if (add->flags & NVDPCEC_ADD_HAS_PCI)
		a->pdev = pci_get_domain_bus_and_slot(add->pci_domain, add->pci_bus, add->pci_devfn);

	ret = cec_register_adapter(a->cec, a->pdev ? &a->pdev->dev : NULL);
	if (ret) {
		cec_delete_adapter(a->cec);
		pci_dev_put(a->pdev);
		kfree(a);
		return ret;
	}
	list_add_tail(&a->node, &st.adapters);
	add->id = a->id;
	return 0;
}

static void orphan_work_fn(struct work_struct *work)
{
	struct nvdpcec_adapter *a, *tmp;

	mutex_lock(&st.lock);
	list_for_each_entry_safe(a, tmp, &st.adapters, node)
		if (a->orphaned)
			remove_adapter(a);
	mutex_unlock(&st.lock);
}

/* -------------------------------------------------------- char device */

static int nvdpcec_open(struct inode *inode, struct file *file)
{
	unsigned long flags;
	int ret = 0;

	mutex_lock(&st.lock);
	if (st.open) {
		ret = -EBUSY;
	} else {
		st.open = true;
		st.hello = false;
		spin_lock_irqsave(&st.queue_lock, flags);
		st.head = 0;
		st.count = 0;
		st.helper_present = true;
		spin_unlock_irqrestore(&st.queue_lock, flags);
	}
	mutex_unlock(&st.lock);
	return ret ? ret : stream_open(inode, file);
}

static int nvdpcec_release(struct inode *inode, struct file *file)
{
	struct nvdpcec_adapter *a;
	unsigned long flags;

	mutex_lock(&st.lock);
	spin_lock_irqsave(&st.queue_lock, flags);
	st.helper_present = false;
	st.count = 0;
	spin_unlock_irqrestore(&st.queue_lock, flags);

	list_for_each_entry(a, &st.adapters, node) {
		bool pending;

		a->orphaned = true;
		spin_lock_irqsave(&st.queue_lock, flags);
		pending = a->tx_pending;
		a->tx_pending = false;
		spin_unlock_irqrestore(&st.queue_lock, flags);
		if (pending)
			cec_transmit_attempt_done(a->cec, CEC_TX_STATUS_ERROR | CEC_TX_STATUS_MAX_RETRIES);
	}
	st.open = false;
	mutex_unlock(&st.lock);

	if (!list_empty(&st.adapters))
		mod_delayed_work(st.wq, &st.orphan_work, msecs_to_jiffies(NVDPCEC_ORPHAN_GRACE_MS));
	return 0;
}

static long nvdpcec_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
	void __user *uarg = (void __user *)arg;
	struct nvdpcec_adapter *a;
	long ret = 0;

	mutex_lock(&st.lock);
	if (cmd != NVDPCEC_IOC_HELLO && !st.hello) {
		ret = -EPROTO;
		goto out;
	}

	switch (cmd) {
	case NVDPCEC_IOC_HELLO: {
		struct nvdpcec_hello h;

		if (copy_from_user(&h, uarg, sizeof(h))) {
			ret = -EFAULT;
			break;
		}
		if (h.version != NVDPCEC_UAPI_VERSION) {
			ret = -EPROTONOSUPPORT;
			break;
		}
		st.hello = true;
		break;
	}
	case NVDPCEC_IOC_ADD_ADAPTER: {
		struct nvdpcec_adapter_add add;

		if (copy_from_user(&add, uarg, sizeof(add))) {
			ret = -EFAULT;
			break;
		}
		ret = add_adapter(&add);
		if (!ret && copy_to_user(uarg, &add, sizeof(add)))
			ret = -EFAULT;
		break;
	}
	case NVDPCEC_IOC_REMOVE_ADAPTER: {
		struct nvdpcec_adapter_ref ref;

		if (copy_from_user(&ref, uarg, sizeof(ref))) {
			ret = -EFAULT;
			break;
		}
		a = find_adapter(ref.id);
		if (a)
			remove_adapter(a);
		else
			ret = -ENOENT;
		break;
	}
	case NVDPCEC_IOC_SET_PHYS_ADDR: {
		struct nvdpcec_phys_addr pa;

		if (copy_from_user(&pa, uarg, sizeof(pa))) {
			ret = -EFAULT;
			break;
		}
		a = find_adapter(pa.id);
		if (a)
			cec_s_phys_addr(a->cec, pa.phys_addr, false);
		else
			ret = -ENOENT;
		break;
	}
	default:
		ret = -ENOTTY;
	}
out:
	mutex_unlock(&st.lock);
	return ret;
}

static ssize_t nvdpcec_read(struct file *file, char __user *buf, size_t len, loff_t *ppos)
{
	struct nvdpcec_request batch[8];
	unsigned long flags;
	size_t n = 0, max = min(len / sizeof(batch[0]), ARRAY_SIZE(batch));
	int ret;

	if (!max)
		return -EINVAL;
	for (;;) {
		spin_lock_irqsave(&st.queue_lock, flags);
		while (n < max && st.count) {
			batch[n++] = st.queue[st.head];
			st.head = (st.head + 1) % NVDPCEC_QUEUE_LEN;
			st.count--;
		}
		spin_unlock_irqrestore(&st.queue_lock, flags);
		if (n)
			break;
		if (file->f_flags & O_NONBLOCK)
			return -EAGAIN;
		ret = wait_event_interruptible(st.wait, READ_ONCE(st.count) != 0);
		if (ret)
			return ret;
	}
	if (copy_to_user(buf, batch, n * sizeof(batch[0])))
		return -EFAULT;
	return n * sizeof(batch[0]);
}

static ssize_t nvdpcec_write(struct file *file, const char __user *buf, size_t len, loff_t *ppos)
{
	struct nvdpcec_event ev;
	size_t done = 0;

	if (len % sizeof(ev))
		return -EINVAL;
	mutex_lock(&st.lock);
	if (!st.hello) {
		mutex_unlock(&st.lock);
		return -EPROTO;
	}
	while (done < len) {
		struct nvdpcec_adapter *a;
		unsigned long flags;

		if (copy_from_user(&ev, buf + done, sizeof(ev))) {
			mutex_unlock(&st.lock);
			return done ? done : -EFAULT;
		}
		done += sizeof(ev);
		a = find_adapter(ev.id);
		if (!a)
			continue; /* removed meanwhile */

		if (ev.type == NVDPCEC_EVT_RX && ev.len >= 1 && ev.len <= NVDPCEC_MAX_MSG) {
			struct cec_msg msg = { .len = ev.len };

			memcpy(msg.msg, ev.msg, ev.len);
			cec_received_msg(a->cec, &msg);
		} else if (ev.type == NVDPCEC_EVT_TX_DONE) {
			bool pending;
			u8 status;

			spin_lock_irqsave(&st.queue_lock, flags);
			pending = a->tx_pending;
			a->tx_pending = false;
			spin_unlock_irqrestore(&st.queue_lock, flags);
			if (!pending)
				continue;
			/* same statuses as drm_dp_cec_handle_irq() */
			if (ev.status == NVDPCEC_TX_OK)
				status = CEC_TX_STATUS_OK;
			else if (ev.status == NVDPCEC_TX_NACK)
				status = CEC_TX_STATUS_NACK | CEC_TX_STATUS_MAX_RETRIES;
			else
				status = CEC_TX_STATUS_ERROR | CEC_TX_STATUS_MAX_RETRIES;
			cec_transmit_attempt_done(a->cec, status);
		}
	}
	mutex_unlock(&st.lock);
	return done;
}

static __poll_t nvdpcec_poll(struct file *file, poll_table *wait)
{
	poll_wait(file, &st.wait, wait);
	return READ_ONCE(st.count) ? EPOLLIN | EPOLLRDNORM : 0;
}

static const struct file_operations nvdpcec_fops = {
	.owner = THIS_MODULE,
	.open = nvdpcec_open,
	.release = nvdpcec_release,
	.read = nvdpcec_read,
	.write = nvdpcec_write,
	.poll = nvdpcec_poll,
	.unlocked_ioctl = nvdpcec_ioctl,
	.compat_ioctl = compat_ptr_ioctl,
};

static struct miscdevice nvdpcec_misc = {
	.minor = MISC_DYNAMIC_MINOR,
	.name = NVDPCEC_DEVICE_NAME,
	.fops = &nvdpcec_fops,
	.mode = 0600,
};

static int __init nvdpcec_init(void)
{
	int ret;

	mutex_init(&st.lock);
	INIT_LIST_HEAD(&st.adapters);
	spin_lock_init(&st.queue_lock);
	init_waitqueue_head(&st.wait);
	INIT_DELAYED_WORK(&st.orphan_work, orphan_work_fn);
	st.wq = alloc_ordered_workqueue("nvidia-dp-cec", 0);
	if (!st.wq)
		return -ENOMEM;
	ret = misc_register(&nvdpcec_misc);
	if (ret)
		destroy_workqueue(st.wq);
	return ret;
}

static void __exit nvdpcec_exit(void)
{
	struct nvdpcec_adapter *a, *tmp;

	misc_deregister(&nvdpcec_misc);
	cancel_delayed_work_sync(&st.orphan_work);
	destroy_workqueue(st.wq);
	mutex_lock(&st.lock);
	list_for_each_entry_safe(a, tmp, &st.adapters, node)
		remove_adapter(a);
	mutex_unlock(&st.lock);
}

module_init(nvdpcec_init);
module_exit(nvdpcec_exit);

MODULE_DESCRIPTION("HDMI-CEC over DisplayPort CEC tunneling for NVIDIA GPUs (helper-backed)");
MODULE_LICENSE("Dual MIT/GPL");
