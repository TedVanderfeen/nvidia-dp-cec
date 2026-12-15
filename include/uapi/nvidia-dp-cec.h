/* SPDX-License-Identifier: (GPL-2.0 WITH Linux-syscall-note) OR MIT */
/*
 * Interface between nvidia-dp-cec.ko and nvidia-dp-cec-helper, alpha 0.3.
 * Mirrored in shared/uapi.rs; any change bumps the version.
 *
 * NVDPCEC_UAPI_VERSION is (major << 16) | minor. While major is 0 the
 * interface is pre-release and HELLO requires an exact match. From 1.0 on, the
 * same major is compatible and a higher minor only adds things.
 *
 * The module creates /dev/nvidia-dp-cec (root only, one opener at a time) and
 * registers the CEC adapters the helper asks for; the helper does all RM
 * access, display discovery and registration policy. The helper:
 *   1. NVDPCEC_IOC_HELLO with NVDPCEC_UAPI_VERSION. Any other call first fails
 *      with EPROTO, another version (0.x: anything but an exact match) with
 *      EPROTONOSUPPORT.
 *   2. NVDPCEC_IOC_ADD_ADAPTER per adapter, NVDPCEC_IOC_SET_PHYS_ADDR whenever
 *      the sink's EDID changes, NVDPCEC_IOC_REMOVE_ADAPTER when it gives the
 *      adapter up.
 *   3. read() returns whole struct nvdpcec_request records (CEC framework ->
 *      helper); poll() signals EPOLLIN while one is queued.
 *   4. write() takes whole struct nvdpcec_event records (helper -> CEC
 *      framework). A record for an id the module doesn't know is skipped.
 *
 * When the helper closes the device, its adapters are orphaned and
 * unregistered NVDPCEC_ORPHAN_GRACE_MS later. ADD_ADAPTER with an orphaned
 * adapter's key and equal caps, flags, drm_card_no, drm_connector_id and PCI
 * address re-attaches it: same id, same /dev/cecN, followed by the CEC
 * framework's last ENABLE, MONITOR_ALL and LOG_ADDR_MASK requests. If any of
 * those differ, the old adapter is unregistered and a new one registered.
 * ADD_ADAPTER with the key of an attached adapter fails with EEXIST. With
 * NVDPCEC_ADD_REATTACH_ONLY, only the re-attach happens; every other case
 * fails with ENOENT and changes nothing.
 *
 * Retired ioctl numbers: 0x02-0x04 (interface 0.1), 0x05-0x06 (interface 0.2).
 */
#ifndef _UAPI_NVIDIA_DP_CEC_H
#define _UAPI_NVIDIA_DP_CEC_H

#include <linux/ioctl.h>
#include <linux/types.h>

#define NVDPCEC_UAPI_VERSION_MAJOR 0
#define NVDPCEC_UAPI_VERSION_MINOR 3
#define NVDPCEC_UAPI_VERSION ((NVDPCEC_UAPI_VERSION_MAJOR << 16) | NVDPCEC_UAPI_VERSION_MINOR)
#define NVDPCEC_DEVICE_NAME "nvidia-dp-cec"
#define NVDPCEC_ORPHAN_GRACE_MS 10000   /* > the helper unit's RestartSec=5 plus start-up */
#define NVDPCEC_MAX_MSG 16              /* CEC message length limit */
#define NVDPCEC_PHYS_ADDR_INVALID 0xffff
#define NVDPCEC_KEY_LEN 64
#define NVDPCEC_NAME_LEN 32             /* the CEC framework's adapter name length */
#define NVDPCEC_STATUS_LEN 128

struct nvdpcec_hello {                  /* 4 bytes */
	__u32 version;                      /* 0: NVDPCEC_UAPI_VERSION */
};

/* nvdpcec_adapter_add.caps: what DP_CEC_TUNNELING_CAPABILITY (DPCD 0x3000) reports */
#define NVDPCEC_CAP_SNOOPING    (1u << 0)   /* gives CEC_CAP_MONITOR_ALL */
#define NVDPCEC_CAP_MULTIPLE_LA (1u << 1)   /* gives CEC_MAX_LOG_ADDRS logical addresses, else 1 */

/* nvdpcec_adapter_add.flags; any other bit is EINVAL */
#define NVDPCEC_ADD_HAS_CONNECTOR (1u << 0) /* drm_card_no, drm_connector_id valid */
/*
 * Re-attach an orphan with exactly these facts (HAS_CONNECTOR included, this
 * bit excluded), or fail with ENOENT; never registers or removes. For a
 * restarted helper that can't find a display's DRM connector yet.
 */
#define NVDPCEC_ADD_REATTACH_ONLY (1u << 1)

/*
 * Text fields are NUL-terminated within their arrays:
 *   key     non-empty, "DDDD:BB:SS.F/dp-0xXXXXXXXX" (PCI address, RM display id);
 *   name    the adapter name cec-ctl shows; "" gives NVDPCEC_DEVICE_NAME;
 *   status  printed verbatim in /sys/kernel/debug/cec/cecN/status; replaced on
 *           re-attach.
 * id (out) is used in every other record and never reused while the module is
 * loaded. EINVAL for an empty key or an unknown flags bit, ENODEV if no PCI
 * device has the address or the adapter's parent device can't bind, EEXIST for
 * the key of an attached adapter, ENOENT with NVDPCEC_ADD_REATTACH_ONLY and no
 * matching orphan, otherwise the CEC framework's errors.
 */
