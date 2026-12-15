// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Native DisplayPort AUX reads and writes of any length, ported from
//! `src/aux.c`/`src/aux.h`.
//!
//! Built on an [`AuxBackend`] that performs single transactions of 1..=16
//! bytes (one RM call each, AGENTS.md rule 2). Handles chunking, partial
//! replies and DEFER/timeout retries; every transaction is independent, no
//! state is held between them.
//!
//! On top of `src/aux.c`, [`write`] refuses anything outside the CEC tunneling
//! block `0x3000`–`0x30FF` (AGENTS.md rule 1) with [`AuxError::Inval`].

use super::dpcd::{DP_CEC_BLOCK_FIRST, DP_CEC_BLOCK_LAST};

// RM status codes: src/common/sdk/nvidia/inc/nvstatuscodes.h (as include/nvrm/nvrm.h;
// identical in 535.247.01 … 620.85.02).
pub(crate) const NV_OK: u32 = 0x0000_0000;
pub(crate) const NV_ERR_TIMEOUT: u32 = 0x0000_0065;
pub(crate) const NV_ERR_TIMEOUT_RETRY: u32 = 0x0000_0066;

// Reply types: src/common/sdk/nvidia/inc/ctrl/ctrl0073/ctrl0073dp.h,
// NV0073_CTRL_DP_AUXCH_REPLYTYPE_* (as include/nvrm/nvrm.h).
pub(crate) const NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK: u32 = 0x0000_0000;
pub(crate) const NV0073_CTRL_DP_AUXCH_REPLYTYPE_NACK: u32 = 0x0000_0001;
pub(crate) const NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER: u32 = 0x0000_0002;
pub(crate) const NV0073_CTRL_DP_AUXCH_REPLYTYPE_TIMEOUT: u32 = 0x0000_0003;

/// Largest transaction (`NV0073_CTRL_DP_AUXCH_MAX_DATA_SIZE`).
pub(crate) const MAX_CHUNK: usize = 16;
/// Consecutive DEFER/timeout replies tolerated per chunk.
pub(crate) const MAX_RETRIES: u32 = 16;
/// Sleep between DEFER/timeout retries.
pub(crate) const RETRY_SLEEP_US: u32 = 500;
/// RM "retry after `retry_ms`" statuses tolerated per transfer.
pub(crate) const MAX_RM_RETRIES: u32 = 3;
/// Cap on the RM-suggested retry delay.
pub(crate) const MAX_RM_RETRY_MS: u32 = 50;

/// DPCD addresses are 20 bits (`NV0073_CTRL_DP_AUXCH_ADDR` 20:0).
const ADDR_LIMIT: u32 = 0x10_0000;

/// Result of one backend transaction, in the RM's terms.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AuxReply {
    /// RM status, [`NV_OK`] if the transaction ran.
    pub(crate) status: u32,
    /// `NV0073_CTRL_DP_AUXCH_REPLYTYPE_*`.
    pub(crate) reply_type: u32,
    /// Bytes transferred.
    pub(crate) done: u32,
    /// RM-suggested retry delay, 0 if none.
    pub(crate) retry_ms: u32,
}

/// One AUX channel (one display). Mirrors `struct aux_ops` in `src/aux.h`.
pub(crate) trait AuxBackend {
    /// One native AUX transaction, `data.len()` in 1..=16; reads fill `data`.
    /// `status` = RM status ([`NV_OK`] when the transaction ran), `reply_type`
    /// = `NV0073_CTRL_DP_AUXCH_REPLYTYPE_*`.
    fn xfer(&mut self, write: bool, addr: u32, data: &mut [u8]) -> AuxReply;
    /// Sleep between retries (may sleep; AUX I/O runs in process context).
    fn sleep_us(&mut self, us: u32);
}

