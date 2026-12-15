/* SPDX-License-Identifier: (GPL-2.0 WITH Linux-syscall-note) OR MIT */
/*
 * Interface between nvidia-dp-cec.ko and the helper (tracker decisions D10,
 * D24), version 2. Mirrored in shared/uapi.rs; any change bumps the version.
 *
 * The module creates /dev/nvidia-dp-cec (root only, one opener at a time) when
 * it runs with gpu_access=userspace. The helper does the RM access (scan, AUX
 * I/O); the module does everything else, including the CEC adapters'
 * registration. The helper:
 *   1. NVDPCEC_IOC_HELLO with NVDPCEC_UAPI_VERSION; anything else first fails
 *      with EPROTO, a version mismatch with EPROTONOSUPPORT.
 *   2. Per scan: NVDPCEC_IOC_DISPLAY for every CEC-capable DisplayPort display
 *      it found (the module answers with the adapter id, 0 while it waits),
 *      then NVDPCEC_IOC_SCAN_DONE (the module may ask for the next scan).
 *      Displays not reported since the previous SCAN_DONE are missing; the
 *      module unregisters their adapters after a delay.
 *   3. read() returns whole struct nvdpcec_request records (module ->
 *      helper); poll() signals POLLIN when one is queued.
 *   4. write() takes whole struct nvdpcec_event records (helper -> module).
 * An adapter id is never reused while a request for it can be queued: every
 * registration gets a fresh one, and NVDPCEC_REQ_RELEASE ends it. When the
 * helper closes the device, its adapters are orphaned and unregistered after
 * NVDPCEC_ORPHAN_GRACE_MS (D13), unless a restarted helper reports the same
 * display (pci_*, display_id) again: it gets the same id back, followed by the
 * last ENABLE, MONITOR_ALL and LOG_ADDR_MASK requests.
 *
 * Retired version 1 ioctl numbers (0x02-0x04) are not reused.
 */
#ifndef _UAPI_NVIDIA_DP_CEC_H
#define _UAPI_NVIDIA_DP_CEC_H

#include <linux/ioctl.h>
#include <linux/types.h>

#define NVDPCEC_UAPI_VERSION 2
#define NVDPCEC_DEVICE_NAME "nvidia-dp-cec"
#define NVDPCEC_ORPHAN_GRACE_MS 5000
#define NVDPCEC_MAX_MSG 16          /* CEC message length limit */
#define NVDPCEC_EDID_MAX 2048       /* NV0073_CTRL_SPECIFIC_GET_EDID_MAX_EDID_BYTES */

struct nvdpcec_hello {                 /* 4 bytes */
	__u32 version;                     /* NVDPCEC_UAPI_VERSION; else -EPROTONOSUPPORT */
};

/*
 * A CEC-capable DisplayPort display the helper's scan found. Sent for every
 * such display in every scan, then NVDPCEC_IOC_SCAN_DONE. The module matches
 * (pci_*, display_id) to its displays, looks up the DRM connector by EDID,
 * derives name and physical address, and registers /dev/cecN when it can.
 * -EINVAL unless display_id has exactly one bit set, cec_cap has
 * DP_CEC_TUNNELING_CAPABLE, edid_len <= NVDPCEC_EDID_MAX and reserved0 is 0;
 * -EFAULT if the EDID can't be read.
 */
struct nvdpcec_display {               /* 48 bytes, align 8, no implicit padding */
	__u32 pci_domain;                  /*  0 */
	__u32 pci_bus;                     /*  4 */
	__u32 pci_devfn;                   /*  8: PCI_DEVFN(slot, 0), from GET_PCI_INFO */
	__u32 display_id;                  /* 12: RM display id, exactly one bit set */
	__u8  cec_cap;                     /* 16: DPCD 0x3000; DP_CEC_TUNNELING_CAPABLE must be set */
	__u8  dpcd_rev;                    /* 17: DPCD 0x0000 */
	__u8  hdmi_branch;                 /* 18: 1 if a DP->HDMI branch device, else 0 */
	__u8  reserved0;                   /* 19: 0 */
	__u8  ident[12];                   /* 20: branch or sink OUI[3], ID[6], HW rev, SW rev[2] */
	__u64 edid_ptr;                    /* 32: user pointer to edid_len bytes (RM's cached EDID) */
	__u32 edid_len;                    /* 40: 0..NVDPCEC_EDID_MAX; 0: RM has none cached */
	__u32 id;                          /* 44: out: adapter id, 0 while the module waits */
};

