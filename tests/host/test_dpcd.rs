// SPDX-License-Identifier: GPL-2.0-or-later
//! The DPCD register map (`shared/dpcd.rs`) against Linux `include/drm/display/drm_dp.h`
//! (checked at 6.18). The fake DPCD and every other test address registers by these names, so
//! only this test sees a wrong value.

use crate::shared::dpcd::*;

#[test]
fn cec_tunneling_registers_match_drm_dp_h() {
    assert_eq!(
        [
            DP_CEC_TUNNELING_CAPABILITY,
            DP_CEC_TUNNELING_CONTROL,
            DP_CEC_RX_MESSAGE_INFO,
            DP_CEC_TX_MESSAGE_INFO,
            DP_CEC_TUNNELING_IRQ_FLAGS,
            DP_CEC_LOGICAL_ADDRESS_MASK,
            DP_CEC_RX_MESSAGE_BUFFER,
            DP_CEC_TX_MESSAGE_BUFFER,
        ],
        [0x3000, 0x3001, 0x3002, 0x3003, 0x3004, 0x300e, 0x3010, 0x3020]
    );
    assert_eq!(DP_CEC_MAX_MESSAGE_LEN, 0x10);
    assert_eq!((DP_CEC_TUNNELING_CAPABLE, DP_CEC_SNOOPING_CAPABLE, DP_CEC_MULTIPLE_LA_CAPABLE), (0x01, 0x02, 0x04));
    assert_eq!((DP_CEC_TUNNELING_ENABLE, DP_CEC_SNOOPING_ENABLE), (0x01, 0x02));
    assert_eq!((DP_CEC_RX_MESSAGE_LEN_MASK, DP_CEC_RX_MESSAGE_ENDED), (0x0f, 0x80));
    assert_eq!((DP_CEC_TX_RETRY_COUNT_SHIFT, DP_CEC_TX_MESSAGE_SEND), (4, 0x80));
    assert_eq!(
        [
            DP_CEC_RX_MESSAGE_INFO_VALID,
            DP_CEC_RX_MESSAGE_OVERFLOW,
            DP_CEC_TX_MESSAGE_SENT,
            DP_CEC_TX_LINE_ERROR,
            DP_CEC_TX_ADDRESS_NACK_ERROR,
            DP_CEC_TX_DATA_NACK_ERROR,
        ],
        [0x01, 0x02, 0x10, 0x20, 0x40, 0x80]
    );
}

#[test]
fn probe_registers_match_drm_dp_h() {
    assert_eq!(
        (DP_DPCD_REV, DP_DOWNSTREAMPORT_PRESENT, DP_DOWNSTREAM_PORT_0, DP_SINK_OUI, DP_BRANCH_OUI),
        (0x000, 0x005, 0x080, 0x400, 0x500)
    );
    assert_eq!((DP_DWN_STRM_PORT_PRESENT, DP_DS_PORT_TYPE_MASK, DP_DS_PORT_TYPE_HDMI), (0x01, 0x07, 3));
    assert_eq!(DP_RECEIVER_CAP_SIZE, 0x0f);
}
