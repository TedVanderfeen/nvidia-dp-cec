// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Native DisplayPort AUX reads and writes of any length.
//!
//! Built on an [`AuxBackend`] that performs single transactions of 1..=16
//! bytes (one RM call each, AGENTS.md rule 2). Handles chunking, partial
//! replies and DEFER/timeout retries; every transaction is independent, no
//! state is held between them.
//!
//! Retries, per chunk unless noted:
//! - DEFER, an ACK without data, and RM's `NV_ERR_TIMEOUT(_RETRY)` (as
//!   NVIDIA's DP library): [`MAX_RETRIES`], [`RETRY_SLEEP_US`] apart.
//! - Reply TIMEOUT: the transfer fails at the [`MAX_REPLY_TIMEOUTS`]th, unless
//!   a DEFER came first in this chunk; then it counts as a DEFER.
//! - Any failing RM status with a retry hint: the hint, capped at
//!   [`MAX_RM_RETRY_MS`], [`MAX_RM_RETRIES`] times per transfer.
//! - NACK, an I2C reply type, or any other failing RM status: no retry.
//!
//! A failed transfer carries an [`AuxDiag`] for the log.
//!
//! [`write`] refuses anything outside the CEC tunneling block `0x3000`–`0x30FF`
//! (AGENTS.md rule 1) with [`AuxError::Inval`].

use core::fmt;

use super::dpcd;
use super::rm::abi::{
    NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK, NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER, NV0073_CTRL_DP_AUXCH_REPLYTYPE_NACK,
    NV0073_CTRL_DP_AUXCH_REPLYTYPE_TIMEOUT, NV0073_CTRL_DP_AUXCH_MAX_DATA_SIZE, NV_ERR_TIMEOUT, NV_ERR_TIMEOUT_RETRY,
    NV_OK,
};

/// Largest transaction.
pub(crate) const MAX_CHUNK: usize = NV0073_CTRL_DP_AUXCH_MAX_DATA_SIZE;
/// DEFER-like retries tolerated per chunk (module documentation).
pub(crate) const MAX_RETRIES: u32 = 16;
/// Reply TIMEOUTs per chunk that end the transfer when no DEFER came first in
/// that chunk: the sink is silent or gone. The 3 attempts of DP 1.4 §2.8.2, as
/// AMD DC's `dce_aux_transfer_with_retries()`; after a DEFER the sink is alive
/// but busy, as there.
pub(crate) const MAX_REPLY_TIMEOUTS: u32 = 3;
/// Sleep between DEFER/timeout retries. More than the spec's 400 µs, which
/// the AUX hardware already waited after a reply TIMEOUT.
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

/// One AUX channel (one display).
pub(crate) trait AuxBackend {
    /// One native AUX transaction, `data.len()` in 1..=16; reads fill `data`.
    /// `status` = RM status ([`NV_OK`] when the transaction ran), `reply_type`
    /// = `NV0073_CTRL_DP_AUXCH_REPLYTYPE_*`.
    fn xfer(&mut self, write: bool, addr: u32, data: &mut [u8]) -> AuxReply;
    /// Sleep between retries (may sleep; AUX I/O runs in process context).
    fn sleep_us(&mut self, us: u32);
}

/// One transaction that made no progress, in the RM's terms.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AuxFault {
    /// RM status.
    pub(crate) status: u32,
    /// `NV0073_CTRL_DP_AUXCH_REPLYTYPE_*`, meaningful with [`NV_OK`] only.
    pub(crate) reply_type: u32,
}

impl fmt::Display for AuxFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.status != NV_OK {
            return write!(f, "RM status {:#x}", self.status);
        }
        match self.reply_type {
            NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK => f.write_str("ACK without data"),
            NV0073_CTRL_DP_AUXCH_REPLYTYPE_NACK => f.write_str("reply NACK"),
            NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER => f.write_str("reply DEFER"),
            NV0073_CTRL_DP_AUXCH_REPLYTYPE_TIMEOUT => f.write_str("reply TIMEOUT"),
            t => write!(f, "reply type {t}"),
        }
    }
}

/// What a failed transfer went through. `drm_dp_helper.c` reports the first
/// error of a failed access; the last one and the totals tell where the time
/// went (F63).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AuxDiag {
    /// The first transaction without progress.
    pub(crate) first: AuxFault,
    /// The transaction that ended the transfer.
    pub(crate) last: AuxFault,
    /// Backend transactions, successful ones included.
    pub(crate) attempts: u32,
    /// RM retry hints honoured.
    pub(crate) rm_retries: u32,
    /// Time slept between retries, µs.
    pub(crate) slept_us: u32,
}

