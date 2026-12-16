// SPDX-License-Identifier: GPL-2.0 OR MIT

//! `#[repr(C)]` mirror of `include/uapi/nvidia-dp-cec.h`, interface alpha 0.3 (design
//! `docs/reports/userspace-only-option.md` §4.1–§4.2): the control device `/dev/nvidia-dp-cec`
//! between the C module and the daemon. The daemon registers each CEC adapter
//! (`NVDPCEC_IOC_ADD_ADAPTER`), sets its physical address and removes it; `read()` returns the CEC
//! framework's requests, `write()` takes received messages and transmit results.
//!
//! Keep it identical to the header. The assertions at the end pin every record's size and field
//! offsets; `tests/host/test_uapi.rs` compares them, the constants and the ioctl numbers with what
//! the C compiler makes of the header (`tests/host/uapi_offsets.c`). `NVDPCEC_QUEUE_LEN` is the
//! module's own and has no mirror.

use core::mem::{align_of, offset_of, size_of};

/// 0 while the interface is pre-release (alpha): any minor change may break it.
pub(crate) const NVDPCEC_UAPI_VERSION_MAJOR: u32 = 0;
pub(crate) const NVDPCEC_UAPI_VERSION_MINOR: u32 = 3;
/// `HELLO`'s value: `(major << 16) | minor`, 3 for 0.3.
pub(crate) const NVDPCEC_UAPI_VERSION: u32 = (NVDPCEC_UAPI_VERSION_MAJOR << 16) | NVDPCEC_UAPI_VERSION_MINOR;
/// Misc device name (no NUL).
pub(crate) const NVDPCEC_DEVICE_NAME: &str = "nvidia-dp-cec";
/// How long the module keeps a closed daemon's adapters for a restarted one: longer than the
/// unit's `RestartSec=5` plus the daemon's start-up.
pub(crate) const NVDPCEC_ORPHAN_GRACE_MS: u32 = 10_000;
/// CEC message length limit.
pub(crate) const NVDPCEC_MAX_MSG: usize = 16;
/// No physical address (`CEC_PHYS_ADDR_INVALID`).
pub(crate) const NVDPCEC_PHYS_ADDR_INVALID: u16 = 0xffff;
/// `key` size, NUL included.
pub(crate) const NVDPCEC_KEY_LEN: usize = 64;
/// `name` size, NUL included (`struct cec_adapter` `name`).
pub(crate) const NVDPCEC_NAME_LEN: usize = 32;
/// `status` size, NUL included.
pub(crate) const NVDPCEC_STATUS_LEN: usize = 128;

/// `caps`: DPCD snooping capable; the module sets `CEC_CAP_MONITOR_ALL`.
pub(crate) const NVDPCEC_CAP_SNOOPING: u32 = 1 << 0;
/// `caps`: DPCD multiple-LA capable; the module allows `CEC_MAX_LOG_ADDRS`, otherwise 1.
pub(crate) const NVDPCEC_CAP_MULTIPLE_LA: u32 = 1 << 1;
/// `flags`: `drm_card_no` and `drm_connector_id` are valid (`CEC_CAP_CONNECTOR_INFO`).
pub(crate) const NVDPCEC_ADD_HAS_CONNECTOR: u32 = 1 << 0;
/// `flags`: only re-attach an orphaned adapter with this key and exactly these facts; else
/// `-ENOENT`, and the module registers and removes nothing.
pub(crate) const NVDPCEC_ADD_REATTACH_ONLY: u32 = 1 << 1;

/// `struct nvdpcec_hello`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NvdpcecHello {
    /// [`NVDPCEC_UAPI_VERSION`]; else `-EPROTONOSUPPORT`.
    pub(crate) version: u32,
}

