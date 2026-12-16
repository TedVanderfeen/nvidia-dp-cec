// SPDX-License-Identifier: MIT
//! CEC tunneling register access (`shared/tunnel.rs`), the F13 control
//! sequence and the discovery probe.

use crate::fake::*;
use crate::shared::aux::{AuxError, MAX_REPLY_TIMEOUTS, MAX_RETRIES};
use crate::shared::dpcd::*;
use crate::shared::rm::abi::{NV0073_CTRL_DP_AUXCH_REPLYTYPE_TIMEOUT, NV_OK};
use crate::shared::tunnel::*;
use crate::shared::uapi::*;

const CTL: u32 = DP_CEC_TUNNELING_CONTROL;
const FLAGS: u32 = DP_CEC_TUNNELING_IRQ_FLAGS;
const EIO: i32 = -5;
const ETIMEDOUT: i32 = -110;

/// A reply TIMEOUT: the sink did not answer within the AUX timeout.
const TIMEOUT: Step = Step { status: NV_OK, reply_type: NV0073_CTRL_DP_AUXCH_REPLYTYPE_TIMEOUT, done: Some(0), retry_ms: 0 };

/// The errno of a failed call: the failure kind, without the diagnostics.
fn errno<T: core::fmt::Debug>(r: Result<T, AuxError>) -> i32 {
    match r.unwrap_err() {
        AuxError::Io(_) => EIO,
        AuxError::TimedOut(_) => ETIMEDOUT,
        AuxError::Inval => -22,
    }
}

fn control(enabled: bool, snoop: bool, mask: u16) -> Control {
    Control { enabled, snoop, mask }
}

#[test]
fn enable_snoop_disable() {
    let mut f = Fake::zeroed();
    assert_eq!(enable(&mut f, true, false), Ok(()));
    assert_eq!(f.at(CTL), 0x01);
    assert_eq!(enable(&mut f, true, true), Ok(()));
    assert_eq!(f.at(CTL), 0x03);
    assert_eq!(enable(&mut f, false, true), Ok(()));
    assert_eq!(f.at(CTL), 0x00);
}

#[test]
fn log_addr_mask_always_has_broadcast_little_endian() {
    // F11: the CH7218 times out on masks without bit 15
    let mut f = Fake::zeroed();
    assert_eq!(set_log_addr_mask(&mut f, 1 << 4), Ok(()));
    assert_eq!((f.at(0x300e), f.at(0x300f)), (0x10, 0x80));
    assert_eq!(f.writes, [(0x300e, vec![0x10, 0x80])]);
    assert_eq!(set_log_addr_mask(&mut f, 0), Ok(()));
    assert_eq!((f.at(0x300e), f.at(0x300f)), (0x00, 0x80));
}

#[test]
fn transmit_writes_buffer_then_info() {
    let mut f = Fake::zeroed();
    let msg = [0x40, 0x8f];
    assert_eq!(transmit(&mut f, &msg, 5), Ok(()));
    assert_eq!(f.writes, [(DP_CEC_TX_MESSAGE_BUFFER, msg.to_vec()), (DP_CEC_TX_MESSAGE_INFO, vec![0xc1])]);
    // retries capped at 5
    assert_eq!(transmit(&mut f, &msg, 10), Ok(()));
    assert_eq!(f.at(DP_CEC_TX_MESSAGE_INFO), 0xd1);
    assert_eq!(transmit(&mut f, &msg[..1], 1), Ok(()));
    assert_eq!(f.at(DP_CEC_TX_MESSAGE_INFO), 0x80);
    // a full-length message is one 16-byte write
    let long = [0x55u8; 16];
    f.writes.clear();
    assert_eq!(transmit(&mut f, &long, 2), Ok(()));
    assert_eq!(f.writes[0], (DP_CEC_TX_MESSAGE_BUFFER, long.to_vec()));
    assert_eq!(f.at(DP_CEC_TX_MESSAGE_INFO), 0x9f);
}

#[test]
fn transmit_rejects_bad_arguments_without_writes() {
    let mut f = Fake::zeroed();
    let big = [0u8; 17];
    assert_eq!(transmit(&mut f, &big[..0], 1), Err(AuxError::Inval));
    assert_eq!(transmit(&mut f, &big, 1), Err(AuxError::Inval));
    assert_eq!(transmit(&mut f, &big[..2], 0), Err(AuxError::Inval));
    assert_eq!(f.calls, 0);
}

