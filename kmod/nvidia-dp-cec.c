// SPDX-License-Identifier: GPL-2.0 OR MIT
/*
 * nvidia-dp-cec: registers kernel CEC adapters (/dev/cecN) for DisplayPort
 * CEC-Tunneling-over-AUX adapters attached to NVIDIA GPUs. nvidia-dp-cec-helper
 * does all RM access, display discovery and AUX I/O; this module only bridges
 * drivers/media/cec and the helper over /dev/nvidia-dp-cec, interface
 * 0.3 (include/uapi/nvidia-dp-cec.h). It references no NVIDIA symbols.
 *
 * Adapter behaviour follows drivers/gpu/drm/display/drm_dp_cec.c.
 */

#define pr_fmt(fmt) KBUILD_MODNAME ": " fmt

#include <linux/auxiliary_bus.h>
#include <linux/delay.h>
#include <linux/fs.h>
#include <linux/idr.h>
#include <linux/list.h>
#include <linux/miscdevice.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/poll.h>
#include <linux/seq_file.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/string.h>
#include <linux/uaccess.h>
#include <linux/wait.h>
#include <linux/workqueue.h>
#include <media/cec.h>

#include "nvidia-dp-cec.h"

#define NVDPCEC_QUEUE_LEN 64    /* requests waiting for the helper's read() */

static_assert(offsetof(struct nvdpcec_adapter_add, status) == 96);
static_assert(offsetof(struct nvdpcec_adapter_add, id) == 252);
static_assert(offsetof(struct nvdpcec_request, msg) == 14);
static_assert(offsetof(struct nvdpcec_event, msg) == 13);
static_assert(sizeof_field(struct cec_adapter, name) == NVDPCEC_NAME_LEN);

enum nvdpcec_state {
	NVDPCEC_ATTACHED,       /* the open helper added it */
	NVDPCEC_ORPHANED,       /* the helper closed the device; unregistered after the grace */
	NVDPCEC_REMOVED,        /* unregistered; ops may still be called until adap_free */
};

/* What a re-attach must match (include/uapi/nvidia-dp-cec.h); u32 only, so memcmp is exact */
struct nvdpcec_facts {
	u32 caps, flags, drm_card_no, drm_connector_id, pci_domain, pci_bus, pci_devfn;
};

struct nvdpcec_adapter {
	struct list_head node;                  /* st.adapters while registered */
	u32 id;
	char key[NVDPCEC_KEY_LEN];
	struct nvdpcec_facts facts;
	struct cec_adapter *cec;                /* drvdata: this struct, freed by adap_free */
	struct nvdpcec_parent *parent;
	/* st.queue_lock; changed only with st.lock held as well */
	enum nvdpcec_state state;
	bool tx_pending;
	char status[NVDPCEC_STATUS_LEN];
	/* st.queue_lock: drivers/media/cec's last requests, replayed on re-attach */
	bool enabled, monitor_all;
	u16 log_addr_mask;
};

/* The auxiliary device under the GPU that parents one adapter's /dev/cecN */
struct nvdpcec_parent {
	struct auxiliary_device adev;
};

static struct {
	/* adapters, next_id, open, hello; held across calls into drivers/media/cec */
	struct mutex lock;
	struct list_head adapters;
	u32 next_id;
	bool open;
	bool hello;                             /* also READ_ONCE in read() and write() */

	/*
	 * The request queue and each adapter's fields marked above. The CEC ops
	 * run with the adapter's own lock held and take only this one, so they
	 * never wait for st.lock, which is held around cec_*() calls.
	 */
	spinlock_t queue_lock;
	struct nvdpcec_request queue[NVDPCEC_QUEUE_LEN];
	unsigned int head, count;
	wait_queue_head_t wait;

	struct workqueue_struct *wq;            /* own queue: system_wq is deprecated in 7.2+ */
	struct delayed_work orphan_work;
	atomic_t live;                          /* parents and adapter structs not yet freed */
} st;

static DEFINE_IDA(nvdpcec_ida);

/* ------------------------------------------------------- parent device */

