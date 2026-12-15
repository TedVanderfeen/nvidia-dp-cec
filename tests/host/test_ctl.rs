// SPDX-License-Identifier: MIT
//! The userspace GPU access's control-device protocol (uapi v2); the queue and
//! event rules against the behaviour of the C module at commit 66794f5
//! (kmod/nvidia-dp-cec.c).

use crate::logic::ctl::*;
use crate::shared::host::PciAddr;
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

#[test]
fn release_of_an_old_id_is_read_before_any_request_for_its_successor() {
    // A re-registration queues RELEASE{old} before the new adapter exists, so the
    // helper forgets (and idles) the old id before ENABLE{new} reaches it.
    let mut q = RequestQueue::new();
    q.open();
    q.push(&release(4, true)).unwrap();
    q.push(&request(NVDPCEC_REQ_ENABLE, 5, 1)).unwrap();
    let mut out = [NvdpcecRequest::default(); 8];
    assert_eq!(q.pop(&mut out), 2);
    assert_eq!(
        out[..2].iter().map(|r| (r.type_, r.id, r.value)).collect::<Vec<_>>(),
        [(NVDPCEC_REQ_RELEASE, 4, 1), (NVDPCEC_REQ_ENABLE, 5, 1)]
    );
    assert_eq!(release(4, false).value, 0);
}

fn display_record() -> NvdpcecDisplay {
    NvdpcecDisplay {
        pci_domain: 0,
        pci_bus: 1,
        pci_devfn: 0,
        display_id: 0x200,
        cec_cap: 0x07,
        dpcd_rev: 0x14,
        hdmi_branch: 1,
        reserved0: 0,
        ident: *b"\x00\x1c\xf8LSPCON\x01\x02\x03",
        edid_ptr: 0,
        edid_len: 256,
        id: 99,
    }
}

#[test]
fn display_records_become_the_facts_the_registry_takes() {
    let f = display(&display_record()).unwrap();
    assert_eq!(f.pci, PciAddr { domain: 0, bus: 1, devfn: 0 });
    assert_eq!((f.display_id, f.cec_cap, f.dpcd_rev, f.hdmi_branch), (0x200, 0x07, 0x14, true));
    assert_eq!(&f.ident, b"\x00\x1c\xf8LSPCON\x01\x02\x03");
    let sink = display(&NvdpcecDisplay { hdmi_branch: 0, edid_len: 0, ..display_record() }).unwrap();
    assert!(!sink.hdmi_branch);
    let max = NvdpcecDisplay { edid_len: NVDPCEC_EDID_MAX as u32, ..display_record() };
    assert!(display(&max).is_some());
}

#[test]
fn invalid_display_records_are_refused() {
    let bad = [
        NvdpcecDisplay { display_id: 0, ..display_record() },
        NvdpcecDisplay { display_id: 0x300, ..display_record() },
        NvdpcecDisplay { cec_cap: 0x06, ..display_record() },
        NvdpcecDisplay { edid_len: NVDPCEC_EDID_MAX as u32 + 1, ..display_record() },
        NvdpcecDisplay { reserved0: 1, ..display_record() },
    ];
    for d in &bad {
        assert_eq!(display(d), None, "{d:?}");
    }
}

#[test]
fn scan_done_records_need_reserved_zero() {
    assert!(scan_done(&NvdpcecScanDone { rescan_ms: 7, reserved: 0 }));
    assert!(!scan_done(&NvdpcecScanDone { rescan_ms: 0, reserved: 1 }));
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