struct nvdpcec_adapter_add {            /* 256 bytes */
	char key[NVDPCEC_KEY_LEN];          /*   0 */
	char name[NVDPCEC_NAME_LEN];        /*  64 */
	char status[NVDPCEC_STATUS_LEN];    /*  96 */
	__u32 caps;                         /* 224: NVDPCEC_CAP_* */
	__u32 flags;                        /* 228: NVDPCEC_ADD_* */
	__u32 drm_card_no;                  /* 232: /dev/dri/cardN */
	__u32 drm_connector_id;             /* 236: DRM connector object id */
	__u32 pci_domain;                   /* 240: the GPU; parent of the adapter's device */
	__u32 pci_bus;                      /* 244 */
	__u32 pci_devfn;                    /* 248: PCI_DEVFN(slot, function) */
	__u32 id;                           /* 252: out */
};

struct nvdpcec_adapter_ref {            /* 4 bytes; ENOENT for an unknown id */
	__u32 id;                           /* 0 */
};

struct nvdpcec_phys_addr {              /* 8 bytes; ENOENT for an unknown id */
	__u32 id;                           /* 0 */
	__u16 phys_addr;                    /* 4: NVDPCEC_PHYS_ADDR_INVALID while unplugged */
	__u16 reserved;                     /* 6: 0 */
};

#define NVDPCEC_IOC_MAGIC 'N'
/* 0x40044E01 */
#define NVDPCEC_IOC_HELLO          _IOW(NVDPCEC_IOC_MAGIC, 0x01, struct nvdpcec_hello)
/* 0xC1004E07 */
#define NVDPCEC_IOC_ADD_ADAPTER    _IOWR(NVDPCEC_IOC_MAGIC, 0x07, struct nvdpcec_adapter_add)
/* 0x40044E08 */
#define NVDPCEC_IOC_REMOVE_ADAPTER _IOW(NVDPCEC_IOC_MAGIC, 0x08, struct nvdpcec_adapter_ref)
/* 0x40084E09 */
#define NVDPCEC_IOC_SET_PHYS_ADDR  _IOW(NVDPCEC_IOC_MAGIC, 0x09, struct nvdpcec_phys_addr)

/*
 * read(): CEC framework -> helper. A TRANSMIT is answered with exactly one
 * NVDPCEC_EVT_TX_DONE.
 */
enum nvdpcec_request_type {
	NVDPCEC_REQ_ENABLE = 1,         /* value: 1 enable tunneling, 0 disable */
	NVDPCEC_REQ_MONITOR_ALL = 2,    /* value: 1 snoop all traffic, 0 own addresses only */
	NVDPCEC_REQ_LOG_ADDR_MASK = 3,  /* value: 16-bit mask, broadcast bit always set */
	NVDPCEC_REQ_TRANSMIT = 4,       /* attempts, len (1-16), msg */
};

struct nvdpcec_request {                /* 32 bytes */
	__u32 type;                         /*  0: NVDPCEC_REQ_* */
	__u32 id;                           /*  4 */
	__u32 value;                        /*  8 */
	__u8 attempts;                      /* 12 */
	__u8 len;                           /* 13 */
	__u8 msg[NVDPCEC_MAX_MSG];          /* 14 */
	__u8 reserved[2];                   /* 30 */
};

/*
 * write(): helper -> CEC framework. A TX_DONE with no transmit pending is
 * ignored.
 */
enum nvdpcec_event_type {
	NVDPCEC_EVT_RX = 1,             /* len (1-16), msg: a received message */
	NVDPCEC_EVT_TX_DONE = 2,        /* status: result of the pending transmit */
};

/* nvdpcec_event.status; any value other than OK and NACK counts as ERROR */
enum nvdpcec_tx_status {
	NVDPCEC_TX_OK = 0,
	NVDPCEC_TX_ERROR = 1,           /* line error or adapter failure, retries exhausted */
	NVDPCEC_TX_NACK = 2,            /* not acknowledged, retries exhausted */
};

struct nvdpcec_event {                  /* 32 bytes */
	__u32 type;                         /*  0: NVDPCEC_EVT_* */
	__u32 id;                           /*  4 */
	__u32 status;                       /*  8: NVDPCEC_TX_* */
	__u8 len;                           /* 12 */
	__u8 msg[NVDPCEC_MAX_MSG];          /* 13 */
	__u8 reserved[3];                   /* 29 */
};

_Static_assert(sizeof(struct nvdpcec_hello) == 4, "nvdpcec_hello");
_Static_assert(sizeof(struct nvdpcec_adapter_add) == 256, "nvdpcec_adapter_add");
_Static_assert(sizeof(struct nvdpcec_adapter_ref) == 4, "nvdpcec_adapter_ref");
_Static_assert(sizeof(struct nvdpcec_phys_addr) == 8, "nvdpcec_phys_addr");
_Static_assert(sizeof(struct nvdpcec_request) == 32, "nvdpcec_request");
_Static_assert(sizeof(struct nvdpcec_event) == 32, "nvdpcec_event");

#endif /* _UAPI_NVIDIA_DP_CEC_H */
