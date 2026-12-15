// SPDX-License-Identifier: MIT

//! `/dev/nvidia-dp-cec`, the module's control device, as a uapi v2 client (design §4.4,
//! §4.4.1): [`CtlDevice`] is the helper's [`CecPort`]. A display the scan found is one
//! `NVDPCEC_IOC_DISPLAY`, the end of a scan one `NVDPCEC_IOC_SCAN_DONE`, a received message or a
//! transmit result one 32-byte `struct nvdpcec_event` written; `read()` returns the module's
//! requests.
//!
//! The adapters the module handed out are kept per id with their `(gpu, display_id)` and their
//! [`AdapterIo`]: an entry is added the first time `IOC_DISPLAY` returns an id and removed at
//! `NVDPCEC_REQ_RELEASE` for it. Ids are never reused across a re-registration, so a queued
//! `RELEASE{old}` only ever removes the old entry.

use std::cell::{RefCell, RefMut};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

use crate::shared::aux::AuxError;
use crate::shared::engine::{adapter_release, adapter_request, AdapterId, AdapterIo, CecPort, DisplayFacts, Request};
use crate::shared::host::{Clock, Host, Level};
use crate::shared::rm::session::Session;
use crate::shared::rm::RmClient;
use crate::shared::uapi::{
    NvdpcecDisplay, NvdpcecEvent, NvdpcecHello, NvdpcecRequest, NvdpcecScanDone, NVDPCEC_DEVICE_NAME,
    NVDPCEC_EVT_RX, NVDPCEC_EVT_TX_DONE, NVDPCEC_IOC_DISPLAY, NVDPCEC_IOC_HELLO, NVDPCEC_IOC_SCAN_DONE,
    NVDPCEC_MAX_MSG, NVDPCEC_REQ_ENABLE, NVDPCEC_REQ_LOG_ADDR_MASK, NVDPCEC_REQ_MONITOR_ALL, NVDPCEC_REQ_RELEASE,
    NVDPCEC_REQ_TRANSMIT, NVDPCEC_UAPI_VERSION,
};

/// Request records taken per `read()`.
pub(crate) const READ_BATCH: usize = 8;

/// A module request, decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Req<'a> {
    /// `NVDPCEC_REQ_RELEASE`: the adapter is gone; `idle`: its display is still there.
    Release { idle: bool },
    /// A CEC framework request for [`adapter_request`].
    Cec(Request<'a>),
}

/// Decodes one request record; None for an unknown type or a message longer than
/// `NVDPCEC_MAX_MSG` (the module never sends one).
pub(crate) fn request(r: &NvdpcecRequest) -> Option<Req<'_>> {
    Some(match r.type_ {
        NVDPCEC_REQ_ENABLE => Req::Cec(Request::Enable(r.value != 0)),
        NVDPCEC_REQ_MONITOR_ALL => Req::Cec(Request::MonitorAll(r.value != 0)),
        NVDPCEC_REQ_LOG_ADDR_MASK => Req::Cec(Request::LogAddrMask(r.value as u16)),
        NVDPCEC_REQ_TRANSMIT => {
            Req::Cec(Request::Transmit { attempts: r.attempts, msg: r.msg.get(..usize::from(r.len))? })
        }
        NVDPCEC_REQ_RELEASE => Req::Release { idle: r.value != 0 },
        _ => return None,
    })
}

/// One adapter the module handed out.
struct Adapter {
    id: AdapterId,
    /// Engine GPU index (`Session::gpus()`).
    gpu: usize,
    display_id: u32,
    io: RefCell<AdapterIo>,
}

/// The open control device and the adapters it handed out.
pub(crate) struct CtlDevice {
    file: File,
    adapters: Vec<Adapter>,
}

impl CtlDevice {
    /// Opens `/dev/nvidia-dp-cec` (`O_RDWR | O_CLOEXEC | O_NONBLOCK`) and says
    /// `NVDPCEC_IOC_HELLO` with [`NVDPCEC_UAPI_VERSION`]; failures logged.
    pub(crate) fn open<H: Host>(host: &H) -> Result<Self, ()> {
        let path = format!("/dev/{NVDPCEC_DEVICE_NAME}");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(crate::sys::O_NONBLOCK)
            .open(&path)
            .map_err(|e| {
                host.log(Level::Err, format_args!("{path}: {e} (is nvidia-dp-cec.ko loaded?)"));
            })?;
        let mut hello = NvdpcecHello { version: NVDPCEC_UAPI_VERSION };
        // SAFETY: `NVDPCEC_IOC_HELLO` encodes `struct nvdpcec_hello`, which `hello` is.
        if let Err(e) = unsafe { crate::sys::ioctl_ptr(file.as_raw_fd(), NVDPCEC_IOC_HELLO, &mut hello) } {
            host.log(
                Level::Err,
                format_args!("module rejected interface version {NVDPCEC_UAPI_VERSION}: {e}"),
            );
            return Err(());
        }
        Ok(CtlDevice { file, adapters: Vec::new() })
    }