#[test]
fn poll_nothing_pending_does_not_write_back() {
    let mut f = Fake::zeroed();
    let ev = poll(&mut f).unwrap();
    assert_eq!((ev.rx(), ev.rx_overflow, ev.tx, ev.any()), (None, false, TxResult::None, false));
    assert!(f.writes.is_empty());
}

#[test]
fn poll_reads_a_received_message_and_acknowledges() {
    let mut f = Fake::zeroed();
    f.set(FLAGS, DP_CEC_RX_MESSAGE_INFO_VALID);
    f.set(DP_CEC_RX_MESSAGE_INFO, DP_CEC_RX_MESSAGE_ENDED | 0x40 /* ACKED */ | 1);
    f.set(DP_CEC_RX_MESSAGE_BUFFER, 0x04);
    f.set(DP_CEC_RX_MESSAGE_BUFFER + 1, 0x90);
    let ev = poll(&mut f).unwrap();
    assert_eq!(ev.rx(), Some(&[0x04, 0x90][..]));
    assert!(!ev.rx_overflow && ev.tx == TxResult::None && ev.any());
    assert_eq!(f.at(FLAGS), 0);
}

#[test]
fn poll_rx_not_ended_still_acknowledges() {
    let mut f = Fake::zeroed();
    f.set(FLAGS, DP_CEC_RX_MESSAGE_INFO_VALID);
    f.set(DP_CEC_RX_MESSAGE_INFO, 0x03);
    let ev = poll(&mut f).unwrap();
    assert_eq!(ev.rx(), None);
    assert_eq!(f.at(FLAGS), 0);
}

#[test]
fn poll_rx_read_failure_leaves_flags_for_the_next_poll() {
    let mut f = Fake::zeroed();
    f.set(FLAGS, DP_CEC_RX_MESSAGE_INFO_VALID);
    f.set(DP_CEC_RX_MESSAGE_INFO, DP_CEC_RX_MESSAGE_ENDED);
    f.set(DP_CEC_RX_MESSAGE_BUFFER, 0x0f);
    f.script(&[ACK_ALL, ACK_ALL, NACK]);
    assert_eq!(errno(poll(&mut f)), EIO);
    assert_eq!(f.at(FLAGS), DP_CEC_RX_MESSAGE_INFO_VALID);
    assert_eq!(poll(&mut f).unwrap().rx(), Some(&[0x0f][..]));
}

#[test]
fn poll_reports_overflow() {
    let mut f = Fake::zeroed();
    f.set(FLAGS, DP_CEC_RX_MESSAGE_OVERFLOW);
    let ev = poll(&mut f).unwrap();
    assert!(ev.rx_overflow && ev.rx().is_none() && ev.any());
}

#[test]
fn poll_tx_results_with_drm_dp_cec_precedence() {
    let mut f = Fake::zeroed();
    let cases = [
        (DP_CEC_TX_MESSAGE_SENT, TxResult::Ok),
        (DP_CEC_TX_LINE_ERROR | DP_CEC_TX_DATA_NACK_ERROR, TxResult::Error),
        (DP_CEC_TX_ADDRESS_NACK_ERROR, TxResult::Nack),
        (DP_CEC_TX_DATA_NACK_ERROR, TxResult::Nack),
        (DP_CEC_TX_MESSAGE_SENT | DP_CEC_TX_ADDRESS_NACK_ERROR, TxResult::Ok),
    ];
    for (flags, want) in cases {
        f.set(FLAGS, flags);
        assert_eq!(poll(&mut f).unwrap().tx, want, "flags 0x{flags:02x}");
        assert_eq!(f.at(FLAGS), 0);
    }
}

#[test]
fn poll_rx_and_tx_together() {
    let mut f = Fake::zeroed();
    f.set(FLAGS, DP_CEC_RX_MESSAGE_INFO_VALID | DP_CEC_TX_MESSAGE_SENT);
    f.set(DP_CEC_RX_MESSAGE_INFO, DP_CEC_RX_MESSAGE_ENDED);
    f.set(DP_CEC_RX_MESSAGE_BUFFER, 0x0f);
    let ev = poll(&mut f).unwrap();
    assert_eq!(ev.rx(), Some(&[0x0f][..]));
    assert_eq!(ev.tx, TxResult::Ok);
}