static int nvdpcec_aux_probe(struct auxiliary_device *adev, const struct auxiliary_device_id *id)
{
	return 0;
}

static const struct auxiliary_device_id nvdpcec_aux_ids[] = {
	{ .name = KBUILD_MODNAME ".cec" },
	{}
};
MODULE_DEVICE_TABLE(auxiliary, nvdpcec_aux_ids);

static struct auxiliary_driver nvdpcec_aux_driver = {
	.name = "cec",
	.probe = nvdpcec_aux_probe,
	.id_table = nvdpcec_aux_ids,
};

static void nvdpcec_parent_release(struct device *dev)
{
	struct nvdpcec_parent *p = container_of(dev, struct nvdpcec_parent, adev.dev);

	ida_free(&nvdpcec_ida, p->adev.id);
	kfree(p);
	atomic_dec(&st.live);
}

/*
 * The parent is bound to nvdpcec_aux_driver, so cec_register_adapter() makes
 * this module the owner of /dev/cecN and an open /dev/cecN pins this module,
 * never nvidia.ko. auxiliary_device_init() + _add() rather than
 * auxiliary_device_create() (6.16+), so every kernel from 5.11 takes this
 * path; the release callback is ours, and module_exit waits for it.
 */
static struct nvdpcec_parent *nvdpcec_parent_add(struct pci_dev *pdev)
{
	struct nvdpcec_parent *p;
	int id, ret;

	p = kzalloc(sizeof(*p), GFP_KERNEL);
	if (!p)
		return ERR_PTR(-ENOMEM);
	id = ida_alloc(&nvdpcec_ida, GFP_KERNEL);
	if (id < 0) {
		kfree(p);
		return ERR_PTR(id);
	}
	atomic_inc(&st.live);
	p->adev.name = "cec";                   /* matched as KBUILD_MODNAME ".cec" */
	p->adev.id = id;
	p->adev.dev.parent = &pdev->dev;
	p->adev.dev.release = nvdpcec_parent_release;
	ret = auxiliary_device_init(&p->adev);
	if (ret) {                              /* not initialised: no put, free by hand */
		ida_free(&nvdpcec_ida, id);
		kfree(p);
		atomic_dec(&st.live);
		return ERR_PTR(ret);
	}
	ret = auxiliary_device_add(&p->adev);
	if (ret) {
		auxiliary_device_uninit(&p->adev);  /* last put: the release frees id and p */
		return ERR_PTR(ret);
	}
	if (!p->adev.dev.driver) {              /* probed synchronously in device_add() */
		auxiliary_device_delete(&p->adev);
		auxiliary_device_uninit(&p->adev);
		return ERR_PTR(-ENODEV);
	}
	return p;
}

/* After cec_unregister_adapter(); the release runs at the last put */
static void nvdpcec_parent_remove(struct nvdpcec_parent *p)
{
	auxiliary_device_delete(&p->adev);
	auxiliary_device_uninit(&p->adev);
}

/* --------------------------------------------------------------- queue */

/* With st.queue_lock held. Only an attached adapter has a helper to ask. */
static int queue_locked(struct nvdpcec_adapter *a, const struct nvdpcec_request *req)
{
	if (a->state != NVDPCEC_ATTACHED)
		return -ENODEV;
	if (st.count == NVDPCEC_QUEUE_LEN)
		return -EBUSY;
	st.queue[(st.head + st.count++) % NVDPCEC_QUEUE_LEN] = *req;
	wake_up_interruptible(&st.wait);
	return 0;
}

/* ------------------------------------------------------------- CEC ops */

static int nvdpcec_adap_enable(struct cec_adapter *adap, bool enable)
{
	struct nvdpcec_adapter *a = cec_get_drvdata(adap);
	struct nvdpcec_request req = { .type = NVDPCEC_REQ_ENABLE, .id = a->id, .value = enable };
	int ret;

	spin_lock(&st.queue_lock);
	a->enabled = enable;
	ret = queue_locked(a, &req);
	spin_unlock(&st.queue_lock);
	/* disabling always succeeds: without a helper the tunnel is left alone anyway */
	return enable ? ret : 0;
}