    /// The device's fd, for `poll()`.
    pub(crate) fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    /// Up to [`READ_BATCH`] queued requests into `buf`; none when the queue is empty (`EAGAIN`).
    pub(crate) fn read_requests<'b>(
        &mut self,
        buf: &'b mut [NvdpcecRequest; READ_BATCH],
    ) -> io::Result<&'b [NvdpcecRequest]> {
        // SAFETY: `NvdpcecRequest` is `repr(C)` of integers only, so any bytes the module writes
        // are a valid value, and the slice covers exactly `buf`.
        let bytes = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), size_of::<[NvdpcecRequest; READ_BATCH]>()) };
        let n = loop {
            match self.file.read(bytes) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break 0,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        };
        Ok(&buf[..n / size_of::<NvdpcecRequest>()])
    }

    fn adapter(&self, id: AdapterId) -> Option<&Adapter> {
        self.adapters.iter().find(|a| a.id == id)
    }

    /// A CEC framework request for adapter `id` ([`adapter_request`]); None: no such adapter.
    pub(crate) fn request<R: RmClient, H: Host>(
        &self,
        s: &Session<R>,
        id: AdapterId,
        req: Request<'_>,
        host: &H,
    ) -> Option<Result<(), AuxError>> {
        let a = self.adapter(id)?;
        Some(adapter_request(s, a.gpu, a.display_id, &mut a.io.borrow_mut(), req, host))
    }

    /// `NVDPCEC_REQ_RELEASE` for `id`: [`adapter_release`], then the id is forgotten.
    pub(crate) fn release<R: RmClient, K: Clock>(&mut self, s: &Session<R>, id: AdapterId, idle: bool, clock: &K) {
        let Some(i) = self.adapters.iter().position(|a| a.id == id) else {
            return;
        };
        let mut a = self.adapters.swap_remove(i);
        adapter_release(s, a.gpu, a.display_id, a.io.get_mut(), idle, clock);
    }

    /// At exit: idles every adapter whose tunnelling is enabled ([`adapter_release`] with
    /// `idle`), sending nothing; the module orphans them when the device closes (D13).
    pub(crate) fn idle_all<R: RmClient, K: Clock>(&mut self, s: &Session<R>, clock: &K) {
        for a in &mut self.adapters {
            adapter_release(s, a.gpu, a.display_id, a.io.get_mut(), true, clock);
        }
    }

    /// Writes one event record.
    fn send(&mut self, ev: &NvdpcecEvent) {
        // SAFETY: `NvdpcecEvent` is `repr(C)` with explicit reserved bytes and no padding (32
        // bytes, asserted in `shared::uapi`): every byte is initialised.
        let bytes = unsafe { std::slice::from_raw_parts((ev as *const NvdpcecEvent).cast::<u8>(), size_of::<NvdpcecEvent>()) };
        match self.file.write(bytes) {
            Ok(n) if n == bytes.len() => {}
            Ok(_) => crate::host::log(Level::Warn, format_args!("event to module failed: short write")),
            Err(e) => crate::host::log(Level::Warn, format_args!("event to module failed: {e}")),
        }
    }
}

impl CecPort for CtlDevice {
    type Io<'a> = RefMut<'a, AdapterIo>;

    fn display_seen(&mut self, _now: u64, gpu: usize, d: &DisplayFacts, edid: &[u8]) -> Option<AdapterId> {
        // `edid` is RM's, at most NVDPCEC_EDID_MAX bytes (`Gpu::edid`).
        let mut rec = NvdpcecDisplay {
            pci_domain: d.pci.domain,
            pci_bus: d.pci.bus,
            pci_devfn: d.pci.devfn,
            display_id: d.display_id,
            cec_cap: d.cec_cap,
            dpcd_rev: d.dpcd_rev,
            hdmi_branch: u8::from(d.hdmi_branch),
            reserved0: 0,
            ident: d.ident,
            edid_ptr: if edid.is_empty() { 0 } else { edid.as_ptr() as u64 },
            edid_len: edid.len() as u32,
            id: 0,
        };
        // SAFETY: `NVDPCEC_IOC_DISPLAY` encodes `struct nvdpcec_display`, which `rec` is; its
        // EDID pointer covers `edid_len` readable bytes for the call.
        if let Err(e) = unsafe { crate::sys::ioctl_ptr(self.fd(), NVDPCEC_IOC_DISPLAY, &mut rec) } {
            crate::host::log(
                Level::Warn,
                format_args!("GPU {} display {:#x}: NVDPCEC_IOC_DISPLAY failed: {e}", d.pci, d.display_id),
            );
            return None;
        }
        let id = AdapterId::new(rec.id)?;
        if self.adapter(id).is_none() {
            self.adapters.push(Adapter { id, gpu, display_id: d.display_id, io: RefCell::default() });
        }
        Some(id)
    }

    fn scan_done(&mut self, now: u64) -> Option<u64> {
        let mut rec = NvdpcecScanDone::default();
        // SAFETY: `NVDPCEC_IOC_SCAN_DONE` encodes `struct nvdpcec_scan_done`, which `rec` is.
        if let Err(e) = unsafe { crate::sys::ioctl_ptr(self.fd(), NVDPCEC_IOC_SCAN_DONE, &mut rec) } {
            crate::host::log(Level::Warn, format_args!("NVDPCEC_IOC_SCAN_DONE failed: {e}"));
            return None;
        }
        // Relative across the uapi: the module's clock is not ours (design §4.4.1).
        (rec.rescan_ms != 0).then(|| now + u64::from(rec.rescan_ms))
    }

    fn io(&self, id: AdapterId) -> Option<RefMut<'_, AdapterIo>> {
        self.adapter(id).map(|a| a.io.borrow_mut())
    }

    fn received(&mut self, id: AdapterId, msg: &[u8]) {
        let mut ev = NvdpcecEvent { type_: NVDPCEC_EVT_RX, id: id.get(), ..NvdpcecEvent::default() };
        let n = msg.len().min(NVDPCEC_MAX_MSG);
        ev.len = n as u8;
        ev.msg[..n].copy_from_slice(&msg[..n]);
        self.send(&ev);
    }

    fn tx_done(&mut self, id: AdapterId, status: u32) {
        self.send(&NvdpcecEvent { type_: NVDPCEC_EVT_TX_DONE, id: id.get(), status, ..NvdpcecEvent::default() });
    }
}