/* End of a scan. -EINVAL unless reserved is 0. */
struct nvdpcec_scan_done {             /* 8 bytes */
	__u32 rescan_ms;                   /* out: 0 = no request; else scan again within this many ms
	                                      (F33), relative: module and helper clocks differ */
	__u32 reserved;                    /* 0 */
};

#define NVDPCEC_IOC_MAGIC 'N'
#define NVDPCEC_IOC_HELLO     _IOW(NVDPCEC_IOC_MAGIC, 0x01, struct nvdpcec_hello)      /* 0x40044E01 */
#define NVDPCEC_IOC_DISPLAY   _IOWR(NVDPCEC_IOC_MAGIC, 0x05, struct nvdpcec_display)   /* 0xC0304E05 */
#define NVDPCEC_IOC_SCAN_DONE _IOWR(NVDPCEC_IOC_MAGIC, 0x06, struct nvdpcec_scan_done) /* 0xC0084E06 */

/* read(): module -> helper, whole records */
enum nvdpcec_request_type {
	NVDPCEC_REQ_ENABLE = 1,        /* value: 1 enable tunneling, 0 disable */
	NVDPCEC_REQ_MONITOR_ALL = 2,   /* value: 1 snoop all traffic, 0 own addresses only */
	NVDPCEC_REQ_LOG_ADDR_MASK = 3, /* value: 16-bit mask, broadcast bit included */
	NVDPCEC_REQ_TRANSMIT = 4,      /* attempts, len, msg; answer with NVDPCEC_EVT_TX_DONE */
	NVDPCEC_REQ_RELEASE = 5,       /* the adapter is gone; value 1: its display is still
	                                  there, leave the hardware idle; the id is invalid after it */
};

struct nvdpcec_request {               /* 32 bytes */
	__u32 type;
	__u32 id;
	__u32 value;
	__u8 attempts;
	__u8 len;
	__u8 msg[NVDPCEC_MAX_MSG];
	__u8 reserved[2];
};

/* write(): helper -> module, whole records */
enum nvdpcec_event_type {
	NVDPCEC_EVT_RX = 1,            /* len, msg: a received message */
	NVDPCEC_EVT_TX_DONE = 2,       /* status: result of the pending transmit */
};

enum nvdpcec_tx_status {
	NVDPCEC_TX_OK = 0,
	NVDPCEC_TX_ERROR = 1,          /* line error or adapter failure, retries exhausted */
	NVDPCEC_TX_NACK = 2,           /* not acknowledged, retries exhausted */
};

struct nvdpcec_event {                 /* 32 bytes */
	__u32 type;
	__u32 id;
	__u32 status;
	__u8 len;
	__u8 msg[NVDPCEC_MAX_MSG];
	__u8 reserved[3];
};

#ifndef __KERNEL__
_Static_assert(sizeof(struct nvdpcec_hello) == 4, "nvdpcec_hello");
_Static_assert(sizeof(struct nvdpcec_display) == 48, "nvdpcec_display");
_Static_assert(_Alignof(struct nvdpcec_display) == 8, "nvdpcec_display align");
_Static_assert(sizeof(struct nvdpcec_scan_done) == 8, "nvdpcec_scan_done");
_Static_assert(sizeof(struct nvdpcec_request) == 32, "nvdpcec_request");
_Static_assert(sizeof(struct nvdpcec_event) == 32, "nvdpcec_event");
#endif

#endif /* _UAPI_NVIDIA_DP_CEC_H */
