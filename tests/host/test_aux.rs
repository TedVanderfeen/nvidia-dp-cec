// SPDX-License-Identifier: MIT
//! AUX chunking, partial replies, DEFER/timeout retries and the rule-1 write
//! window (`shared/aux.rs`) against the fake DPCD.

use crate::fake::*;
use crate::shared::aux::*;
use crate::shared::rm::abi::{
    NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER, NV0073_CTRL_DP_AUXCH_REPLYTYPE_NACK, NV0073_CTRL_DP_AUXCH_REPLYTYPE_TIMEOUT,
    NV_ERR_TIMEOUT, NV_ERR_TIMEOUT_RETRY, NV_OK,
};

/// A reply TIMEOUT: the sink did not answer within the AUX timeout.
const TIMEOUT: Step = Step { status: NV_OK, reply_type: NV0073_CTRL_DP_AUXCH_REPLYTYPE_TIMEOUT, done: Some(0), retry_ms: 0 };

const fn reply(reply_type: u32) -> AuxFault {
    AuxFault { status: NV_OK, reply_type }
}

const fn rm_status(status: u32) -> AuxFault {
    AuxFault { status, reply_type: 0 }
}

/// The diagnostics of a transfer that failed with the same fault throughout.
const fn diag(fault: AuxFault, attempts: u32, rm_retries: u32, slept_us: u32) -> AuxDiag {
    AuxDiag { first: fault, last: fault, attempts, rm_retries, slept_us }
}

#[test]
fn long_reads_are_split_in_order() {
    let mut f = Fake::patterned();
    let mut buf = [0u8; 20];
    assert_eq!(read(&mut f, 0x3000, &mut buf), Ok(()));
    assert_eq!(buf[..], f.mem[0x3000..0x3014]);
    assert_eq!(f.lens, [16, 4]);
}

#[test]
fn defer_is_retried_after_a_short_sleep() {
    let mut f = Fake::patterned();
    f.script(&[DEFER, DEFER, ACK_ALL]);
    let mut buf = [0u8; 4];
    assert_eq!(read(&mut f, 0x10, &mut buf), Ok(()));
    assert_eq!(buf[..], f.mem[0x10..0x14]);
    assert_eq!(f.calls, 3);
    assert_eq!(f.slept_us, 2 * u64::from(RETRY_SLEEP_US));
}

#[test]
fn short_ack_continues_where_the_sink_stopped() {
    let mut f = Fake::patterned();
    f.script(&[ack(3)]);
    let mut buf = [0u8; 10];
    assert_eq!(read(&mut f, 0x100, &mut buf), Ok(()));
    assert_eq!(buf[..], f.mem[0x100..0x10a]);
    assert_eq!(f.lens, [10, 7]);
}

#[test]
fn ack_without_data_is_a_retry() {
    let mut f = Fake::patterned();
    f.script(&[ack(0), ACK_ALL]);
    let mut buf = [0u8; 2];
    assert_eq!(read(&mut f, 0x100, &mut buf), Ok(()));
    assert_eq!(f.calls, 2);
    assert_eq!(f.slept_us, u64::from(RETRY_SLEEP_US));
}

#[test]
fn nack_fails_immediately() {
    let mut f = Fake::patterned();
    f.script(&[NACK]);
    let mut buf = [0u8; 1];
    let nack = reply(NV0073_CTRL_DP_AUXCH_REPLYTYPE_NACK);
    assert_eq!(read(&mut f, 0x3000, &mut buf), Err(AuxError::Io(diag(nack, 1, 0, 0))));
    assert_eq!(f.calls, 1);
}

#[test]
fn nack_after_defers_is_final_and_reports_both() {
    let mut f = Fake::patterned();
    f.script(&[DEFER, DEFER, NACK]);
    let mut buf = [0u8; 1];
    let want = AuxDiag {
        first: reply(NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER),
        last: reply(NV0073_CTRL_DP_AUXCH_REPLYTYPE_NACK),
        attempts: 3,
        rm_retries: 0,
        slept_us: 2 * RETRY_SLEEP_US,
    };
    assert_eq!(read(&mut f, 0x3000, &mut buf), Err(AuxError::Io(want)));
    assert_eq!(f.calls, 3);
}

#[test]
fn endless_defer_gives_up() {
    let mut f = Fake::patterned();
    f.script(&[DEFER; 64]);
    let mut buf = [0u8; 1];
    let defer = reply(NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER);
    let want = diag(defer, MAX_RETRIES + 1, 0, MAX_RETRIES * RETRY_SLEEP_US);
    assert_eq!(read(&mut f, 0x3000, &mut buf), Err(AuxError::TimedOut(want)));
    assert_eq!(f.calls, MAX_RETRIES + 1);
}