static int nvdpcec_adap_monitor_all_enable(struct cec_adapter *adap, bool enable)
{
	struct nvdpcec_adapter *a = cec_get_drvdata(adap);
	struct nvdpcec_request req = {
		.type = NVDPCEC_REQ_MONITOR_ALL, .id = a->id, .value = enable
	};
	int ret;

	spin_lock(&st.queue_lock);
	a->monitor_all = enable;
	ret = queue_locked(a, &req);
	spin_unlock(&st.queue_lock);
	return enable ? ret : 0;
}

static int nvdpcec_adap_log_addr(struct cec_adapter *adap, u8 addr)
{
	struct nvdpcec_adapter *a = cec_get_drvdata(adap);
	/* as drm_dp_cec_adap_log_addr(): the broadcast address is always set */
	u16 mask = BIT(CEC_LOG_ADDR_BROADCAST);
	struct nvdpcec_request req = { .type = NVDPCEC_REQ_LOG_ADDR_MASK, .id = a->id };
	bool valid = addr != CEC_LOG_ADDR_INVALID;
	int ret;

	if (valid)
		mask |= adap->log_addrs.log_addr_mask | BIT(addr);
	req.value = mask;
	spin_lock(&st.queue_lock);
	a->log_addr_mask = mask;
	ret = queue_locked(a, &req);
	spin_unlock(&st.queue_lock);
	return valid ? ret : 0;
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
	int ret;

	if (msg->len < 1 || msg->len > NVDPCEC_MAX_MSG)
		return -EINVAL;
	memcpy(req.msg, msg->msg, msg->len);
	spin_lock(&st.queue_lock);
	ret = queue_locked(a, &req);
	if (!ret)
		a->tx_pending = true;
	spin_unlock(&st.queue_lock);
	return ret;
}

/* /sys/kernel/debug/cec/cecN/status: the helper's text, then the key and orphan state */
static void nvdpcec_adap_status(struct cec_adapter *adap, struct seq_file *file)
{
	struct nvdpcec_adapter *a = cec_get_drvdata(adap);
	char status[NVDPCEC_STATUS_LEN];
	bool orphaned;

	spin_lock(&st.queue_lock);
	memcpy(status, a->status, sizeof(status));
	orphaned = a->state == NVDPCEC_ORPHANED;
	spin_unlock(&st.queue_lock);
	seq_printf(file, "%skey: %s\norphaned: %s\n", status, a->key, orphaned ? "yes" : "no");
}

/*
 * Frees the adapter struct together with the cec_adapter, not at unregister:
 * before 5.19 drivers/media/cec still calls ops after cec_unregister_adapter(),
 * e.g. adap_monitor_all_enable(false) when a monitoring /dev/cecN is closed.
 */
static void nvdpcec_adap_free(struct cec_adapter *adap)
{
	kfree(cec_get_drvdata(adap));
	atomic_dec(&st.live);
}

static const struct cec_adap_ops nvdpcec_ops = {
	.adap_enable = nvdpcec_adap_enable,
	.adap_monitor_all_enable = nvdpcec_adap_monitor_all_enable,
	.adap_log_addr = nvdpcec_adap_log_addr,
	.adap_transmit = nvdpcec_adap_transmit,
	.adap_status = nvdpcec_adap_status,
	.adap_free = nvdpcec_adap_free,
};

/* ------------------------------------------------------------ adapters */

/* With st.lock held: adapters the open helper added; orphans are unknown to it */
static struct nvdpcec_adapter *find_attached(u32 id)
{
	struct nvdpcec_adapter *a;

	list_for_each_entry(a, &st.adapters, node)
		if (a->id == id && a->state == NVDPCEC_ATTACHED)
			return a;
	return NULL;
}

