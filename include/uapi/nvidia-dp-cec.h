/* SPDX-License-Identifier: (GPL-2.0 WITH Linux-syscall-note) OR MIT */
/*
 * Interface between nvidia-dp-cec.ko and the helper (tracker decision D10).
 *
 * The module creates /dev/nvidia-dp-cec (root only, one opener at a time).
 * The helper:
 *   1. NVDPCEC_IOC_HELLO with NVDPCEC_UAPI_VERSION; anything else first fails
 *      with EPROTO, a version mismatch with EPROTONOSUPPORT.
 *   2. NVDPCEC_IOC_ADD_ADAPTER per tunneling adapter, then
 *      NVDPCEC_IOC_SET_PHYS_ADDR whenever the sink's EDID changes.
 *   3. read() returns whole struct nvdpcec_request records (CEC framework ->
 *      helper); poll() signals POLLIN when one is queued.
 *   4. write() takes whole struct nvdpcec_event records (helper -> framework).
 * When the helper closes the device, adapters it does not re-add within
 * NVDPCEC_ORPHAN_GRACE_MS are unregistered (D13). Re-adding with the same key
 * reattaches to the existing /dev/cecN.
 */
#ifndef _UAPI_NVIDIA_DP_CEC_H
#define _UAPI_NVIDIA_DP_CEC_H

#include <linux/ioctl.h>
#include <linux/types.h>

#define NVDPCEC_UAPI_VERSION 1
#define NVDPCEC_DEVICE_NAME "nvidia-dp-cec"
#define NVDPCEC_ORPHAN_GRACE_MS 5000
#define NVDPCEC_MAX_MSG 16          /* CEC message length limit */
#define NVDPCEC_PHYS_ADDR_INVALID 0xffff

struct nvdpcec_hello {
	__u32 version;
};

/* nvdpcec_adapter_add.caps: what DP_CEC_TUNNELING_CAPABILITY reports */
#define NVDPCEC_CAP_SNOOPING    (1u << 0)   /* allows CEC_CAP_MONITOR_ALL */
#define NVDPCEC_CAP_MULTIPLE_LA (1u << 1)   /* allows CEC_MAX_LOG_ADDRS */

/* nvdpcec_adapter_add.flags */
#define NVDPCEC_ADD_HAS_CONNECTOR (1u << 0) /* drm_card_no/drm_connector_id valid */
#define NVDPCEC_ADD_HAS_PCI       (1u << 1) /* pci_* identify the GPU (sysfs parent) */

struct nvdpcec_adapter_add {
	char key[64];             /* stable identity, e.g. "0000:01:00.0/dp-0x00000200" */
	char name[32];            /* CEC adapter name shown by cec-ctl */
	__u32 caps;
	__u32 flags;
	__u32 drm_card_no;
	__u32 drm_connector_id;
	__u32 pci_domain;
	__u32 pci_bus;
	__u32 pci_devfn;
	__u32 id;                 /* out: handle used in all other records */
};

struct nvdpcec_adapter_ref {
	__u32 id;
};

struct nvdpcec_phys_addr {
	__u32 id;
	__u16 phys_addr;          /* NVDPCEC_PHYS_ADDR_INVALID while unplugged */
	__u16 reserved;
};

#define NVDPCEC_IOC_MAGIC 'N'
#define NVDPCEC_IOC_HELLO          _IOW(NVDPCEC_IOC_MAGIC, 0x01, struct nvdpcec_hello)
#define NVDPCEC_IOC_ADD_ADAPTER    _IOWR(NVDPCEC_IOC_MAGIC, 0x02, struct nvdpcec_adapter_add)
#define NVDPCEC_IOC_REMOVE_ADAPTER _IOW(NVDPCEC_IOC_MAGIC, 0x03, struct nvdpcec_adapter_ref)
#define NVDPCEC_IOC_SET_PHYS_ADDR  _IOW(NVDPCEC_IOC_MAGIC, 0x04, struct nvdpcec_phys_addr)

/* read(): framework -> helper */
enum nvdpcec_request_type {
	NVDPCEC_REQ_ENABLE = 1,       /* value: 1 enable tunneling, 0 disable */
	NVDPCEC_REQ_MONITOR_ALL = 2,  /* value: 1 snoop all traffic, 0 own addresses only */
	NVDPCEC_REQ_LOG_ADDR_MASK = 3,/* value: 16-bit mask, broadcast bit included */
	NVDPCEC_REQ_TRANSMIT = 4,     /* attempts, len, msg; answer with NVDPCEC_EVT_TX_DONE */
};

struct nvdpcec_request {
	__u32 type;
	__u32 id;
	__u32 value;
	__u8 attempts;
	__u8 len;
	__u8 msg[NVDPCEC_MAX_MSG];
	__u8 reserved[2];
};

/* write(): helper -> framework */
enum nvdpcec_event_type {
	NVDPCEC_EVT_RX = 1,           /* len, msg: a received message */
	NVDPCEC_EVT_TX_DONE = 2,      /* status: result of the pending transmit */
};

enum nvdpcec_tx_status {
	NVDPCEC_TX_OK = 0,
	NVDPCEC_TX_ERROR = 1,         /* line error or adapter failure, retries exhausted */
	NVDPCEC_TX_NACK = 2,          /* not acknowledged, retries exhausted */
};

struct nvdpcec_event {
	__u32 type;
	__u32 id;
	__u32 status;
	__u8 len;
	__u8 msg[NVDPCEC_MAX_MSG];
	__u8 reserved[3];
};

#endif /* _UAPI_NVIDIA_DP_CEC_H */