/// `struct nvdpcec_adapter_add`: register one CEC adapter. The three text fields are
/// NUL-terminated within their arrays.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NvdpcecAdapterAdd {
    /// Non-empty: `"DDDD:BB:SS.F/dp-0xXXXXXXXX"` (PCI address, RM display id). A closed daemon's
    /// adapter with this key is re-attached when `caps`, `flags` (apart from
    /// `NVDPCEC_ADD_REATTACH_ONLY`), the connector and the PCI address are equal.
    pub(crate) key: [u8; NVDPCEC_KEY_LEN],
    /// Adapter name; empty: `"nvidia-dp-cec"`.
    pub(crate) name: [u8; NVDPCEC_NAME_LEN],
    /// Printed verbatim by the adapter's debugfs status.
    pub(crate) status: [u8; NVDPCEC_STATUS_LEN],
    /// `NVDPCEC_CAP_*`.
    pub(crate) caps: u32,
    /// `NVDPCEC_ADD_*`; any other bit is `-EINVAL`.
    pub(crate) flags: u32,
    pub(crate) drm_card_no: u32,
    pub(crate) drm_connector_id: u32,
    pub(crate) pci_domain: u32,
    pub(crate) pci_bus: u32,
    /// `PCI_DEVFN(slot, function)`.
    pub(crate) pci_devfn: u32,
    /// Out: the adapter id.
    pub(crate) id: u32,
}

/// `struct nvdpcec_adapter_ref`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NvdpcecAdapterRef {
    pub(crate) id: u32,
}

/// `struct nvdpcec_phys_addr`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NvdpcecPhysAddr {
    pub(crate) id: u32,
    /// May be [`NVDPCEC_PHYS_ADDR_INVALID`].
    pub(crate) phys_addr: u16,
    /// 0.
    pub(crate) reserved: u16,
}

pub(crate) const NVDPCEC_IOC_MAGIC: u8 = b'N';

// asm-generic/ioctl.h encoding (x86_64, arm64): dir << 30 | size << 16 | type << 8 | nr.
pub(crate) const IOC_WRITE: u32 = 1;
pub(crate) const IOC_READ: u32 = 2;

/// `_IOC(dir, ty, nr, size)`; also the daemon's `NV_IOWR` (`daemon/src/nvctl.rs`).
pub(crate) const fn ioc(dir: u32, ty: u8, nr: u32, size: usize) -> u32 {
    (dir << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | nr
}

pub(crate) const NVDPCEC_IOC_HELLO: u32 = ioc(IOC_WRITE, NVDPCEC_IOC_MAGIC, 0x01, size_of::<NvdpcecHello>());
pub(crate) const NVDPCEC_IOC_ADD_ADAPTER: u32 =
    ioc(IOC_READ | IOC_WRITE, NVDPCEC_IOC_MAGIC, 0x07, size_of::<NvdpcecAdapterAdd>());
pub(crate) const NVDPCEC_IOC_REMOVE_ADAPTER: u32 =
    ioc(IOC_WRITE, NVDPCEC_IOC_MAGIC, 0x08, size_of::<NvdpcecAdapterRef>());
pub(crate) const NVDPCEC_IOC_SET_PHYS_ADDR: u32 =
    ioc(IOC_WRITE, NVDPCEC_IOC_MAGIC, 0x09, size_of::<NvdpcecPhysAddr>());

// read(): module -> daemon (enum nvdpcec_request_type)
/// value: 1 enable tunneling, 0 disable.
pub(crate) const NVDPCEC_REQ_ENABLE: u32 = 1;
/// value: 1 snoop all traffic, 0 own addresses only.
pub(crate) const NVDPCEC_REQ_MONITOR_ALL: u32 = 2;
/// value: 16-bit mask, broadcast bit included.
pub(crate) const NVDPCEC_REQ_LOG_ADDR_MASK: u32 = 3;
/// attempts, len, msg; answered with exactly one [`NVDPCEC_EVT_TX_DONE`].
pub(crate) const NVDPCEC_REQ_TRANSMIT: u32 = 4;

/// `struct nvdpcec_request`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NvdpcecRequest {
    pub(crate) type_: u32,
    pub(crate) id: u32,
    pub(crate) value: u32,
    pub(crate) attempts: u8,
    pub(crate) len: u8,
    pub(crate) msg: [u8; NVDPCEC_MAX_MSG],
    pub(crate) reserved: [u8; 2],
}