/* With st.lock held. May free a, through nvdpcec_adap_free(). */
static void remove_adapter(struct nvdpcec_adapter *a, const char *reason)
{
	struct nvdpcec_parent *parent = a->parent;

	pr_info("%s: unregistered %s (id %u): %s\n", dev_name(&a->cec->devnode.dev), a->key,
		a->id, reason);
	list_del(&a->node);
	spin_lock(&st.queue_lock);
	a->state = NVDPCEC_REMOVED;
	spin_unlock(&st.queue_lock);
	cec_unregister_adapter(a->cec);
	nvdpcec_parent_remove(parent);
}

/* With st.lock held: the restarted helper takes over a; replay the framework's state */
static void reattach(struct nvdpcec_adapter *a, const char *status)
{
	struct nvdpcec_request req = { .id = a->id };

	spin_lock(&st.queue_lock);
	a->state = NVDPCEC_ATTACHED;
	strscpy(a->status, status, sizeof(a->status));
	/* in drivers/media/cec's order: enable before monitor-all and logical addresses */
	req.type = NVDPCEC_REQ_ENABLE;
	req.value = a->enabled;
	queue_locked(a, &req);
	req.type = NVDPCEC_REQ_MONITOR_ALL;
	req.value = a->monitor_all;
	queue_locked(a, &req);
	req.type = NVDPCEC_REQ_LOG_ADDR_MASK;
	req.value = a->log_addr_mask | BIT(CEC_LOG_ADDR_BROADCAST);
	queue_locked(a, &req);
	spin_unlock(&st.queue_lock);
	pr_info("%s: re-attached %s (id %u)\n", dev_name(&a->cec->devnode.dev), a->key, a->id);
}

/* With st.lock held */
static int register_adapter(struct nvdpcec_adapter_add *add, const struct nvdpcec_facts *f)
{
	/* capabilities as in drm_dp_cec_attach() */
	u32 caps = CEC_CAP_DEFAULTS | CEC_CAP_NEEDS_HPD;
	u8 num_las = f->caps & NVDPCEC_CAP_MULTIPLE_LA ? CEC_MAX_LOG_ADDRS : 1;
	const char *name = add->name[0] ? add->name : NVDPCEC_DEVICE_NAME;
	struct nvdpcec_parent *parent;
	struct nvdpcec_adapter *a;
	struct pci_dev *pdev;
	int ret;

	pdev = pci_get_domain_bus_and_slot(f->pci_domain, f->pci_bus, f->pci_devfn);
	if (!pdev)
		return -ENODEV;
	parent = nvdpcec_parent_add(pdev);
	pci_dev_put(pdev);                      /* the parent holds its own reference */
	if (IS_ERR(parent))
		return PTR_ERR(parent);

	a = kzalloc(sizeof(*a), GFP_KERNEL);
	if (!a) {
		ret = -ENOMEM;
		goto err_parent;
	}
	atomic_inc(&st.live);
	a->id = ++st.next_id;
	strscpy(a->key, add->key, sizeof(a->key));
	strscpy(a->status, add->status, sizeof(a->status));
	a->facts = *f;
	a->parent = parent;
	a->state = NVDPCEC_ATTACHED;

	if (f->caps & NVDPCEC_CAP_SNOOPING)
		caps |= CEC_CAP_MONITOR_ALL;
	if (f->flags & NVDPCEC_ADD_HAS_CONNECTOR)
		caps |= CEC_CAP_CONNECTOR_INFO;
	a->cec = cec_allocate_adapter(&nvdpcec_ops, a, name, caps, num_las);
	if (IS_ERR(a->cec)) {
		ret = PTR_ERR(a->cec);
		kfree(a);
		atomic_dec(&st.live);
		goto err_parent;
	}
	if (f->flags & NVDPCEC_ADD_HAS_CONNECTOR) {
		struct cec_connector_info conn = {
			.type = CEC_CONNECTOR_TYPE_DRM,
			.drm.card_no = f->drm_card_no,
			.drm.connector_id = f->drm_connector_id,
		};

		cec_s_conn_info(a->cec, &conn);
	}
	ret = cec_register_adapter(a->cec, &parent->adev.dev);
	if (ret) {
		cec_delete_adapter(a->cec);     /* frees a through nvdpcec_adap_free() */
		goto err_parent;
	}
	list_add_tail(&a->node, &st.adapters);
	add->id = a->id;
	pr_info("%s: registered %s (id %u)\n", dev_name(&a->cec->devnode.dev), a->key, a->id);
	return 0;

err_parent:
	nvdpcec_parent_remove(parent);
	return ret;
}