/// AUX transfer failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuxError {
    /// NACK, or an RM error.
    Io,
    /// DEFER/timeout retries exhausted.
    TimedOut,
    /// Empty transfer, address range beyond 20 bits, or a write outside the
    /// CEC tunneling block.
    Inval,
}

impl AuxError {
    /// The negative errno `src/aux.c` returns: `-EIO`, `-ETIMEDOUT`, `-EINVAL`.
    pub(crate) const fn to_errno(self) -> i32 {
        match self {
            AuxError::Io => -5,
            AuxError::TimedOut => -110,
            AuxError::Inval => -22,
        }
    }
}

enum Dir<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

fn xfer<B: AuxBackend + ?Sized>(b: &mut B, addr: u32, mut dir: Dir<'_>) -> Result<(), AuxError> {
    let (write, len) = match &dir {
        Dir::Read(buf) => (false, buf.len()),
        Dir::Write(buf) => (true, buf.len()),
    };
    if len == 0 || addr >= ADDR_LIMIT || len > (ADDR_LIMIT - addr) as usize {
        return Err(AuxError::Inval);
    }

    let mut retries = 0u32;
    let mut rm_retries = 0u32;
    let mut off = 0usize;
    while off < len {
        let chunk = (len - off).min(MAX_CHUNK);
        let mut data = [0u8; MAX_CHUNK];
        if let Dir::Write(buf) = &dir {
            data[..chunk].copy_from_slice(&buf[off..off + chunk]);
        }
        // `off < len <= ADDR_LIMIT - addr`, so this neither truncates nor overflows.
        let r = b.xfer(write, addr + off as u32, &mut data[..chunk]);

        if r.status == NV_OK {
            match r.reply_type {
                NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK => {
                    let done = r.done as usize;
                    // No progress, or a nonsensical count: retry.
                    if done != 0 && done <= chunk {
                        if let Dir::Read(buf) = &mut dir {
                            buf[off..off + done].copy_from_slice(&data[..done]);
                        }
                        off += done;
                        retries = 0;
                        continue;
                    }
                }
                NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER | NV0073_CTRL_DP_AUXCH_REPLYTYPE_TIMEOUT => {}
                NV0073_CTRL_DP_AUXCH_REPLYTYPE_NACK => return Err(AuxError::Io),
                // I2C reply types on a native transaction: as bad as a NACK.
                _ => return Err(AuxError::Io),
            }
        } else if r.status == NV_ERR_TIMEOUT || r.status == NV_ERR_TIMEOUT_RETRY {
            // Retried like DEFER.
        } else if r.retry_ms != 0 && rm_retries < MAX_RM_RETRIES {
            rm_retries += 1;
            b.sleep_us(1000 * r.retry_ms.min(MAX_RM_RETRY_MS));
            continue;
        } else {
            return Err(AuxError::Io);
        }

        retries += 1;
        if retries > MAX_RETRIES {
            return Err(AuxError::TimedOut);
        }
        b.sleep_us(RETRY_SLEEP_US);
    }
    Ok(())
}

/// Read `buf.len()` bytes from DPCD `addr`.
pub(crate) fn read<B: AuxBackend + ?Sized>(b: &mut B, addr: u32, buf: &mut [u8]) -> Result<(), AuxError> {
    xfer(b, addr, Dir::Read(buf))
}

/// Write `buf` to DPCD `addr`; the whole range must lie in the CEC tunneling
/// block (AGENTS.md rule 1), otherwise [`AuxError::Inval`] without bus traffic.
pub(crate) fn write<B: AuxBackend + ?Sized>(b: &mut B, addr: u32, buf: &[u8]) -> Result<(), AuxError> {
    if buf.is_empty()
        || !(DP_CEC_BLOCK_FIRST..=DP_CEC_BLOCK_LAST).contains(&addr)
        || buf.len() > (DP_CEC_BLOCK_LAST - addr) as usize + 1
    {
        return Err(AuxError::Inval);
    }
    xfer(b, addr, Dir::Write(buf))
}