// write(): daemon -> module (enum nvdpcec_event_type)
/// len, msg: a received message.
pub(crate) const NVDPCEC_EVT_RX: u32 = 1;
/// status: result of the pending transmit.
pub(crate) const NVDPCEC_EVT_TX_DONE: u32 = 2;

// enum nvdpcec_tx_status
pub(crate) const NVDPCEC_TX_OK: u32 = 0;
/// Line error or adapter failure, retries exhausted.
pub(crate) const NVDPCEC_TX_ERROR: u32 = 1;
/// Not acknowledged, retries exhausted.
pub(crate) const NVDPCEC_TX_NACK: u32 = 2;

/// `struct nvdpcec_event`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NvdpcecEvent {
    pub(crate) type_: u32,
    pub(crate) id: u32,
    pub(crate) status: u32,
    pub(crate) len: u8,
    pub(crate) msg: [u8; NVDPCEC_MAX_MSG],
    pub(crate) reserved: [u8; 3],
}

const _: () = assert!(size_of::<NvdpcecHello>() == 4);
const _: () = assert!(size_of::<NvdpcecAdapterAdd>() == 256);
const _: () = assert!(align_of::<NvdpcecAdapterAdd>() == 4);
const _: () = assert!(size_of::<NvdpcecAdapterRef>() == 4);
const _: () = assert!(size_of::<NvdpcecPhysAddr>() == 8);
const _: () = assert!(size_of::<NvdpcecRequest>() == 32);
const _: () = assert!(size_of::<NvdpcecEvent>() == 32);

const _: () = assert!(offset_of!(NvdpcecHello, version) == 0);
const _: () = assert!(offset_of!(NvdpcecAdapterAdd, key) == 0);
const _: () = assert!(offset_of!(NvdpcecAdapterAdd, name) == 64);
const _: () = assert!(offset_of!(NvdpcecAdapterAdd, status) == 96);
const _: () = assert!(offset_of!(NvdpcecAdapterAdd, caps) == 224);
const _: () = assert!(offset_of!(NvdpcecAdapterAdd, flags) == 228);
const _: () = assert!(offset_of!(NvdpcecAdapterAdd, drm_card_no) == 232);
const _: () = assert!(offset_of!(NvdpcecAdapterAdd, drm_connector_id) == 236);
const _: () = assert!(offset_of!(NvdpcecAdapterAdd, pci_domain) == 240);
const _: () = assert!(offset_of!(NvdpcecAdapterAdd, pci_bus) == 244);
const _: () = assert!(offset_of!(NvdpcecAdapterAdd, pci_devfn) == 248);
const _: () = assert!(offset_of!(NvdpcecAdapterAdd, id) == 252);
const _: () = assert!(offset_of!(NvdpcecAdapterRef, id) == 0);
const _: () = assert!(offset_of!(NvdpcecPhysAddr, id) == 0);
const _: () = assert!(offset_of!(NvdpcecPhysAddr, phys_addr) == 4);
const _: () = assert!(offset_of!(NvdpcecPhysAddr, reserved) == 6);
const _: () = assert!(offset_of!(NvdpcecRequest, type_) == 0);
const _: () = assert!(offset_of!(NvdpcecRequest, id) == 4);
const _: () = assert!(offset_of!(NvdpcecRequest, value) == 8);
const _: () = assert!(offset_of!(NvdpcecRequest, attempts) == 12);
const _: () = assert!(offset_of!(NvdpcecRequest, len) == 13);
const _: () = assert!(offset_of!(NvdpcecRequest, msg) == 14);
const _: () = assert!(offset_of!(NvdpcecRequest, reserved) == 30);
const _: () = assert!(offset_of!(NvdpcecEvent, type_) == 0);
const _: () = assert!(offset_of!(NvdpcecEvent, id) == 4);
const _: () = assert!(offset_of!(NvdpcecEvent, status) == 8);
const _: () = assert!(offset_of!(NvdpcecEvent, len) == 12);
const _: () = assert!(offset_of!(NvdpcecEvent, msg) == 13);
const _: () = assert!(offset_of!(NvdpcecEvent, reserved) == 29);