/* With st.lock held */
static int add_adapter(struct nvdpcec_adapter_add *add)
{
	bool reattach_only = add->flags & NVDPCEC_ADD_REATTACH_ONLY;
	const struct nvdpcec_facts f = {
		.caps = add->caps,
		.flags = add->flags & NVDPCEC_ADD_HAS_CONNECTOR,
		.drm_card_no = add->drm_card_no,
		.drm_connector_id = add->drm_connector_id,
		.pci_domain = add->pci_domain,
		.pci_bus = add->pci_bus,
		.pci_devfn = add->pci_devfn,
	};
	struct nvdpcec_adapter *a;

	add->key[sizeof(add->key) - 1] = '\0';
	add->name[sizeof(add->name) - 1] = '\0';
	add->status[sizeof(add->status) - 1] = '\0';
	if (!add->key[0] ||
	    add->flags & ~(NVDPCEC_ADD_HAS_CONNECTOR | NVDPCEC_ADD_REATTACH_ONLY))
		return -EINVAL;

	list_for_each_entry(a, &st.adapters, node) {
		if (strcmp(a->key, add->key))
			continue;
		if (a->state == NVDPCEC_ATTACHED)
			return reattach_only ? -ENOENT : -EEXIST;
		if (!memcmp(&a->facts, &f, sizeof(f))) {
			reattach(a, add->status);
			add->id = a->id;
			return 0;
		}
		if (reattach_only)
			return -ENOENT;
		/* fresh registration, no replay: drivers/media/cec configures it from scratch */
		remove_adapter(a, "re-added with other caps, flags, connector or PCI address");
		break;
	}
	return reattach_only ? -ENOENT : register_adapter(add, &f);
}

static void nvdpcec_orphan_work(struct work_struct *work)
{
	static const char why[] = "not re-added within " __stringify(NVDPCEC_ORPHAN_GRACE_MS) " ms";
	struct nvdpcec_adapter *a, *tmp;

	mutex_lock(&st.lock);
	list_for_each_entry_safe(a, tmp, &st.adapters, node)
		if (a->state == NVDPCEC_ORPHANED)
			remove_adapter(a, why);
	mutex_unlock(&st.lock);
}

/* ------------------------------------------------------ control device */

static int nvdpcec_open(struct inode *inode, struct file *file)
{
	int ret = 0;

	mutex_lock(&st.lock);
	if (st.open) {
		ret = -EBUSY;
	} else {
		st.open = true;
		WRITE_ONCE(st.hello, false);
	}
	mutex_unlock(&st.lock);
	if (ret)
		return ret;
	/* a stream: no file position, no llseek (no_llseek is gone in 6.12) */
	return stream_open(inode, file);
}

static int nvdpcec_release(struct inode *inode, struct file *file)
{
	struct nvdpcec_adapter *a;
	unsigned int n = 0;

	mutex_lock(&st.lock);
	list_for_each_entry(a, &st.adapters, node) {
		bool pending;

		spin_lock(&st.queue_lock);
		a->state = NVDPCEC_ORPHANED;
		pending = a->tx_pending;
		a->tx_pending = false;
		spin_unlock(&st.queue_lock);
		if (pending)
			cec_transmit_attempt_done(a->cec,
						  CEC_TX_STATUS_ERROR | CEC_TX_STATUS_MAX_RETRIES);
		n++;
	}
	spin_lock(&st.queue_lock);
	st.head = 0;
	st.count = 0;
	spin_unlock(&st.queue_lock);
	if (n)
		mod_delayed_work(st.wq, &st.orphan_work, msecs_to_jiffies(NVDPCEC_ORPHAN_GRACE_MS));
	st.open = false;
	mutex_unlock(&st.lock);
	pr_info("helper closed the control device; %u adapter(s) orphaned, unregistered in %u ms unless re-added\n",
		n, NVDPCEC_ORPHAN_GRACE_MS);
	return 0;
}

