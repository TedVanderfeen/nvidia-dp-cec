// SPDX-License-Identifier: MIT
//! AUX chunking, partial replies, DEFER/timeout retries and the rule-1 write
//! window (`shared/aux.rs`) against the fake DPCD.

use crate::fake::*;
use crate::shared::aux::*;
use crate::shared::rm::abi::{NV_ERR_TIMEOUT, NV_ERR_TIMEOUT_RETRY};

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
    assert_eq!(read(&mut f, 0x3000, &mut buf), Err(AuxError::Io));
    assert_eq!(f.calls, 1);
}

#[test]
fn endless_defer_gives_up() {
    let mut f = Fake::patterned();
    f.script(&[DEFER; 64]);
    let mut buf = [0u8; 1];
    assert_eq!(read(&mut f, 0x3000, &mut buf), Err(AuxError::TimedOut));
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
    assert_eq!(read(&mut f, 0x3004, &mut buf), Err(AuxError::Io));
    assert_eq!(f.calls, MAX_RM_RETRIES + 1);
}

#[test]
fn other_rm_errors_fail_immediately() {
    // NV_ERR_INSUFFICIENT_PERMISSIONS (not root)
    let mut f = Fake::patterned();
    f.script(&[rm(0x1b, 0)]);
    let mut buf = [0u8; 1];
    assert_eq!(read(&mut f, 0x3004, &mut buf), Err(AuxError::Io));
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
    assert_eq!(AuxError::Io.to_errno(), -5);
    assert_eq!(AuxError::TimedOut.to_errno(), -110);
    assert_eq!(AuxError::Inval.to_errno(), -22);
}
