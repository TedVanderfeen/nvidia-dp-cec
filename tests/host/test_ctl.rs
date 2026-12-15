// SPDX-License-Identifier: MIT
//! The helper backend's control-device protocol, against the behaviour of the
//! C module at commit 66794f5 (kmod/nvidia-dp-cec.c).

use crate::logic::ctl::*;
use crate::shared::uapi::*;

fn req(id: u32) -> NvdpcecRequest {
    request(NVDPCEC_REQ_ENABLE, id, 1)
}

#[test]
fn queue_refuses_requests_without_a_helper() {
    let mut q = RequestQueue::new();
    assert_eq!(q.push(&req(1)), Err(QueueError::NoHelper));
    assert_eq!(QueueError::NoHelper.to_errno(), -19);
    q.open();
    q.push(&req(1)).unwrap();
    q.close();
    assert_eq!(q.len(), 0, "unread requests are dropped on close");
    assert_eq!(q.push(&req(2)), Err(QueueError::NoHelper));
}

#[test]
fn queue_holds_64_requests_in_order_across_wraparound() {
    let mut q = RequestQueue::new();
    q.open();
    let mut out = [NvdpcecRequest::default(); 8];
    // Move the head off zero so the ring wraps.
    for id in 0..5 {
        q.push(&req(id)).unwrap();
    }
    assert_eq!(q.pop(&mut out), 5);
    for id in 100..100 + QUEUE_LEN as u32 {
        q.push(&req(id)).unwrap();
    }
    assert_eq!(q.push(&req(999)), Err(QueueError::Full));
    assert_eq!(QueueError::Full.to_errno(), -16);
    let mut next = 100;
    while q.len() > 0 {
        let n = q.pop(&mut out[..3]);
        for r in &out[..n] {
            assert_eq!(r.id, next);
            next += 1;
        }
    }
    assert_eq!(next, 100 + QUEUE_LEN as u32);
    assert_eq!(q.pop(&mut out), 0);
}

#[test]
fn reopening_starts_empty() {
    let mut q = RequestQueue::new();
    q.open();
    q.push(&req(1)).unwrap();
    q.open();
    assert_eq!(q.len(), 0);
}

#[test]
fn transmit_records_carry_the_message_and_attempts() {
    let r = transmit(7, 5, &[0x40, 0x04]).unwrap();
    assert_eq!((r.type_, r.id, r.attempts, r.len), (NVDPCEC_REQ_TRANSMIT, 7, 5, 2));
    assert_eq!(&r.msg[..2], &[0x40, 0x04]);
    assert!(transmit(7, 1, &[]).is_none());
    assert!(transmit(7, 1, &[0; 17]).is_none());
    assert!(transmit(7, 1, &[0; 16]).is_some());
}

#[test]
fn replay_restores_enable_then_monitor_then_mask_with_broadcast() {
    let r = replay(3, true, false, 0x0010);
    assert_eq!(r.map(|r| (r.type_, r.id, r.value)), [
        (NVDPCEC_REQ_ENABLE, 3, 1),
        (NVDPCEC_REQ_MONITOR_ALL, 3, 0),
        (NVDPCEC_REQ_LOG_ADDR_MASK, 3, 0x8010),
    ]);
}

fn add_record(key: &[u8], name: &[u8]) -> NvdpcecAdapterAdd {
    let mut a = NvdpcecAdapterAdd {
        key: [0; 64],
        name: [0; 32],
        caps: 0,
        flags: 0,
        drm_card_no: 0,
        drm_connector_id: 0,
        pci_domain: 0,
        pci_bus: 0,
        pci_devfn: 0,
        id: 0,
    };
    a.key[..key.len()].copy_from_slice(key);
    a.name[..name.len()].copy_from_slice(name);
    a
}

#[test]
fn add_key_is_terminated_in_place_and_must_not_be_empty() {
    let mut a = add_record(b"0000:01:00.0/dp-0x00000200", b"");
    assert_eq!(add_key(&mut a), Some(&b"0000:01:00.0/dp-0x00000200"[..]));
    assert!(key_eq(&a.key, b"0000:01:00.0/dp-0x00000200"));
    assert!(!key_eq(&a.key, b"0000:01:00.0/dp-0x00000800"));

    let mut full = add_record(&[b'k'; 64], b"");
    assert_eq!(add_key(&mut full).map(<[u8]>::len), Some(63));
    assert_eq!(full.key[63], 0);

    let mut empty = add_record(b"", b"x");
    assert_eq!(add_key(&mut empty), None);
}

#[test]
fn add_name_defaults_to_the_device_name_and_stays_terminated() {
    let name = add_name(&add_record(b"k", b"NVIDIA DP-1"));
    assert_eq!(&name[..12], b"NVIDIA DP-1\0");
    let dflt = add_name(&add_record(b"k", b""));
    assert_eq!(&dflt[..14], b"nvidia-dp-cec\0");
    let long = add_name(&add_record(b"k", &[b'n'; 32]));
    assert_eq!(long[31], 0);
}

#[test]
fn events_are_interpreted_like_the_c_module() {
    let mut ev = NvdpcecEvent { type_: NVDPCEC_EVT_RX, len: 2, ..NvdpcecEvent::default() };
    ev.msg[..2].copy_from_slice(&[0x04, 0x36]);
    assert_eq!(event(&ev), Event::Rx(&[0x04, 0x36]));
    ev.len = 0;
    assert_eq!(event(&ev), Event::Ignored);
    ev.len = 17;
    assert_eq!(event(&ev), Event::Ignored);
    let tx = NvdpcecEvent { type_: NVDPCEC_EVT_TX_DONE, status: NVDPCEC_TX_NACK, ..NvdpcecEvent::default() };
    assert_eq!(event(&tx), Event::TxDone(NVDPCEC_TX_NACK));
    let unknown = NvdpcecEvent { type_: 9, ..NvdpcecEvent::default() };
    assert_eq!(event(&unknown), Event::Ignored);
}
