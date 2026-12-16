// SPDX-License-Identifier: GPL-2.0-or-later

//! CEC-Tunneling-over-AUX register access (mirroring Linux
//! `drivers/gpu/drm/display/drm_dp_cec.c`), the F13 control sequence, and the
//! per-display DPCD probe.
//!
//! Pure DPCD I/O, no CEC protocol decisions (AGENTS.md rule 8). Writes only
//! `0x3000`–`0x30FF` (rule 1). Interrupt state comes from
//! `DP_CEC_TUNNELING_IRQ_FLAGS` (`0x3004`), never from the sink's ESI vector the
//! NVIDIA DP library consumes (tracker F4, rule 3).
//!
//! Adapter rules kept here:
//! - F11: the logical-address mask always keeps the broadcast bit (15); the
//!   CH7218 times out on writes that clear it.
//! - F13: the CH7218 resets the mask to broadcast-only when tunneling is
//!   enabled, so [`apply_control`] rewrites the mask after every control write.
//!
//! # The pump's adapter read ([`service`], review E1c)
//!
//! One 15-byte read of `0x3001..=0x300F` (one AUX transaction, F62) gives
//! CONTROL, RX_MESSAGE_INFO, TX_MESSAGE_INFO, IRQ_FLAGS and the
//! logical-address mask. IRQ_FLAGS is handled as [`poll`] does; the block's
//! RX_MESSAGE_INFO was sampled before the flags, so it is never used: with
//! `RX_MESSAGE_INFO_VALID` set, `0x3002` is read again after the block, then
//! the buffer (`drm_dp_cec.c` order: flags, info, buffer). CONTROL and the mask
//! from the same read replace [`ensure_state`]'s two reads, on the same
//! cadence and stale-readback guard; polls between state checks read
//! `IRQ_FLAGS` alone (one byte is the cheaper transaction, F5). A mismatch
//! seen in the block is confirmed with single-register reads before anything
//! is rewritten. An adapter falls back to [`poll`] plus [`ensure_state`] for
//! good ([`BlockReads`], [`BlockOff`]) when it refuses the block read while
//! `IRQ_FLAGS` alone can be read in the same check, [`BLOCK_FAILS_MAX`] checks
//! in a row (a link that is down fails both, which never counts), or when the
//! block disagrees with single-register reads. The block read counts as
//! refused when the adapter replies NACK, RM returns a failing status, or the
//! DEFER or reply-TIMEOUT retries run out.

use crate::aux::{self, AuxBackend, AuxError};
use crate::dpcd::*;

/// The engine's transmit results, as [`TxResult::status`] gives them to the adapter table
/// (`crate::registry::Adapter::tx_done`): the frame was acknowledged.
pub(crate) const TX_OK: u32 = 0;
/// Line error or no result, retries exhausted.
pub(crate) const TX_ERROR: u32 = 1;
/// Not acknowledged, retries exhausted.
pub(crate) const TX_NACK: u32 = 2;

/// CEC broadcast logical address; its mask bit is always set (F11).
pub(crate) const CEC_LOG_ADDR_BROADCAST: u32 = 15;

/// Outcome of a transmit, as reported by [`poll`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TxResult {
    /// No transmit finished since the last poll.
    None,
    Ok,
    /// Line error, retries exhausted.
    Error,
    /// Address or data not acknowledged, retries exhausted.
    Nack,
}

impl TxResult {
    /// [`TX_OK`], [`TX_ERROR`] or [`TX_NACK`]; `None` for [`TxResult::None`].
    pub(crate) const fn status(self) -> Option<u32> {
        match self {
            TxResult::None => None,
            TxResult::Ok => Some(TX_OK),
            TxResult::Error => Some(TX_ERROR),
            TxResult::Nack => Some(TX_NACK),
        }
    }
}

/// What one [`poll`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Event {
    rx_msg: [u8; DP_CEC_MAX_MESSAGE_LEN],
    /// Length of the received message, 0 if none.
    rx_len: u8,
    /// The adapter dropped a message before we read it.
    pub(crate) rx_overflow: bool,
    pub(crate) tx: TxResult,
}

impl Event {
    const NONE: Event = Event {
        rx_msg: [0; DP_CEC_MAX_MESSAGE_LEN],
        rx_len: 0,
        rx_overflow: false,
        tx: TxResult::None,
    };

