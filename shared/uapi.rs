// SPDX-License-Identifier: GPL-2.0 OR MIT

//! `#[repr(C)]` mirror of `include/uapi/nvidia-dp-cec.h` (interface version 2, tracker D10,
//! D24): the control device `/dev/nvidia-dp-cec` between the module's userspace GPU access and
//! the helper. Keep it identical to the header; the assertions at the end pin every record's
//! size and field offsets, `tests/host/test_uapi.rs` the ioctl numbers.

use core::mem::{align_of, offset_of, size_of};

pub(crate) const NVDPCEC_UAPI_VERSION: u32 = 2;
/// Misc device name (no NUL; the C shim registers the device).
pub(crate) const NVDPCEC_DEVICE_NAME: &str = "nvidia-dp-cec";
pub(crate) const NVDPCEC_ORPHAN_GRACE_MS: u32 = 5000;
/// CEC message length limit.
pub(crate) const NVDPCEC_MAX_MSG: usize = 16;
/// `edid_len` limit: `NV0073_CTRL_SPECIFIC_GET_EDID_MAX_EDID_BYTES`.
pub(crate) const NVDPCEC_EDID_MAX: usize = 2048;

/// `struct nvdpcec_hello`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NvdpcecHello {
    /// [`NVDPCEC_UAPI_VERSION`]; else `-EPROTONOSUPPORT`.
    pub(crate) version: u32,
}

/// `struct nvdpcec_display`: a CEC-capable DisplayPort display the helper's scan found.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NvdpcecDisplay {
    pub(crate) pci_domain: u32,
    pub(crate) pci_bus: u32,
    /// `PCI_DEVFN(slot, 0)`, from `GET_PCI_INFO`.
    pub(crate) pci_devfn: u32,
    /// RM display id, exactly one bit set.
    pub(crate) display_id: u32,
    /// DPCD `0x3000`; `DP_CEC_TUNNELING_CAPABLE` must be set.
    pub(crate) cec_cap: u8,
    /// DPCD `0x0000`.
    pub(crate) dpcd_rev: u8,
    /// 1 if a DP→HDMI branch device, else 0.
    pub(crate) hdmi_branch: u8,
    /// 0.
    pub(crate) reserved0: u8,
    /// Branch or sink OUI\[3\], ID\[6\], HW rev, SW rev\[2\].
    pub(crate) ident: [u8; 12],
    /// User pointer to `edid_len` bytes (RM's cached EDID); may be 0 when `edid_len` is 0.
    pub(crate) edid_ptr: u64,
    /// 0..=[`NVDPCEC_EDID_MAX`]; 0: RM has none cached.
    pub(crate) edid_len: u32,
    /// Out: adapter id, 0 while the module waits.
    pub(crate) id: u32,
}

/// `struct nvdpcec_scan_done`: the end of a scan.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NvdpcecScanDone {
    /// Out: 0 = no request; else scan again within this many ms (F33). Relative: the module's
    /// and the helper's clocks differ.
    pub(crate) rescan_ms: u32,
    /// 0.
    pub(crate) reserved: u32,
}

pub(crate) const NVDPCEC_IOC_MAGIC: u8 = b'N';

// asm-generic/ioctl.h encoding (x86_64, arm64): dir << 30 | size << 16 | type << 8 | nr.
pub(crate) const IOC_WRITE: u32 = 1;
pub(crate) const IOC_READ: u32 = 2;

/// `_IOC(dir, ty, nr, size)`; also the helper's `NV_IOWR` (`helper/src/nvctl.rs`).
pub(crate) const fn ioc(dir: u32, ty: u8, nr: u32, size: usize) -> u32 {
    (dir << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | nr
}

pub(crate) const NVDPCEC_IOC_HELLO: u32 = ioc(IOC_WRITE, NVDPCEC_IOC_MAGIC, 0x01, size_of::<NvdpcecHello>());
pub(crate) const NVDPCEC_IOC_DISPLAY: u32 =
    ioc(IOC_READ | IOC_WRITE, NVDPCEC_IOC_MAGIC, 0x05, size_of::<NvdpcecDisplay>());
pub(crate) const NVDPCEC_IOC_SCAN_DONE: u32 =
    ioc(IOC_READ | IOC_WRITE, NVDPCEC_IOC_MAGIC, 0x06, size_of::<NvdpcecScanDone>());

// read(): module -> helper (enum nvdpcec_request_type)
/// value: 1 enable tunneling, 0 disable.
pub(crate) const NVDPCEC_REQ_ENABLE: u32 = 1;
/// value: 1 snoop all traffic, 0 own addresses only.
pub(crate) const NVDPCEC_REQ_MONITOR_ALL: u32 = 2;
/// value: 16-bit mask, broadcast bit included.
pub(crate) const NVDPCEC_REQ_LOG_ADDR_MASK: u32 = 3;
/// attempts, len, msg; answered with [`NVDPCEC_EVT_TX_DONE`].
pub(crate) const NVDPCEC_REQ_TRANSMIT: u32 = 4;
/// The adapter is gone; value 1: its display is still there, leave the hardware idle. The id is
/// invalid after it.
pub(crate) const NVDPCEC_REQ_RELEASE: u32 = 5;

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

// write(): helper -> module (enum nvdpcec_event_type)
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

const _: () = assert!(NVDPCEC_EDID_MAX == super::rm::abi::NV0073_CTRL_SPECIFIC_GET_EDID_MAX_EDID_BYTES);
const _: () = assert!(size_of::<NvdpcecHello>() == 4);
const _: () = assert!(size_of::<NvdpcecDisplay>() == 48);
const _: () = assert!(align_of::<NvdpcecDisplay>() == 8);
const _: () = assert!(size_of::<NvdpcecScanDone>() == 8);
const _: () = assert!(size_of::<NvdpcecRequest>() == 32);
const _: () = assert!(size_of::<NvdpcecEvent>() == 32);

const _: () = assert!(offset_of!(NvdpcecHello, version) == 0);
const _: () = assert!(offset_of!(NvdpcecDisplay, pci_domain) == 0);
const _: () = assert!(offset_of!(NvdpcecDisplay, pci_bus) == 4);
const _: () = assert!(offset_of!(NvdpcecDisplay, pci_devfn) == 8);
const _: () = assert!(offset_of!(NvdpcecDisplay, display_id) == 12);
const _: () = assert!(offset_of!(NvdpcecDisplay, cec_cap) == 16);
const _: () = assert!(offset_of!(NvdpcecDisplay, dpcd_rev) == 17);
const _: () = assert!(offset_of!(NvdpcecDisplay, hdmi_branch) == 18);
const _: () = assert!(offset_of!(NvdpcecDisplay, reserved0) == 19);
const _: () = assert!(offset_of!(NvdpcecDisplay, ident) == 20);
const _: () = assert!(offset_of!(NvdpcecDisplay, edid_ptr) == 32);
const _: () = assert!(offset_of!(NvdpcecDisplay, edid_len) == 40);
const _: () = assert!(offset_of!(NvdpcecDisplay, id) == 44);
const _: () = assert!(offset_of!(NvdpcecScanDone, rescan_ms) == 0);
const _: () = assert!(offset_of!(NvdpcecScanDone, reserved) == 4);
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