#[test]
fn reply_timeouts_give_up_after_three_attempts() {
    // a silent or vanished sink (DP 1.4 §2.8.2)
    let mut f = Fake::patterned();
    f.script(&[TIMEOUT; 64]);
    let mut buf = [0u8; 1];
    let timeout = reply(NV0073_CTRL_DP_AUXCH_REPLYTYPE_TIMEOUT);
    let want = diag(timeout, MAX_REPLY_TIMEOUTS, 0, 2 * RETRY_SLEEP_US);
    assert_eq!(read(&mut f, 0x3000, &mut buf), Err(AuxError::TimedOut(want)));
    assert_eq!(f.calls, 3);
    assert_eq!(f.slept_us, 2 * u64::from(RETRY_SLEEP_US));
}

#[test]
fn fewer_reply_timeouts_are_retried() {
    let mut f = Fake::patterned();
    f.script(&[TIMEOUT, TIMEOUT, ACK_ALL]);
    let mut buf = [0u8; 1];
    assert_eq!(read(&mut f, 0x3000, &mut buf), Ok(()));
    assert_eq!(f.calls, 3);
}

#[test]
fn reply_timeout_count_resets_after_progress() {
    let mut f = Fake::patterned();
    f.script(&[TIMEOUT, TIMEOUT, ack(16), TIMEOUT, TIMEOUT, ACK_ALL]);
    let mut buf = [0u8; 20];
    assert_eq!(read(&mut f, 0, &mut buf), Ok(()));
    assert_eq!(buf[..], f.mem[..20]);
}

#[test]
fn reply_timeouts_after_a_defer_use_the_defer_budget() {
    // the sink is alive but busy
    let mut f = Fake::patterned();
    let mut s = vec![DEFER];
    s.extend([TIMEOUT; MAX_RETRIES as usize - 1]);
    s.push(ACK_ALL);
    f.script(&s);
    let mut buf = [0u8; 1];
    assert_eq!(read(&mut f, 0x3000, &mut buf), Ok(()));
    assert_eq!(f.calls, MAX_RETRIES + 1);

    let mut f = Fake::patterned();
    let mut s = vec![DEFER];
    s.extend([TIMEOUT; 64]);
    f.script(&s);
    let want = AuxDiag {
        first: reply(NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER),
        last: reply(NV0073_CTRL_DP_AUXCH_REPLYTYPE_TIMEOUT),
        attempts: MAX_RETRIES + 1,
        rm_retries: 0,
        slept_us: MAX_RETRIES * RETRY_SLEEP_US,
    };
    assert_eq!(read(&mut f, 0x3000, &mut buf), Err(AuxError::TimedOut(want)));
    assert_eq!(f.calls, MAX_RETRIES + 1);
}

#[test]
fn rm_timeout_statuses_use_the_defer_budget() {
    let mut f = Fake::patterned();
    f.script(&[rm(NV_ERR_TIMEOUT, 0); 64]);
    let mut buf = [0u8; 1];
    let want = diag(rm_status(NV_ERR_TIMEOUT), MAX_RETRIES + 1, 0, MAX_RETRIES * RETRY_SLEEP_US);
    assert_eq!(read(&mut f, 0x3004, &mut buf), Err(AuxError::TimedOut(want)));
    assert_eq!(f.calls, MAX_RETRIES + 1);
}

#[test]
fn retry_budget_resets_after_progress() {
    let mut f = Fake::patterned();
    let mut s = vec![DEFER; MAX_RETRIES as usize];
    s.push(ack(16));
    s.extend([DEFER; MAX_RETRIES as usize]);
    f.script(&s);
    let mut buf = [0u8; 20];
    assert_eq!(read(&mut f, 0, &mut buf), Ok(()));
    assert_eq!(buf[..], f.mem[..20]);
}

#[test]
fn rm_timeout_statuses_are_retried_like_defer() {
    let mut f = Fake::patterned();
    f.script(&[rm(NV_ERR_TIMEOUT, 0), rm(NV_ERR_TIMEOUT_RETRY, 0), ACK_ALL]);
    let mut buf = [0u8; 1];
    assert_eq!(read(&mut f, 0x3004, &mut buf), Ok(()));
    assert_eq!(f.calls, 3);
}

#[test]
fn rm_retry_hint_waits_capped() {
    let mut f = Fake::patterned();
    f.script(&[rm(0x1f, 500), ACK_ALL]);
    let mut buf = [0u8; 1];
    assert_eq!(read(&mut f, 0x3004, &mut buf), Ok(()));
    assert_eq!(f.slept_us, 1000 * u64::from(MAX_RM_RETRY_MS));
}

#[test]
fn rm_timeout_with_a_retry_hint_waits_the_hint() {
    let mut f = Fake::patterned();
    f.script(&[rm(NV_ERR_TIMEOUT_RETRY, 3), ACK_ALL]);
    let mut buf = [0u8; 1];
    assert_eq!(read(&mut f, 0x3004, &mut buf), Ok(()));
    assert_eq!(f.calls, 2);
    assert_eq!(f.slept_us, 3000);
}