    /// The complete message received, 1..=16 bytes.
    pub(crate) fn rx(&self) -> Option<&[u8]> {
        if self.rx_len == 0 {
            None
        } else {
            Some(&self.rx_msg[..usize::from(self.rx_len)])
        }
    }

    /// The adapter had something to report, so it should have raised an IRQ
    /// (input to [`crate::pump::Pump::polled`]).
    pub(crate) fn any(&self) -> bool {
        self.rx_len != 0 || self.rx_overflow || self.tx != TxResult::None
    }
}

/// Tunneling state the framework asked for; what [`apply_control`] programs
/// and [`ensure_state`] verifies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Control {
    pub(crate) enabled: bool,
    /// Monitor all (snooping); only applied while enabled.
    pub(crate) snoop: bool,
    /// Logical-address mask; the broadcast bit is added on write.
    pub(crate) mask: u16,
}

const fn control_value(enable: bool, snoop: bool) -> u8 {
    (if enable { DP_CEC_TUNNELING_ENABLE } else { 0 })
        | (if enable && snoop { DP_CEC_SNOOPING_ENABLE } else { 0 })
}

const fn with_broadcast(mask: u16) -> u16 {
    mask | 1 << CEC_LOG_ADDR_BROADCAST
}

/// `DP_CEC_TUNNELING_CONTROL`: enable tunneling, optionally snoop all traffic.
/// Use [`apply_control`] unless the mask is written right after (F13).
pub(crate) fn enable<B: AuxBackend + ?Sized>(b: &mut B, enable: bool, snoop: bool) -> Result<(), AuxError> {
    aux::write(b, DP_CEC_TUNNELING_CONTROL, &[control_value(enable, snoop)])
}

/// `DP_CEC_LOGICAL_ADDRESS_MASK`; the broadcast address (15) is always added (F11).
pub(crate) fn set_log_addr_mask<B: AuxBackend + ?Sized>(b: &mut B, mask: u16) -> Result<(), AuxError> {
    aux::write(b, DP_CEC_LOGICAL_ADDRESS_MASK, &with_broadcast(mask).to_le_bytes())
}

/// Write the control register, then (if enabled) the logical-address mask,
/// which the CH7218 resets on enable (F13).
pub(crate) fn apply_control<B: AuxBackend + ?Sized>(b: &mut B, c: &Control) -> Result<(), AuxError> {
    enable(b, c.enabled, c.snoop)?;
    if c.enabled {
        set_log_addr_mask(b, c.mask)?;
    }
    Ok(())
}

/// Leave the adapter idle as `drm_dp_cec.c` does: tunneling off, mask
/// broadcast-only (never `0x0000`, F11). Both writes are attempted; the first
/// error is returned.
pub(crate) fn idle<B: AuxBackend + ?Sized>(b: &mut B) -> Result<(), AuxError> {
    let ctl = enable(b, false, false);
    let mask = set_log_addr_mask(b, 0);
    ctl.and(mask)
}

/// Start transmitting `msg` (1..=16 bytes). `attempts` is the CEC framework's
/// total attempt count (at least 1); the adapter takes `min(5, attempts - 1)`
/// retries. The result arrives through [`poll`].
pub(crate) fn transmit<B: AuxBackend + ?Sized>(b: &mut B, msg: &[u8], attempts: u32) -> Result<(), AuxError> {
    transmit_unless(b, msg, attempts, || false).map(drop)
}

/// [`transmit`], asking `cancelled` between the buffer write and the `SEND` write: when it says
/// so, nothing is sent and the result is `Ok(false)` (the daemon's check for the holder's `K`
/// and for a resume since it took the frame, serio design R7).
pub(crate) fn transmit_unless<B: AuxBackend + ?Sized>(
    b: &mut B,
    msg: &[u8],
    attempts: u32,
    cancelled: impl FnOnce() -> bool,
) -> Result<bool, AuxError> {
    if msg.is_empty() || msg.len() > DP_CEC_MAX_MESSAGE_LEN || attempts < 1 {
        return Err(AuxError::Inval);
    }
    let retries = (attempts - 1).min(5) as u8;
    aux::write(b, DP_CEC_TX_MESSAGE_BUFFER, msg)?;
    if cancelled() {
        return Ok(false);
    }
    // msg.len() is 1..=16, so len - 1 fits the 4-bit length field.
    let info = (msg.len() - 1) as u8 | retries << DP_CEC_TX_RETRY_COUNT_SHIFT | DP_CEC_TX_MESSAGE_SEND;
    aux::write(b, DP_CEC_TX_MESSAGE_INFO, &[info]).map(|()| true)
}

