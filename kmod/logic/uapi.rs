// SPDX-License-Identifier: GPL-2.0 OR MIT

//! `#[repr(C)]` mirror of `include/uapi/nvidia-dp-cec.h` (interface version 1,
//! tracker D10): the control device `/dev/nvidia-dp-cec` the helper backend
//! talks to. Keep it identical to the header; the size assertions at the end
//! pin the record sizes the helper reads and writes.

pub(crate) const NVDPCEC_UAPI_VERSION: u32 = 1;
/// Misc device name (no NUL; the C shim registers the device).
pub(crate) const NVDPCEC_DEVICE_NAME: &str = "nvidia-dp-cec";
pub(crate) const NVDPCEC_ORPHAN_GRACE_MS: u32 = 5000;
/// CEC message length limit.
pub(crate) const NVDPCEC_MAX_MSG: usize = 16;
pub(crate) const NVDPCEC_PHYS_ADDR_INVALID: u16 = 0xffff;

/// `struct nvdpcec_hello`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NvdpcecHello {
    pub(crate) version: u32,
}

// nvdpcec_adapter_add.caps: what DP_CEC_TUNNELING_CAPABILITY reports.
/// Allows `CEC_CAP_MONITOR_ALL`.
pub(crate) const NVDPCEC_CAP_SNOOPING: u32 = 1 << 0;
/// Allows `CEC_MAX_LOG_ADDRS`.
pub(crate) const NVDPCEC_CAP_MULTIPLE_LA: u32 = 1 << 1;

// nvdpcec_adapter_add.flags
/// `drm_card_no`/`drm_connector_id` valid.
pub(crate) const NVDPCEC_ADD_HAS_CONNECTOR: u32 = 1 << 0;
/// `pci_*` identify the GPU (sysfs parent).
pub(crate) const NVDPCEC_ADD_HAS_PCI: u32 = 1 << 1;

/// `struct nvdpcec_adapter_add`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NvdpcecAdapterAdd {
    /// Stable identity, e.g. `"0000:01:00.0/dp-0x00000200"`, NUL-terminated.
    pub(crate) key: [u8; 64],
    /// CEC adapter name shown by cec-ctl, NUL-terminated.
    pub(crate) name: [u8; 32],
    pub(crate) caps: u32,
    pub(crate) flags: u32,
    pub(crate) drm_card_no: u32,
    pub(crate) drm_connector_id: u32,
    pub(crate) pci_domain: u32,
    pub(crate) pci_bus: u32,
    pub(crate) pci_devfn: u32,
    /// Out: handle used in all other records.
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
    /// [`NVDPCEC_PHYS_ADDR_INVALID`] while unplugged.
    pub(crate) phys_addr: u16,
    pub(crate) reserved: u16,
}

pub(crate) const NVDPCEC_IOC_MAGIC: u8 = b'N';

// asm-generic/ioctl.h encoding (x86_64, arm64): dir << 30 | size << 16 | type << 8 | nr.
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, nr: u32, size: usize) -> u32 {
    (dir << 30) | ((size as u32) << 16) | ((NVDPCEC_IOC_MAGIC as u32) << 8) | nr
}

pub(crate) const NVDPCEC_IOC_HELLO: u32 = ioc(IOC_WRITE, 0x01, core::mem::size_of::<NvdpcecHello>());
pub(crate) const NVDPCEC_IOC_ADD_ADAPTER: u32 =
    ioc(IOC_READ | IOC_WRITE, 0x02, core::mem::size_of::<NvdpcecAdapterAdd>());
pub(crate) const NVDPCEC_IOC_REMOVE_ADAPTER: u32 =
    ioc(IOC_WRITE, 0x03, core::mem::size_of::<NvdpcecAdapterRef>());
pub(crate) const NVDPCEC_IOC_SET_PHYS_ADDR: u32 =
    ioc(IOC_WRITE, 0x04, core::mem::size_of::<NvdpcecPhysAddr>());

// read(): framework -> helper (enum nvdpcec_request_type)
/// value: 1 enable tunneling, 0 disable.
pub(crate) const NVDPCEC_REQ_ENABLE: u32 = 1;
/// value: 1 snoop all traffic, 0 own addresses only.
pub(crate) const NVDPCEC_REQ_MONITOR_ALL: u32 = 2;
/// value: 16-bit mask, broadcast bit included.
pub(crate) const NVDPCEC_REQ_LOG_ADDR_MASK: u32 = 3;
/// attempts, len, msg; answered with [`NVDPCEC_EVT_TX_DONE`].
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

// write(): helper -> framework (enum nvdpcec_event_type)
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

const _: () = assert!(core::mem::size_of::<NvdpcecHello>() == 4);
const _: () = assert!(core::mem::size_of::<NvdpcecAdapterAdd>() == 128);
const _: () = assert!(core::mem::align_of::<NvdpcecAdapterAdd>() == 4);
const _: () = assert!(core::mem::size_of::<NvdpcecAdapterRef>() == 4);
const _: () = assert!(core::mem::size_of::<NvdpcecPhysAddr>() == 8);
const _: () = assert!(core::mem::size_of::<NvdpcecRequest>() == 32);
const _: () = assert!(core::mem::size_of::<NvdpcecEvent>() == 32);
