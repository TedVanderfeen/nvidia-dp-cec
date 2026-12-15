// SPDX-License-Identifier: MIT
//! uapi mirror against values from include/uapi/nvidia-dp-cec.h, compiled
//! with the host C compiler (x86_64).

use core::mem::offset_of;

use crate::shared::uapi::*;

#[test]
fn ioctl_numbers_match_the_c_header() {
    assert_eq!(NVDPCEC_IOC_HELLO, 0x4004_4e01);
    assert_eq!(NVDPCEC_IOC_ADD_ADAPTER, 0xc080_4e02);
    assert_eq!(NVDPCEC_IOC_REMOVE_ADAPTER, 0x4004_4e03);
    assert_eq!(NVDPCEC_IOC_SET_PHYS_ADDR, 0x4008_4e04);
}

#[test]
fn field_offsets_match_the_c_header() {
    assert_eq!(offset_of!(NvdpcecRequest, attempts), 12);
    assert_eq!(offset_of!(NvdpcecRequest, msg), 14);
    assert_eq!(offset_of!(NvdpcecEvent, len), 12);
    assert_eq!(offset_of!(NvdpcecEvent, msg), 13);
    assert_eq!(offset_of!(NvdpcecAdapterAdd, caps), 96);
    assert_eq!(offset_of!(NvdpcecAdapterAdd, id), 124);
    assert_eq!(offset_of!(NvdpcecPhysAddr, phys_addr), 4);
}

#[test]
fn constants_match_the_c_header() {
    assert_eq!((NVDPCEC_UAPI_VERSION, NVDPCEC_DEVICE_NAME), (1, "nvidia-dp-cec"));
    assert_eq!((NVDPCEC_ORPHAN_GRACE_MS, NVDPCEC_MAX_MSG, NVDPCEC_PHYS_ADDR_INVALID), (5000, 16, 0xffff));
    assert_eq!((NVDPCEC_CAP_SNOOPING, NVDPCEC_CAP_MULTIPLE_LA), (1, 2));
    assert_eq!((NVDPCEC_ADD_HAS_CONNECTOR, NVDPCEC_ADD_HAS_PCI), (1, 2));
    assert_eq!(
        [NVDPCEC_REQ_ENABLE, NVDPCEC_REQ_MONITOR_ALL, NVDPCEC_REQ_LOG_ADDR_MASK, NVDPCEC_REQ_TRANSMIT],
        [1, 2, 3, 4]
    );
    assert_eq!((NVDPCEC_EVT_RX, NVDPCEC_EVT_TX_DONE), (1, 2));
    assert_eq!((NVDPCEC_TX_OK, NVDPCEC_TX_ERROR, NVDPCEC_TX_NACK), (0, 1, 2));
}