/// Read and acknowledge `DP_CEC_TUNNELING_IRQ_FLAGS`; fetch a received message
/// if one is ready. If reading the message fails the flags stay set, so the
/// next poll retries it.
pub(crate) fn poll<B: AuxBackend + ?Sized>(b: &mut B) -> Result<Event, AuxError> {
    let mut flags = [0u8];
    aux::read(b, DP_CEC_TUNNELING_IRQ_FLAGS, &mut flags)?;
    handle_flags(b, flags[0])
}

/// The part of [`poll`] after `DP_CEC_TUNNELING_IRQ_FLAGS` was read as `flags`:
/// RX_MESSAGE_INFO, then the RX buffer, then the write-acknowledge.
fn handle_flags<B: AuxBackend + ?Sized>(b: &mut B, flags: u8) -> Result<Event, AuxError> {
    let mut ev = Event::NONE;
    if flags == 0 {
        return Ok(ev);
    }

    if flags & DP_CEC_RX_MESSAGE_INFO_VALID != 0 {
        let mut info = [0u8];
        aux::read(b, DP_CEC_RX_MESSAGE_INFO, &mut info)?;
        if info[0] & DP_CEC_RX_MESSAGE_ENDED != 0 {
            let len = (info[0] & DP_CEC_RX_MESSAGE_LEN_MASK) + 1;
            aux::read(b, DP_CEC_RX_MESSAGE_BUFFER, &mut ev.rx_msg[..usize::from(len)])?;
            ev.rx_len = len;
        }
    }
    ev.rx_overflow = flags & DP_CEC_RX_MESSAGE_OVERFLOW != 0;

    // Same precedence as drm_dp_cec_handle_irq().
    ev.tx = if flags & DP_CEC_TX_MESSAGE_SENT != 0 {
        TxResult::Ok
    } else if flags & DP_CEC_TX_LINE_ERROR != 0 {
        TxResult::Error
    } else if flags & (DP_CEC_TX_ADDRESS_NACK_ERROR | DP_CEC_TX_DATA_NACK_ERROR) != 0 {
        TxResult::Nack
    } else {
        TxResult::None
    };

    aux::write(b, DP_CEC_TUNNELING_IRQ_FLAGS, &[flags])?;
    Ok(ev)
}

/// Make sure the adapter still has the state in `c` (it may reset after an
/// HDMI hotplug or TV power cycle). Returns whether anything had to be
/// rewritten. Reserved control bits are ignored; while disabled only the
/// control register is checked.
pub(crate) fn ensure_state<B: AuxBackend + ?Sized>(b: &mut B, c: &Control) -> Result<bool, AuxError> {
    let mut rearmed = false;
    let mut ctl = [0u8];
    aux::read(b, DP_CEC_TUNNELING_CONTROL, &mut ctl)?;
    if ctl[0] & (DP_CEC_TUNNELING_ENABLE | DP_CEC_SNOOPING_ENABLE) != control_value(c.enabled, c.snoop) {
        enable(b, c.enabled, c.snoop)?;
        rearmed = true;
    }
    if !c.enabled {
        return Ok(rearmed);
    }
    let mut m = [0u8; 2];
    aux::read(b, DP_CEC_LOGICAL_ADDRESS_MASK, &mut m)?;
    if u16::from_le_bytes(m) != with_broadcast(c.mask) {
        set_log_addr_mask(b, c.mask)?;
        rearmed = true;
    }
    Ok(rearmed)
}

/// First register of the pump's block read.
const BLOCK_FIRST: u32 = DP_CEC_TUNNELING_CONTROL;
/// `0x3001..=0x300F`: one AUX transaction (rule 2).
const BLOCK_LEN: usize = (DP_CEC_LOGICAL_ADDRESS_MASK + 2 - BLOCK_FIRST) as usize;
const _: () = assert!(BLOCK_LEN <= aux::MAX_CHUNK);