#[test]
fn tx_result_maps_to_uapi_status() {
    assert_eq!(TxResult::None.status(), None);
    assert_eq!(TxResult::Ok.status(), Some(NVDPCEC_TX_OK));
    assert_eq!(TxResult::Error.status(), Some(NVDPCEC_TX_ERROR));
    assert_eq!(TxResult::Nack.status(), Some(NVDPCEC_TX_NACK));
}

#[test]
fn ensure_state_rewrites_lost_state() {
    // adapter lost its state (e.g. TV power cycle)
    let mut f = Fake::zeroed();
    let c = control(true, true, 1 << 4);
    assert_eq!(ensure_state(&mut f, &c), Ok(true));
    assert_eq!((f.at(CTL), f.at(0x300e), f.at(0x300f)), (0x03, 0x10, 0x80));
    f.writes.clear();
    assert_eq!(ensure_state(&mut f, &c), Ok(false));
    assert!(f.writes.is_empty());
    // reserved control bits reading back set are not a mismatch
    f.set(CTL, f.at(CTL) | 0x80);
    assert_eq!(ensure_state(&mut f, &c), Ok(false));
    // only the mask lost
    f.set(0x300e, 0);
    assert_eq!(ensure_state(&mut f, &c), Ok(true));
    assert_eq!(f.writes, [(0x300e, vec![0x10, 0x80])]);
}

#[test]
fn ensure_state_disabled_checks_only_control() {
    let mut f = Fake::zeroed();
    assert_eq!(ensure_state(&mut f, &control(false, false, 0)), Ok(false));
    assert!(f.writes.is_empty());
    assert_eq!(f.calls, 1);
    f.set(CTL, 0x01);
    assert_eq!(ensure_state(&mut f, &control(false, true, 0)), Ok(true));
    assert_eq!(f.writes, [(CTL, vec![0x00])]);
}

#[test]
fn apply_control_writes_mask_after_control() {
    // F13: enabling resets the CH7218's mask, so it follows every control write
    let mut f = Fake::zeroed();
    assert_eq!(apply_control(&mut f, &control(true, false, 1 << 4)), Ok(()));
    assert_eq!(f.writes, [(CTL, vec![0x01]), (0x300e, vec![0x10, 0x80])]);
    f.writes.clear();
    assert_eq!(apply_control(&mut f, &control(true, true, 1 << 4)), Ok(()));
    assert_eq!(f.writes, [(CTL, vec![0x03]), (0x300e, vec![0x10, 0x80])]);
    f.writes.clear();
    assert_eq!(apply_control(&mut f, &control(false, true, 1 << 4)), Ok(()));
    assert_eq!(f.writes, [(CTL, vec![0x00])]);
    // no mask write after a failed control write
    f.writes.clear();
    f.script(&[NACK]);
    assert_eq!(errno(apply_control(&mut f, &control(true, false, 0))), EIO);
    assert!(f.writes.is_empty());
}

#[test]
fn idle_disables_and_keeps_broadcast() {
    let mut f = Fake::zeroed();
    f.set(CTL, 0x03);
    assert_eq!(idle(&mut f), Ok(()));
    assert_eq!(f.writes, [(CTL, vec![0x00]), (0x300e, vec![0x00, 0x80])]);
    // the mask is written even if the control write failed
    f.writes.clear();
    f.script(&[NACK]);
    assert_eq!(errno(idle(&mut f)), EIO);
    assert_eq!(f.writes, [(0x300e, vec![0x00, 0x80])]);
}

fn ch7218_like() -> Fake {
    let mut f = Fake::zeroed();
    f.set(DP_DPCD_REV, 0x14);
    f.set(DP_DOWNSTREAMPORT_PRESENT, DP_DWN_STRM_PORT_PRESENT | 0x02);
    f.set(DP_DOWNSTREAM_PORT_0, DP_DS_PORT_TYPE_HDMI | 0x08);
    f.mem[DP_BRANCH_OUI as usize..][..DP_DEVICE_ID_LEN].copy_from_slice(b"\x00\x1c\xf87218\0\0\x10\x01\x02");
    f.mem[DP_SINK_OUI as usize..][..3].copy_from_slice(&[0xaa, 0xbb, 0xcc]);
    f.set(DP_CEC_TUNNELING_CAPABILITY, DP_CEC_TUNNELING_CAPABLE | DP_CEC_SNOOPING_CAPABLE);
    f
}

