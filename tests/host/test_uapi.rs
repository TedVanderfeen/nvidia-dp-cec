// SPDX-License-Identifier: MIT
//! uapi v2 mirror against values from include/uapi/nvidia-dp-cec.h, compiled
//! with the host C compiler (x86_64). Sizes and field offsets are pinned in
//! shared/uapi.rs itself.

use crate::shared::uapi::*;

#[test]
fn ioctl_numbers_match_the_c_header() {
    assert_eq!(NVDPCEC_IOC_HELLO, 0x4004_4e01);
    assert_eq!(NVDPCEC_IOC_DISPLAY, 0xc030_4e05);
    assert_eq!(NVDPCEC_IOC_SCAN_DONE, 0xc008_4e06);
}

#[test]
fn constants_match_the_c_header() {
    assert_eq!((NVDPCEC_UAPI_VERSION, NVDPCEC_DEVICE_NAME), (2, "nvidia-dp-cec"));
    assert_eq!((NVDPCEC_ORPHAN_GRACE_MS, NVDPCEC_MAX_MSG, NVDPCEC_EDID_MAX), (5000, 16, 2048));
    assert_eq!(
        [
            NVDPCEC_REQ_ENABLE,
            NVDPCEC_REQ_MONITOR_ALL,
            NVDPCEC_REQ_LOG_ADDR_MASK,
            NVDPCEC_REQ_TRANSMIT,
            NVDPCEC_REQ_RELEASE
        ],
        [1, 2, 3, 4, 5]
    );
    assert_eq!((NVDPCEC_EVT_RX, NVDPCEC_EVT_TX_DONE), (1, 2));
    assert_eq!((NVDPCEC_TX_OK, NVDPCEC_TX_ERROR, NVDPCEC_TX_NACK), (0, 1, 2));
}