/// State checks in a row in which the block read failed while a
/// single-register read worked, before an adapter is switched to
/// single-register reads. More than one, so that a link coming back between
/// the two reads (HPD bounce, F45/F61) cannot trip it. As the daemon's
/// `CECT_BLOCK_STRIKES`.
pub(crate) const BLOCK_FAILS_MAX: u8 = 2;

/// Whether one adapter gets the block read, and its safety net (module
/// documentation).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BlockReads {
    off: bool,
    fails: u8,
}

/// Why [`service`] switched an adapter to single-register reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockOff {
    /// The block read failed [`BLOCK_FAILS_MAX`] checks in a row while
    /// `IRQ_FLAGS` alone could be read.
    Refused,
    /// Single-register reads of control or the mask disagreed with the block:
    /// the adapter returns wrong data (such as zeros) for some of its bytes.
    Inconsistent,
}

/// What one [`service`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Serviced {
    pub(crate) ev: Event,
    /// Control or mask had to be rewritten.
    pub(crate) rearmed: bool,
    /// This call switched the adapter to single-register reads (log it).
    pub(crate) block_off: Option<BlockOff>,
}

/// The pump's read of one adapter whose tunneling is enabled: events as
/// [`poll`], and with `check` its state compared with `c` and re-armed as
/// [`ensure_state`] does (F11, F13), from one block read (module
/// documentation). `check` is the pump's state check cadence
/// ([`crate::pump::IRQ_CHECK_MS`], [`crate::pump::STATE_CHECK_MS`] without
/// DP IRQ events) and the stale-readback guard
/// ([`crate::pump::AdapterClock::check_due`]) together.
pub(crate) fn service<B: AuxBackend + ?Sized>(
    b: &mut B,
    block: &mut BlockReads,
    c: &Control,
    check: bool,
) -> Result<Serviced, AuxError> {
    let mut out = Serviced { ev: Event::NONE, rearmed: false, block_off: None };
    if !check {
        out.ev = poll(b)?;
        return Ok(out);
    }
    if block.off {
        out.ev = poll(b)?;
        out.rearmed = ensure_state(b, c)?;
        return Ok(out);
    }
    let mut r = [0u8; BLOCK_LEN];
    match aux::read(b, BLOCK_FIRST, &mut r) {
        Ok(()) => {}
        // NACK, a failing RM status, or the DEFER or reply-TIMEOUT retries ran
        // out: the adapter may refuse the block, or the link is down, and then
        // the single-register reads fail too.
        Err(AuxError::Io(_) | AuxError::TimedOut(_)) => {
            out.ev = poll(b)?;
            out.rearmed = ensure_state(b, c)?;
            block.fails += 1;
            if block.fails >= BLOCK_FAILS_MAX {
                block.off = true;
                out.block_off = Some(BlockOff::Refused);
            }
            return Ok(out);
        }
        Err(e) => return Err(e),
    }
    block.fails = 0;
    let at = |reg: u32| r[(reg - BLOCK_FIRST) as usize];
    out.ev = handle_flags(b, at(DP_CEC_TUNNELING_IRQ_FLAGS))?;
    let ctl = at(DP_CEC_TUNNELING_CONTROL);
    let mask = u16::from_le_bytes([at(DP_CEC_LOGICAL_ADDRESS_MASK), at(DP_CEC_LOGICAL_ADDRESS_MASK + 1)]);
    if !lost(c, ctl, mask) {
        return Ok(out);
    }
    // Confirm before rewriting anything: an adapter could return zeros for
    // registers it does not serve in a block read, and would then be re-armed
    // at every check.
    let mut ctl1 = [0u8];
    aux::read(b, DP_CEC_TUNNELING_CONTROL, &mut ctl1)?;
    let mut m = [0u8; 2];
    aux::read(b, DP_CEC_LOGICAL_ADDRESS_MASK, &mut m)?;
    let (ctl1, mask1) = (ctl1[0], u16::from_le_bytes(m));
    if (ctl ^ ctl1) & (DP_CEC_TUNNELING_ENABLE | DP_CEC_SNOOPING_ENABLE) != 0 || c.enabled && mask != mask1 {
        block.off = true;
        out.block_off = Some(BlockOff::Inconsistent);
    }
    if lost(c, ctl1, mask1) {
        rearm(b, c, ctl1)?;
        out.rearmed = true;
    }
    Ok(out)
}