#[test]
fn probe_branch_with_hdmi_port() {
    let mut f = ch7218_like();
    let p = probe(&mut f, false).unwrap();
    assert_eq!(p.caps[..], f.mem[..DP_RECEIVER_CAP_SIZE]);
    assert!(p.is_branch && p.hdmi_branch() && p.cec_capable());
    assert_eq!(p.ds_port0, 0x0b);
    assert_eq!(&p.ident, b"\x00\x1c\xf87218\0\0\x10\x01\x02");
    assert_eq!(p.cec_cap, 0x03);
    assert!(f.writes.is_empty());
}

#[test]
fn probe_sink_reads_sink_oui() {
    let mut f = ch7218_like();
    f.set(DP_DOWNSTREAMPORT_PRESENT, 0);
    f.set(DP_CEC_TUNNELING_CAPABILITY, 0x07);
    let p = probe(&mut f, false).unwrap();
    assert!(!p.is_branch && !p.hdmi_branch());
    assert_eq!(p.ds_port0, 0);
    assert_eq!(p.ident[..3], [0xaa, 0xbb, 0xcc]);
    assert_eq!(p.cec_cap, 0x07);
    assert_eq!(f.calls, 3);
}

#[test]
fn probe_without_tunneling_reads_only_the_capability() {
    // review E2b: one read per non-CEC display
    let mut f = ch7218_like();
    f.set(DP_CEC_TUNNELING_CAPABILITY, 0);
    let p = probe(&mut f, false).unwrap();
    assert!(!p.cec_capable());
    assert_eq!(f.reads, [(DP_CEC_TUNNELING_CAPABILITY, 1)]);
}

#[test]
fn probe_full_reads_caps_and_ident_without_tunneling() {
    // the daemon's `probe` command shows every display
    let mut f = ch7218_like();
    f.set(DP_CEC_TUNNELING_CAPABILITY, 0);
    let p = probe(&mut f, true).unwrap();
    assert!(!p.cec_capable() && p.hdmi_branch());
    assert_eq!(p.caps[..], f.mem[..DP_RECEIVER_CAP_SIZE]);
    assert_eq!(&p.ident, b"\x00\x1c\xf87218\0\0\x10\x01\x02");
    assert!(f.writes.is_empty());
}

#[test]
fn probe_errors() {
    // CEC capability unreadable: fail
    let mut f = ch7218_like();
    f.script(&[NACK]);
    assert_eq!(errno(probe(&mut f, false)), EIO);
    // caps unreadable: fail
    let mut f = ch7218_like();
    f.script(&[ACK_ALL, NACK]);
    assert_eq!(errno(probe(&mut f, false)), EIO);
    // port and ident are best effort
    let mut f = ch7218_like();
    f.script(&[ACK_ALL, ACK_ALL, NACK, NACK]);
    let p = probe(&mut f, false).unwrap();
    assert_eq!((p.ds_port0, p.ident), (0, [0; DP_DEVICE_ID_LEN]));
    assert!(p.cec_capable());
}

// The pump's read (`service`, review E1c).

const MASK: u32 = DP_CEC_LOGICAL_ADDRESS_MASK;

/// An adapter armed as `on()` asks: tunneling on, LA 4.
fn armed() -> Fake {
    let mut f = Fake::zeroed();
    f.set(CTL, 0x01);
    f.set(MASK, 0x10);
    f.set(MASK + 1, 0x80);
    f
}

fn on() -> Control {
    control(true, false, 1 << 4)
}

#[test]
fn service_check_is_one_block_read_when_nothing_is_pending() {
    let mut f = armed();
    let mut blk = BlockReads::default();
    let s = service(&mut f, &mut blk, &on(), true).unwrap();
    assert_eq!((s.ev.any(), s.rearmed, s.block_off), (false, false, None));
    assert_eq!(f.reads, [(CTL, 15)]);
    assert!(f.writes.is_empty());
}