static long nvdpcec_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
	void __user *uarg = (void __user *)arg;
	union {
		struct nvdpcec_hello hello;
		struct nvdpcec_adapter_add add;
		struct nvdpcec_adapter_ref ref;
		struct nvdpcec_phys_addr pa;
	} u;
	struct nvdpcec_adapter *a;
	long ret = 0;

	switch (cmd) {
	case NVDPCEC_IOC_HELLO:
	case NVDPCEC_IOC_ADD_ADAPTER:
	case NVDPCEC_IOC_REMOVE_ADAPTER:
	case NVDPCEC_IOC_SET_PHYS_ADDR:
		break;
	default:
		return -ENOTTY;
	}
	if (copy_from_user(&u, uarg, _IOC_SIZE(cmd)))
		return -EFAULT;

	mutex_lock(&st.lock);
	if (cmd != NVDPCEC_IOC_HELLO && !st.hello) {
		ret = -EPROTO;
		goto out;
	}
	switch (cmd) {
	case NVDPCEC_IOC_HELLO:
		/* interface 0.x: exact match only */
		if (u.hello.version != NVDPCEC_UAPI_VERSION) {
			pr_warn("helper speaks interface %u.%u, module speaks %u.%u\n",
				u.hello.version >> 16, u.hello.version & 0xffff,
				NVDPCEC_UAPI_VERSION_MAJOR, NVDPCEC_UAPI_VERSION_MINOR);
			ret = -EPROTONOSUPPORT;
			break;
		}
		WRITE_ONCE(st.hello, true);
		pr_info("helper attached (interface %u.%u)\n", NVDPCEC_UAPI_VERSION_MAJOR,
			NVDPCEC_UAPI_VERSION_MINOR);
		break;
	case NVDPCEC_IOC_ADD_ADAPTER:
		ret = add_adapter(&u.add);
		break;
	case NVDPCEC_IOC_REMOVE_ADAPTER:
		a = find_attached(u.ref.id);
		if (a)
			remove_adapter(a, "removed by the helper");
		else
			ret = -ENOENT;
		break;
	case NVDPCEC_IOC_SET_PHYS_ADDR:
		a = find_attached(u.pa.id);
		if (a)
			cec_s_phys_addr(a->cec, u.pa.phys_addr, false);
		else
			ret = -ENOENT;
		break;
	}
out:
	mutex_unlock(&st.lock);
	if (!ret && cmd == NVDPCEC_IOC_ADD_ADAPTER &&
	    put_user(u.add.id, &((struct nvdpcec_adapter_add __user *)uarg)->id))
		ret = -EFAULT;
	return ret;
}

static ssize_t nvdpcec_read(struct file *file, char __user *buf, size_t count, loff_t *ppos)
{
	struct nvdpcec_request batch[8];
	size_t n = 0, max = min(count / sizeof(batch[0]), ARRAY_SIZE(batch));
	int ret;

	if (!READ_ONCE(st.hello))
		return -EPROTO;
	if (!max)
		return -EINVAL;
	for (;;) {
		spin_lock(&st.queue_lock);
		while (n < max && st.count) {
			batch[n++] = st.queue[st.head];
			st.head = (st.head + 1) % NVDPCEC_QUEUE_LEN;
			st.count--;
		}
		spin_unlock(&st.queue_lock);
		if (n)
			break;
		if (file->f_flags & O_NONBLOCK)
			return -EAGAIN;
		ret = wait_event_interruptible(st.wait, READ_ONCE(st.count));
		if (ret)
			return ret;
	}
	if (copy_to_user(buf, batch, n * sizeof(batch[0])))
		return -EFAULT;
	return n * sizeof(batch[0]);
}