/// Control (reserved bits ignored) or, while enabled, the mask differ from `c`.
fn lost(c: &Control, ctl: u8, mask: u16) -> bool {
    ctl & (DP_CEC_TUNNELING_ENABLE | DP_CEC_SNOOPING_ENABLE) != control_value(c.enabled, c.snoop)
        || c.enabled && mask != with_broadcast(c.mask)
}

/// Re-arm after [`lost`], as [`ensure_state`]: control (and then the mask,
/// which enabling resets, F13) if control differs, else the mask alone.
fn rearm<B: AuxBackend + ?Sized>(b: &mut B, c: &Control, ctl: u8) -> Result<(), AuxError> {
    if ctl & (DP_CEC_TUNNELING_ENABLE | DP_CEC_SNOOPING_ENABLE) != control_value(c.enabled, c.snoop) {
        apply_control(b, c)
    } else {
        set_log_addr_mask(b, c.mask)
    }
}

/// What [`probe`] reads from one display's DPCD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Probe {
    /// Receiver capabilities, `DP_DPCD_REV` onwards.
    pub(crate) caps: [u8; DP_RECEIVER_CAP_SIZE],
    /// `DOWNSTREAMPORT_PRESENT`: a converter/hub.
    pub(crate) is_branch: bool,
    /// `DOWNSTREAM_PORT_0` (branch only; 0 if unread).
    pub(crate) ds_port0: u8,
    /// Branch (or sink) OUI\[3\], ID\[6\], HW rev, SW rev\[2\]; zeros if unread.
    pub(crate) ident: [u8; DP_DEVICE_ID_LEN],
    /// `DP_CEC_TUNNELING_CAPABILITY`.
    pub(crate) cec_cap: u8,
}

impl Probe {
    /// The display can tunnel CEC.
    pub(crate) fn cec_capable(&self) -> bool {
        self.cec_cap & DP_CEC_TUNNELING_CAPABLE != 0
    }

    /// A branch device whose first downstream port is HDMI (a DP→HDMI adapter).
    pub(crate) fn hdmi_branch(&self) -> bool {
        self.is_branch && self.ds_port0 & DP_DS_PORT_TYPE_MASK == DP_DS_PORT_TYPE_HDMI
    }
}

/// Read-only DPCD probe of one display: CEC tunneling capability first, then
/// receiver caps, branch and downstream port 0 and device identification.
/// `full = false` (the scan, review E2b) stops after the capability for a
/// display without CEC tunneling, so a non-CEC display costs one read;
/// `full = true` (the daemon's `probe` command) reads everything for every
/// display. Fails if the CEC capability or the caps can't be read; the port
/// and ident reads are best effort.
pub(crate) fn probe<B: AuxBackend + ?Sized>(b: &mut B, full: bool) -> Result<Probe, AuxError> {
    let mut p = Probe {
        caps: [0; DP_RECEIVER_CAP_SIZE],
        is_branch: false,
        ds_port0: 0,
        ident: [0; DP_DEVICE_ID_LEN],
        cec_cap: 0,
    };
    let mut cap = [0u8];
    aux::read(b, DP_CEC_TUNNELING_CAPABILITY, &mut cap)?;
    p.cec_cap = cap[0];
    if !full && !p.cec_capable() {
        return Ok(p);
    }
    aux::read(b, DP_DPCD_REV, &mut p.caps)?;
    p.is_branch = p.caps[DP_DOWNSTREAMPORT_PRESENT as usize] & DP_DWN_STRM_PORT_PRESENT != 0;
    if p.is_branch {
        let mut port = [0u8];
        if aux::read(b, DP_DOWNSTREAM_PORT_0, &mut port).is_ok() {
            p.ds_port0 = port[0];
        }
    }
    let ident_addr = if p.is_branch { DP_BRANCH_OUI } else { DP_SINK_OUI };
    if aux::read(b, ident_addr, &mut p.ident).is_err() {
        p.ident = [0; DP_DEVICE_ID_LEN];
    }
    Ok(p)
}