#[test]
fn service_between_checks_reads_irq_flags_alone() {
    let mut f = armed();
    f.set(CTL, 0); // lost state is not looked at without a check
    let s = service(&mut f, &mut BlockReads::default(), &on(), false).unwrap();
    assert!(!s.rearmed);
    assert_eq!(f.reads, [(FLAGS, 1)]);
    assert!(f.writes.is_empty());
}

#[test]
fn service_rx_rereads_info_after_the_block_then_the_buffer() {
    let mut f = armed();
    f.set(FLAGS, DP_CEC_RX_MESSAGE_INFO_VALID);
    f.set(DP_CEC_RX_MESSAGE_INFO, DP_CEC_RX_MESSAGE_ENDED | 1);
    f.set(DP_CEC_RX_MESSAGE_BUFFER, 0x04);
    f.set(DP_CEC_RX_MESSAGE_BUFFER + 1, 0x90);
    let s = service(&mut f, &mut BlockReads::default(), &on(), true).unwrap();
    assert_eq!(s.ev.rx(), Some(&[0x04, 0x90][..]));
    assert_eq!(f.reads, [(CTL, 15), (DP_CEC_RX_MESSAGE_INFO, 1), (DP_CEC_RX_MESSAGE_BUFFER, 2)]);
    assert_eq!(f.writes, [(FLAGS, vec![DP_CEC_RX_MESSAGE_INFO_VALID])]);
}

#[test]
fn service_tx_results_from_the_block() {
    let cases = [
        (DP_CEC_TX_MESSAGE_SENT, TxResult::Ok),
        (DP_CEC_TX_ADDRESS_NACK_ERROR, TxResult::Nack),
        (DP_CEC_TX_LINE_ERROR, TxResult::Error),
    ];
    for (flags, want) in cases {
        let mut f = armed();
        f.set(FLAGS, flags);
        let s = service(&mut f, &mut BlockReads::default(), &on(), true).unwrap();
        assert_eq!(s.ev.tx, want, "flags 0x{flags:02x}");
        assert_eq!(f.writes, [(FLAGS, vec![flags])]);
        assert_eq!(f.at(FLAGS), 0);
    }
}

#[test]
fn service_rearms_lost_state_control_then_mask() {
    // control lost (adapter reset): confirmed by single reads, then control
    // and mask rewritten in F13 order
    let mut f = armed();
    f.set(CTL, 0);
    f.set(MASK, 0);
    let s = service(&mut f, &mut BlockReads::default(), &on(), true).unwrap();
    assert!(s.rearmed && s.block_off.is_none());
    assert_eq!(f.reads, [(CTL, 15), (CTL, 1), (MASK, 2)]);
    assert_eq!(f.writes, [(CTL, vec![0x01]), (MASK, vec![0x10, 0x80])]);
    // mask without the broadcast bit (F11): the mask alone
    let mut f = armed();
    f.set(MASK + 1, 0x00);
    let s = service(&mut f, &mut BlockReads::default(), &on(), true).unwrap();
    assert!(s.rearmed);
    assert_eq!(f.writes, [(MASK, vec![0x10, 0x80])]);
    // reserved control bits are no mismatch
    let mut f = armed();
    f.set(CTL, 0x81);
    let s = service(&mut f, &mut BlockReads::default(), &on(), true).unwrap();
    assert!(!s.rearmed && f.writes.is_empty());
}

#[test]
fn service_block_zeros_switch_to_single_reads_without_rewriting() {
    // The adapter serves the mask only to short reads: the block shows it lost.
    let mut f = armed();
    f.zeros_in_long_reads = MASK..MASK + 2;
    let mut blk = BlockReads::default();
    let s = service(&mut f, &mut blk, &on(), true).unwrap();
    assert_eq!((s.rearmed, s.block_off), (false, Some(BlockOff::Inconsistent)));
    assert!(f.writes.is_empty());
    // from now on: IRQ_FLAGS, then control and mask
    f.reads.clear();
    let s = service(&mut f, &mut blk, &on(), true).unwrap();
    assert_eq!((s.rearmed, s.block_off), (false, None));
    assert_eq!(f.reads, [(FLAGS, 1), (CTL, 1), (MASK, 2)]);
    assert!(f.writes.is_empty());
}