#[test]
fn rm_retry_hint_is_honoured_a_few_times() {
    let mut f = Fake::patterned();
    f.script(&[rm(0x1f, 1); 4]);
    let mut buf = [0u8; 1];
    let want = diag(rm_status(0x1f), MAX_RM_RETRIES + 1, MAX_RM_RETRIES, 1000 * MAX_RM_RETRIES);
    assert_eq!(read(&mut f, 0x3004, &mut buf), Err(AuxError::Io(want)));
    assert_eq!(f.calls, MAX_RM_RETRIES + 1);
}

#[test]
fn other_rm_errors_fail_immediately() {
    // NV_ERR_INSUFFICIENT_PERMISSIONS (not root)
    let mut f = Fake::patterned();
    f.script(&[rm(0x1b, 0)]);
    let mut buf = [0u8; 1];
    assert_eq!(read(&mut f, 0x3004, &mut buf), Err(AuxError::Io(diag(rm_status(0x1b), 1, 0, 0))));
    assert_eq!(f.calls, 1);
}

#[test]
fn writes_are_chunked_in_order_after_partial_ack() {
    let mut f = Fake::patterned();
    let buf: [u8; 18] = core::array::from_fn(|i| 0xa0 + i as u8);
    f.script(&[ack(5)]);
    assert_eq!(write(&mut f, 0x3020, &buf), Ok(()));
    assert_eq!(f.mem[0x3020..0x3032], buf[..]);
    assert_eq!(f.lens, [16, 13]);
}

#[test]
fn invalid_ranges_are_rejected_without_bus_traffic() {
    let mut f = Fake::patterned();
    let mut buf = [0u8; 4];
    assert_eq!(read(&mut f, 0x3000, &mut buf[..0]), Err(AuxError::Inval));
    assert_eq!(read(&mut f, 0xffffe, &mut buf), Err(AuxError::Inval));
    assert_eq!(read(&mut f, 0x100000, &mut buf[..1]), Err(AuxError::Inval));
    assert_eq!(f.calls, 0);
}

#[test]
fn writes_outside_the_tunneling_block_are_refused() {
    // AGENTS.md rule 1: e.g. DEVICE_SERVICE_IRQ_VECTOR_ESI1 (F4), link config.
    let mut f = Fake::patterned();
    assert_eq!(write(&mut f, 0x2004, &[0x01]), Err(AuxError::Inval));
    assert_eq!(write(&mut f, 0x00100, &[0x0a]), Err(AuxError::Inval));
    assert_eq!(write(&mut f, 0x2fff, &[0, 0]), Err(AuxError::Inval));
    assert_eq!(write(&mut f, 0x30ff, &[0, 0]), Err(AuxError::Inval));
    assert_eq!(write(&mut f, 0x3100, &[0]), Err(AuxError::Inval));
    assert_eq!(write(&mut f, 0x3000, &[]), Err(AuxError::Inval));
    assert_eq!(f.calls, 0);
    assert_eq!(write(&mut f, 0x30ff, &[0x5a]), Ok(()));
    assert_eq!(write(&mut f, 0x30f0, &[0; 16]), Ok(()));
}

#[test]
fn errors_map_to_the_c_errnos() {
    assert_eq!(AuxError::Io(AuxDiag::default()).to_errno(), -5);
    assert_eq!(AuxError::TimedOut(AuxDiag::default()).to_errno(), -110);
    assert_eq!(AuxError::Inval.to_errno(), -22);
}

fn failure_text(steps: &[Step]) -> String {
    let mut f = Fake::patterned();
    f.script(steps);
    read(&mut f, 0x3004, &mut [0u8; 1]).unwrap_err().to_string()
}

#[test]
fn diagnostics_name_the_rm_status() {
    // NV_ERR_INSUFFICIENT_PERMISSIONS
    assert_eq!(failure_text(&[rm(0x1b, 0)]), "EIO: RM status 0x1b; 1 attempt, 0 RM retry hints, 0.0 ms slept");
}

#[test]
fn diagnostics_name_a_reply_timeout() {
    assert_eq!(failure_text(&[TIMEOUT; 3]), "ETIMEDOUT: reply TIMEOUT; 3 attempts, 0 RM retry hints, 1.0 ms slept");
}

#[test]
fn diagnostics_count_rm_hints_and_their_sleep() {
    assert_eq!(
        failure_text(&[rm(NV_ERR_TIMEOUT_RETRY, 20), NACK]),
        "EIO: first RM status 0x66, last reply NACK; 2 attempts, 1 RM retry hint, 20.0 ms slept"
    );
    assert_eq!(
        failure_text(&[rm(0x1f, 70), rm(0x1f, 70), rm(0x1f, 70), rm(0x1f, 70)]),
        "EIO: RM status 0x1f; 4 attempts, 3 RM retry hints, 150.0 ms slept"
    );
}

#[test]
fn invalid_transfers_have_no_diagnostics() {
    assert_eq!(AuxError::Inval.to_string(), "EINVAL");
}
