/* SPDX-License-Identifier: MIT */
/* DPCD register addresses (names and values as in Linux include/drm/display/drm_dp.h). */
#ifndef DPCD_H
#define DPCD_H

#define DP_DPCD_REV                     0x00000
#define DP_DOWNSTREAMPORT_PRESENT       0x00005
# define DP_DWN_STRM_PORT_PRESENT       (1 << 0)
# define DP_DWN_STRM_PORT_TYPE_MASK     0x06
#define DP_DOWNSTREAM_PORT_0            0x00080
# define DP_DS_PORT_TYPE_MASK           (7 << 0)
# define DP_DS_PORT_TYPE_HDMI           3
#define DP_RECEIVER_CAP_SIZE            0x0f

#define DP_SINK_OUI                     0x00400
#define DP_BRANCH_OUI                   0x00500
#define DP_DEVICE_ID_LEN                12    /* OUI[3] + ID[6] + HW rev + SW rev[2] */

/* CEC-Tunneling-over-AUX, VESA DP 1.3 §5.3.3.3.1 */
#define DP_CEC_TUNNELING_CAPABILITY     0x03000
# define DP_CEC_TUNNELING_CAPABLE       (1 << 0)
# define DP_CEC_SNOOPING_CAPABLE        (1 << 1)
# define DP_CEC_MULTIPLE_LA_CAPABLE     (1 << 2)
#define DP_CEC_TUNNELING_CONTROL        0x03001
# define DP_CEC_TUNNELING_ENABLE        (1 << 0)
# define DP_CEC_SNOOPING_ENABLE         (1 << 1)
#define DP_CEC_RX_MESSAGE_INFO          0x03002
# define DP_CEC_RX_MESSAGE_LEN_MASK     (0xf << 0)
# define DP_CEC_RX_MESSAGE_HPD_STATE    (1 << 4)
# define DP_CEC_RX_MESSAGE_HPD_LOST     (1 << 5)
# define DP_CEC_RX_MESSAGE_ACKED        (1 << 6)
# define DP_CEC_RX_MESSAGE_ENDED        (1 << 7)
#define DP_CEC_TX_MESSAGE_INFO          0x03003
# define DP_CEC_TX_MESSAGE_LEN_MASK     (0xf << 0)
# define DP_CEC_TX_RETRY_COUNT_SHIFT    4
# define DP_CEC_TX_MESSAGE_SEND         (1 << 7)
#define DP_CEC_TUNNELING_IRQ_FLAGS      0x03004
# define DP_CEC_RX_MESSAGE_INFO_VALID   (1 << 0)
# define DP_CEC_RX_MESSAGE_OVERFLOW     (1 << 1)
# define DP_CEC_TX_MESSAGE_SENT         (1 << 4)
# define DP_CEC_TX_LINE_ERROR           (1 << 5)
# define DP_CEC_TX_ADDRESS_NACK_ERROR   (1 << 6)
# define DP_CEC_TX_DATA_NACK_ERROR      (1 << 7)
#define DP_CEC_LOGICAL_ADDRESS_MASK     0x0300E   /* 16-bit, little endian */
#define DP_CEC_RX_MESSAGE_BUFFER        0x03010
#define DP_CEC_TX_MESSAGE_BUFFER        0x03020
#define DP_CEC_MAX_MESSAGE_LEN          16

#endif