/* With st.lock held */
static void deliver_event(const struct nvdpcec_event *ev)
{
	struct nvdpcec_adapter *a = find_attached(ev->id);
	bool pending;
	u8 status;

	if (!a)
		return;                         /* removed meanwhile */
	if (ev->type == NVDPCEC_EVT_RX) {
		struct cec_msg msg = { .len = ev->len };

		if (ev->len < 1 || ev->len > NVDPCEC_MAX_MSG)
			return;
		memcpy(msg.msg, ev->msg, ev->len);
		cec_received_msg(a->cec, &msg);
		return;
	}
	if (ev->type != NVDPCEC_EVT_TX_DONE)
		return;
	spin_lock(&st.queue_lock);
	pending = a->tx_pending;
	a->tx_pending = false;
	spin_unlock(&st.queue_lock);
	if (!pending)
		return;
	/* the statuses drm_dp_cec_handle_irq() reports */
	if (ev->status == NVDPCEC_TX_OK)
		status = CEC_TX_STATUS_OK;
	else if (ev->status == NVDPCEC_TX_NACK)
		status = CEC_TX_STATUS_NACK | CEC_TX_STATUS_MAX_RETRIES;
	else
		status = CEC_TX_STATUS_ERROR | CEC_TX_STATUS_MAX_RETRIES;
	cec_transmit_attempt_done(a->cec, status);
}

static ssize_t nvdpcec_write(struct file *file, const char __user *buf, size_t count,
			     loff_t *ppos)
{
	struct nvdpcec_event ev;
	size_t done;

	if (count % sizeof(ev))
		return -EINVAL;
	if (!READ_ONCE(st.hello))
		return -EPROTO;
	for (done = 0; done < count; done += sizeof(ev)) {
		if (copy_from_user(&ev, buf + done, sizeof(ev)))
			return done ? done : -EFAULT;
		mutex_lock(&st.lock);
		deliver_event(&ev);
		mutex_unlock(&st.lock);
	}
	return count;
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

/* ---------------------------------------------------------- init, exit */

static int __init nvdpcec_init(void)
{
	int ret;

	mutex_init(&st.lock);
	INIT_LIST_HEAD(&st.adapters);
	spin_lock_init(&st.queue_lock);
	init_waitqueue_head(&st.wait);
	INIT_DELAYED_WORK(&st.orphan_work, nvdpcec_orphan_work);
	st.wq = alloc_ordered_workqueue("nvidia-dp-cec", 0);
	if (!st.wq)
		return -ENOMEM;
	ret = auxiliary_driver_register(&nvdpcec_aux_driver);
	if (ret)
		goto err_wq;
	ret = misc_register(&nvdpcec_misc);
	if (ret)
		goto err_aux;
	return 0;

err_aux:
	auxiliary_driver_unregister(&nvdpcec_aux_driver);
err_wq:
	destroy_workqueue(st.wq);
	return ret;
}

static void __exit nvdpcec_exit(void)
{
	struct nvdpcec_adapter *a, *tmp;

	/* the open control device pins this module, so no helper is attached */
	misc_deregister(&nvdpcec_misc);
	cancel_delayed_work_sync(&st.orphan_work);
	destroy_workqueue(st.wq);
	mutex_lock(&st.lock);
	list_for_each_entry_safe(a, tmp, &st.adapters, node)
		remove_adapter(a, "module unload");
	mutex_unlock(&st.lock);
	/*
	 * nvdpcec_parent_release() and nvdpcec_adap_free() are module text. They
	 * normally ran above; CONFIG_DEBUG_KOBJECT_RELEASE delays them by seconds.
	 * Each one's atomic_dec() is its last access to this module's data.
	 */
	while (atomic_read(&st.live))
		msleep(20);
	auxiliary_driver_unregister(&nvdpcec_aux_driver);
	ida_destroy(&nvdpcec_ida);
}

module_init(nvdpcec_init);
module_exit(nvdpcec_exit);

MODULE_DESCRIPTION("HDMI-CEC over DisplayPort CEC tunneling for NVIDIA GPUs (helper-backed)");
MODULE_LICENSE("Dual MIT/GPL");
