// SPDX-License-Identifier: GPL-2.0 OR MIT

//! The helper backend's control-device protocol (`include/uapi`, v1), ported
//! from the C module at commit 66794f5 (`kmod/nvidia-dp-cec.c`): the request
//! queue the helper reads, the records the CEC callbacks queue, the replay for
//! a restarted helper, and how ADD_ADAPTER and event records are interpreted.
//! Locking, CEC adapters and the device itself are the kernel side's.

use crate::shared::tunnel::CEC_LOG_ADDR_BROADCAST;
use crate::shared::uapi::*;

/// Requests the module queues for the helper before the queue is full.
pub(crate) const QUEUE_LEN: usize = 64;

/// Why a request could not be queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QueueError {
    /// No helper has the control device open (`-ENODEV`).
    NoHelper,
    /// [`QUEUE_LEN`] requests are waiting (`-EBUSY`).
    Full,
}

impl QueueError {
    /// The errno the CEC callbacks return.
    pub(crate) const fn to_errno(self) -> i32 {
        match self {
            QueueError::NoHelper => -19, // ENODEV
            QueueError::Full => -16,     // EBUSY
        }
    }
}

/// Ring of requests (framework → helper).
pub(crate) struct RequestQueue {
    buf: [NvdpcecRequest; QUEUE_LEN],
    head: usize,
    count: usize,
    helper_present: bool,
}

impl RequestQueue {
    /// Empty, no helper.
    pub(crate) const fn new() -> Self {
        const EMPTY: NvdpcecRequest =
            NvdpcecRequest { type_: 0, id: 0, value: 0, attempts: 0, len: 0, msg: [0; NVDPCEC_MAX_MSG], reserved: [0; 2] };
        RequestQueue { buf: [EMPTY; QUEUE_LEN], head: 0, count: 0, helper_present: false }
    }

    /// A helper opened the device: start empty and accept requests.
    pub(crate) fn open(&mut self) {
        self.head = 0;
        self.count = 0;
        self.helper_present = true;
    }

    /// The helper closed the device: drop what it did not read, refuse new requests.
    pub(crate) fn close(&mut self) {
        self.helper_present = false;
        self.count = 0;
    }

    /// Requests waiting to be read.
    pub(crate) fn len(&self) -> usize {
        self.count
    }

    pub(crate) fn push(&mut self, req: &NvdpcecRequest) -> Result<(), QueueError> {
        if !self.helper_present {
            return Err(QueueError::NoHelper);
        }
        if self.count == QUEUE_LEN {
            return Err(QueueError::Full);
        }
        self.buf[(self.head + self.count) % QUEUE_LEN] = *req;
        self.count += 1;
        Ok(())
    }

    /// Moves the oldest requests into `out`, as many as fit; returns how many.
    pub(crate) fn pop(&mut self, out: &mut [NvdpcecRequest]) -> usize {
        let n = out.len().min(self.count);
        for slot in &mut out[..n] {
            *slot = self.buf[self.head];
            self.head = (self.head + 1) % QUEUE_LEN;
        }
        self.count -= n;
        n
    }
}

/// ENABLE, MONITOR_ALL or LOG_ADDR_MASK for adapter `id`.
pub(crate) fn request(type_: u32, id: u32, value: u32) -> NvdpcecRequest {
    NvdpcecRequest { type_, id, value, ..NvdpcecRequest::default() }
}

/// TRANSMIT of `msg` (1..=16 bytes; `None` otherwise) with the framework's
/// attempt count.
pub(crate) fn transmit(id: u32, attempts: u8, msg: &[u8]) -> Option<NvdpcecRequest> {
    if msg.is_empty() || msg.len() > NVDPCEC_MAX_MSG {
        return None;
    }
    let mut req = NvdpcecRequest { type_: NVDPCEC_REQ_TRANSMIT, id, attempts, len: msg.len() as u8, ..NvdpcecRequest::default() };
    req.msg[..msg.len()].copy_from_slice(msg);
    Some(req)
}

/// What the framework last asked of an adapter, replayed to a restarted
/// helper that re-adds it (enable before logical addresses, as the framework
/// orders them; the mask keeps the broadcast bit, F11).
pub(crate) fn replay(id: u32, enabled: bool, monitor_all: bool, mask: u16) -> [NvdpcecRequest; 3] {
    [
        request(NVDPCEC_REQ_ENABLE, id, u32::from(enabled)),
        request(NVDPCEC_REQ_MONITOR_ALL, id, u32::from(monitor_all)),
        request(NVDPCEC_REQ_LOG_ADDR_MASK, id, u32::from(mask | 1 << CEC_LOG_ADDR_BROADCAST)),
    ]
}

/// The key of an ADD_ADAPTER record: NUL-terminates `key` in place and
/// returns it without the NUL, or `None` if it is empty (`-EINVAL`).
pub(crate) fn add_key(add: &mut NvdpcecAdapterAdd) -> Option<&[u8]> {
    let last = add.key.len() - 1;
    add.key[last] = 0;
    let end = add.key.iter().position(|&b| b == 0).unwrap_or(last);
    (end > 0).then(|| &add.key[..end])
}

/// Whether a stored key (NUL-terminated) equals `key` (without NUL).
pub(crate) fn key_eq(stored: &[u8], key: &[u8]) -> bool {
    let end = stored.iter().position(|&b| b == 0).unwrap_or(stored.len());
    &stored[..end] == key
}

/// The CEC adapter name of an ADD_ADAPTER record, NUL-terminated:
/// the helper's name, or [`NVDPCEC_DEVICE_NAME`] if it gave none.
pub(crate) fn add_name(add: &NvdpcecAdapterAdd) -> [u8; 32] {
    let mut name = [0u8; 32];
    let end = add.name.iter().position(|&b| b == 0).unwrap_or(add.name.len()).min(name.len() - 1);
    let src = if end == 0 { NVDPCEC_DEVICE_NAME.as_bytes() } else { &add.name[..end] };
    name[..src.len()].copy_from_slice(src);
    name
}

/// An event record (helper → framework), interpreted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event<'a> {
    /// A received message, 1..=16 bytes.
    Rx(&'a [u8]),
    /// Result of the pending transmit (`enum nvdpcec_tx_status`).
    TxDone(u32),
    /// Unknown type or bad length: ignored, as the C module did.
    Ignored,
}

pub(crate) fn event(ev: &NvdpcecEvent) -> Event<'_> {
    match ev.type_ {
        NVDPCEC_EVT_RX if (1..=NVDPCEC_MAX_MSG).contains(&usize::from(ev.len)) => {
            Event::Rx(&ev.msg[..usize::from(ev.len)])
        }
        NVDPCEC_EVT_TX_DONE => Event::TxDone(ev.status),
        _ => Event::Ignored,
    }
}