#[test]
fn service_block_nack_falls_back_after_two_checks() {
    let mut f = armed();
    let mut blk = BlockReads::default();
    f.set(FLAGS, DP_CEC_TX_MESSAGE_SENT);
    f.script(&[NACK]);
    // the check still happens, with single reads
    let s = service(&mut f, &mut blk, &on(), true).unwrap();
    assert_eq!((s.ev.tx, s.block_off), (TxResult::Ok, None));
    assert_eq!(f.reads, [(CTL, 15), (FLAGS, 1), (CTL, 1), (MASK, 2)]);
    // a block read that works resets the count
    f.script(&[ACK_ALL]);
    assert_eq!(service(&mut f, &mut blk, &on(), true).unwrap().block_off, None);
    f.script(&[NACK]);
    assert_eq!(service(&mut f, &mut blk, &on(), true).unwrap().block_off, None);
    f.script(&[NACK]);
    assert_eq!(service(&mut f, &mut blk, &on(), true).unwrap().block_off, Some(BlockOff::Refused));
    f.reads.clear();
    service(&mut f, &mut blk, &on(), true).unwrap();
    assert_eq!(f.reads, [(FLAGS, 1), (CTL, 1), (MASK, 2)]);
}

#[test]
fn service_link_down_never_disables_block_reads() {
    // HPD bounce (F45/F61): single reads fail too
    let mut f = armed();
    let mut blk = BlockReads::default();
    for _ in 0..3 {
        f.script(&[NACK, NACK]);
        assert_eq!(errno(service(&mut f, &mut blk, &on(), true)), EIO);
    }
    // DEFER/timeouts exhausted in both reads: not counted either
    f.script(&[DEFER; 2 * (MAX_RETRIES as usize + 1)]);
    assert_eq!(errno(service(&mut f, &mut blk, &on(), true)), ETIMEDOUT);
    f.script(&[TIMEOUT; 2 * MAX_REPLY_TIMEOUTS as usize]);
    assert_eq!(errno(service(&mut f, &mut blk, &on(), true)), ETIMEDOUT);
    // one real refusal is not enough
    f.script(&[NACK]);
    assert_eq!(service(&mut f, &mut blk, &on(), true).unwrap().block_off, None);
    f.reads.clear();
    service(&mut f, &mut blk, &on(), true).unwrap();
    assert_eq!(f.reads, [(CTL, 15)]);
}

#[test]
fn service_block_timeouts_fall_back_after_two_checks() {
    // the block read DEFERs to exhaustion while single-register reads work
    let mut f = armed();
    let mut blk = BlockReads::default();
    f.set(FLAGS, DP_CEC_TX_MESSAGE_SENT);
    f.script(&[DEFER; MAX_RETRIES as usize + 1]);
    // the check still happens, with single reads
    let s = service(&mut f, &mut blk, &on(), true).unwrap();
    assert_eq!((s.ev.tx, s.block_off), (TxResult::Ok, None));
    assert_eq!(&f.reads[f.reads.len() - 3..], [(FLAGS, 1), (CTL, 1), (MASK, 2)]);
    // reply TIMEOUTs count the same
    f.script(&[TIMEOUT; MAX_REPLY_TIMEOUTS as usize]);
    assert_eq!(service(&mut f, &mut blk, &on(), true).unwrap().block_off, Some(BlockOff::Refused));
    f.reads.clear();
    service(&mut f, &mut blk, &on(), true).unwrap();
    assert_eq!(f.reads, [(FLAGS, 1), (CTL, 1), (MASK, 2)]);
}

#[test]
fn service_dead_link_fails_in_three_plus_three_attempts() {
    // a silent sink: the block read and the IRQ_FLAGS read each stop at the
    // reply-TIMEOUT cap, and the failure is not counted as a refusal
    let mut f = armed();
    let mut blk = BlockReads::default();
    for _ in 0..3 {
        f.calls = 0;
        f.script(&[TIMEOUT; 64]);
        assert_eq!(errno(service(&mut f, &mut blk, &on(), true)), ETIMEDOUT);
        assert_eq!(f.calls, 2 * MAX_REPLY_TIMEOUTS);
    }
    f.script(&[]);
    f.reads.clear();
    service(&mut f, &mut blk, &on(), true).unwrap();
    assert_eq!(f.reads, [(CTL, 15)]);
}
