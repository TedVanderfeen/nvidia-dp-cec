// SPDX-License-Identifier: GPL-2.0 OR MIT

//! DPCD register addresses and bits, ported from `src/dpcd.h`.
//!
//! Names and values as in Linux `include/drm/display/drm_dp.h`; the CEC
//! tunneling block follows VESA DP 1.3 §5.3.3.3.1. Only `0x3000`–`0x30FF` is
//! ever written (AGENTS.md rule 1; [`writable`] is the one test of it, which
//! [`super::aux::write`] and the RM transaction both apply).

pub(crate) const DP_DPCD_REV: u32 = 0x00000;
pub(crate) const DP_DOWNSTREAMPORT_PRESENT: u32 = 0x00005;
pub(crate) const DP_DWN_STRM_PORT_PRESENT: u8 = 1 << 0;
pub(crate) const DP_DOWNSTREAM_PORT_0: u32 = 0x00080;
pub(crate) const DP_DS_PORT_TYPE_MASK: u8 = 7;
pub(crate) const DP_DS_PORT_TYPE_HDMI: u8 = 3;
pub(crate) const DP_RECEIVER_CAP_SIZE: usize = 0x0f;

pub(crate) const DP_SINK_OUI: u32 = 0x00400;
pub(crate) const DP_BRANCH_OUI: u32 = 0x00500;
/// OUI\[3\] + ID\[6\] + HW rev + SW rev\[2\].
pub(crate) const DP_DEVICE_ID_LEN: usize = 12;

// CEC-Tunneling-over-AUX, VESA DP 1.3 §5.3.3.3.1.
pub(crate) const DP_CEC_TUNNELING_CAPABILITY: u32 = 0x03000;
pub(crate) const DP_CEC_TUNNELING_CAPABLE: u8 = 1 << 0;
pub(crate) const DP_CEC_SNOOPING_CAPABLE: u8 = 1 << 1;
pub(crate) const DP_CEC_MULTIPLE_LA_CAPABLE: u8 = 1 << 2;

pub(crate) const DP_CEC_TUNNELING_CONTROL: u32 = 0x03001;
pub(crate) const DP_CEC_TUNNELING_ENABLE: u8 = 1 << 0;
pub(crate) const DP_CEC_SNOOPING_ENABLE: u8 = 1 << 1;

pub(crate) const DP_CEC_RX_MESSAGE_INFO: u32 = 0x03002;
pub(crate) const DP_CEC_RX_MESSAGE_LEN_MASK: u8 = 0xf;
pub(crate) const DP_CEC_RX_MESSAGE_ENDED: u8 = 1 << 7;

pub(crate) const DP_CEC_TX_MESSAGE_INFO: u32 = 0x03003;
pub(crate) const DP_CEC_TX_RETRY_COUNT_SHIFT: u32 = 4;
pub(crate) const DP_CEC_TX_MESSAGE_SEND: u8 = 1 << 7;

/// Write-1-to-clear; only we touch it (tracker F4, AGENTS.md rule 3).
pub(crate) const DP_CEC_TUNNELING_IRQ_FLAGS: u32 = 0x03004;
pub(crate) const DP_CEC_RX_MESSAGE_INFO_VALID: u8 = 1 << 0;
pub(crate) const DP_CEC_RX_MESSAGE_OVERFLOW: u8 = 1 << 1;
pub(crate) const DP_CEC_TX_MESSAGE_SENT: u8 = 1 << 4;
pub(crate) const DP_CEC_TX_LINE_ERROR: u8 = 1 << 5;
pub(crate) const DP_CEC_TX_ADDRESS_NACK_ERROR: u8 = 1 << 6;
pub(crate) const DP_CEC_TX_DATA_NACK_ERROR: u8 = 1 << 7;

/// 16-bit, little endian.
pub(crate) const DP_CEC_LOGICAL_ADDRESS_MASK: u32 = 0x0300E;
pub(crate) const DP_CEC_RX_MESSAGE_BUFFER: u32 = 0x03010;
pub(crate) const DP_CEC_TX_MESSAGE_BUFFER: u32 = 0x03020;
pub(crate) const DP_CEC_MAX_MESSAGE_LEN: usize = 16;

/// First and last address of the CEC tunneling block, the only DPCD range we
/// write (AGENTS.md rule 1).
pub(crate) const DP_CEC_BLOCK_FIRST: u32 = 0x03000;
pub(crate) const DP_CEC_BLOCK_LAST: u32 = 0x030ff;

/// Whether `len` bytes at `addr` may be written: a non-empty range that lies wholly in the CEC
/// tunneling block (AGENTS.md rule 1).
pub(crate) const fn writable(addr: u32, len: usize) -> bool {
    len != 0
        && addr >= DP_CEC_BLOCK_FIRST
        && addr <= DP_CEC_BLOCK_LAST
        && len <= (DP_CEC_BLOCK_LAST - addr) as usize + 1
}