/// AUX transfer failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuxError {
    /// The sink replied NACK or an I2C reply type, or RM returned a failing
    /// status other than `NV_ERR_TIMEOUT(_RETRY)` (after its retry hints).
    Io(AuxDiag),
    /// The DEFER or reply-TIMEOUT retries ran out.
    TimedOut(AuxDiag),
    /// Empty transfer, address range beyond 20 bits, or a write outside the
    /// CEC tunneling block.
    Inval,
}

impl AuxError {
    /// The negative errno: `-EIO`, `-ETIMEDOUT`, `-EINVAL`.
    pub(crate) const fn to_errno(self) -> i32 {
        match self {
            AuxError::Io(_) => -5,
            AuxError::TimedOut(_) => -110,
            AuxError::Inval => -22,
        }
    }
}

/// `s` unless `n` is 1.
fn plural(n: u32) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// The errno name, as the kernel prints its `Error`, then the [`AuxDiag`]:
/// `ETIMEDOUT: reply TIMEOUT; 3 attempts, 0 RM retry hints, 1.0 ms slept`.
impl fmt::Display for AuxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let d = match self {
            AuxError::Io(d) => {
                f.write_str("EIO")?;
                d
            }
            AuxError::TimedOut(d) => {
                f.write_str("ETIMEDOUT")?;
                d
            }
            AuxError::Inval => return f.write_str("EINVAL"),
        };
        if d.first == d.last {
            write!(f, ": {}", d.first)?;
        } else {
            write!(f, ": first {}, last {}", d.first, d.last)?;
        }
        write!(
            f,
            "; {} attempt{}, {} RM retry hint{}, {}.{} ms slept",
            d.attempts,
            plural(d.attempts),
            d.rm_retries,
            plural(d.rm_retries),
            d.slept_us / 1000,
            d.slept_us % 1000 / 100
        )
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

    let mut diag = AuxDiag::default();
    let mut faulted = false;
    // Per chunk: DEFER-like retries, reply TIMEOUTs counted against
    // MAX_REPLY_TIMEOUTS, and whether a DEFER came.
    let mut retries = 0u32;
    let mut timeouts = 0u32;
    let mut deferred = false;
    let mut off = 0usize;
    while off < len {
        let chunk = (len - off).min(MAX_CHUNK);
        let mut data = [0u8; MAX_CHUNK];
        if let Dir::Write(buf) = &dir {
            data[..chunk].copy_from_slice(&buf[off..off + chunk]);
        }
        // `off < len <= ADDR_LIMIT - addr`, so this neither truncates nor overflows.
        let r = b.xfer(write, addr + off as u32, &mut data[..chunk]);
        diag.attempts = diag.attempts.saturating_add(1);

        if r.status == NV_OK && r.reply_type == NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK {
            let done = r.done as usize;
            if done != 0 && done <= chunk {
                if let Dir::Read(buf) = &mut dir {
                    buf[off..off + done].copy_from_slice(&data[..done]);
                }
                off += done;
                retries = 0;
                timeouts = 0;
                deferred = false;
                continue;
            }
        }

        let fault = AuxFault { status: r.status, reply_type: r.reply_type };
        if !faulted {
            diag.first = fault;
            faulted = true;
        }
        diag.last = fault;

        // RM's retry hint wins for any failing status, as in NVIDIA's DP
        // library (dp_evoadapter.cpp).
        if r.status != NV_OK && r.retry_ms != 0 && diag.rm_retries < MAX_RM_RETRIES {
            diag.rm_retries += 1;
            let us = 1000 * r.retry_ms.min(MAX_RM_RETRY_MS);
            diag.slept_us = diag.slept_us.saturating_add(us);
            b.sleep_us(us);
            continue;
        }
        let mut timeout = false;
        if r.status == NV_OK {
            match r.reply_type {
                // No progress, or a nonsensical count: retry.
                NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK => {}
                NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER => deferred = true,
                NV0073_CTRL_DP_AUXCH_REPLYTYPE_TIMEOUT => timeout = !deferred,
                NV0073_CTRL_DP_AUXCH_REPLYTYPE_NACK => return Err(AuxError::Io(diag)),
                // I2C reply types on a native transaction: as bad as a NACK.
                _ => return Err(AuxError::Io(diag)),
            }
        } else if r.status == NV_ERR_TIMEOUT || r.status == NV_ERR_TIMEOUT_RETRY {
            // Retried like DEFER.
        } else {
            return Err(AuxError::Io(diag));
        }

        retries += 1;
        timeouts += u32::from(timeout);
        if retries > MAX_RETRIES || timeouts >= MAX_REPLY_TIMEOUTS {
            return Err(AuxError::TimedOut(diag));
        }
        diag.slept_us = diag.slept_us.saturating_add(RETRY_SLEEP_US);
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
    if !dpcd::writable(addr, buf.len()) {
        return Err(AuxError::Inval);
    }
    xfer(b, addr, Dir::Write(buf))
}
