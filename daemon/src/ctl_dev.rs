// SPDX-License-Identifier: MIT

//! `/dev/nvidia-dp-cec`, the C module's control device, as a uapi 0.3 client (design
//! `docs/reports/userspace-only-option.md` §4): [`CtlDevice`] says `HELLO`, adds and removes CEC
//! adapters, sets their physical address, reads the CEC framework's requests and writes received
//! messages and transmit results. [`CtlRegistrar`] is the display registry's [`Registrar`] over
//! it.
//!
//! When the daemon closes the device, the module keeps its adapters for
//! `NVDPCEC_ORPHAN_GRACE_MS` and re-attaches one to a restarted daemon that adds the same key with
//! the same facts, replaying the framework's last requests (design §4.2).

use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::{size_of, size_of_val};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::discover::{self, Connector, Lookup, NAME_LEN};
use crate::drm;
use crate::host::log;
use crate::registry::Registrar;
use crate::shared::engine::{AdapterId, AdapterIo, DisplayFacts, Request, MAX_ADAPTERS};
use crate::shared::host::{Level, PciAddr};
use crate::shared::uapi::{
    NvdpcecAdapterAdd, NvdpcecAdapterRef, NvdpcecEvent, NvdpcecHello, NvdpcecPhysAddr, NvdpcecRequest,
    NVDPCEC_DEVICE_NAME, NVDPCEC_EVT_RX, NVDPCEC_EVT_TX_DONE, NVDPCEC_IOC_ADD_ADAPTER, NVDPCEC_IOC_HELLO,
    NVDPCEC_IOC_REMOVE_ADAPTER, NVDPCEC_IOC_SET_PHYS_ADDR, NVDPCEC_MAX_MSG, NVDPCEC_REQ_ENABLE,
    NVDPCEC_REQ_LOG_ADDR_MASK, NVDPCEC_REQ_MONITOR_ALL, NVDPCEC_REQ_TRANSMIT, NVDPCEC_UAPI_VERSION,
    NVDPCEC_UAPI_VERSION_MAJOR, NVDPCEC_UAPI_VERSION_MINOR,
};
use crate::sys;

/// Request records taken per `read()`.
pub(crate) const READ_BATCH: usize = 8;

/// `ENOENT`.
const ENOENT: i32 = 2;

/// Decodes one request record; None for an unknown type or a message longer than
/// `NVDPCEC_MAX_MSG` (the module never sends one).
pub(crate) fn request(r: &NvdpcecRequest) -> Option<Request<'_>> {
    Some(match r.type_ {
        NVDPCEC_REQ_ENABLE => Request::Enable(r.value != 0),
        NVDPCEC_REQ_MONITOR_ALL => Request::MonitorAll(r.value != 0),
        NVDPCEC_REQ_LOG_ADDR_MASK => Request::LogAddrMask(r.value as u16),
        NVDPCEC_REQ_TRANSMIT => Request::Transmit { attempts: r.attempts, msg: r.msg.get(..usize::from(r.len))? },
        _ => return None,
    })
}

/// The open control device.
pub(crate) struct CtlDevice {
    file: File,
}

impl CtlDevice {
    /// Opens `/dev/nvidia-dp-cec` (`O_RDWR | O_CLOEXEC | O_NONBLOCK`) and says
    /// `NVDPCEC_IOC_HELLO` with [`NVDPCEC_UAPI_VERSION`]; failures logged.
    pub(crate) fn open() -> Result<Self, ()> {
        let path = format!("/dev/{NVDPCEC_DEVICE_NAME}");
        let file = OpenOptions::new().read(true).write(true).custom_flags(sys::O_NONBLOCK).open(&path).map_err(|e| {
            log(Level::Err, format_args!("{path}: {e} (is nvidia-dp-cec.ko loaded?)"));
        })?;
        let mut hello = NvdpcecHello { version: NVDPCEC_UAPI_VERSION };
        // SAFETY: `NVDPCEC_IOC_HELLO` encodes `struct nvdpcec_hello`, which `hello` is.
        if let Err(e) = unsafe { sys::ioctl_ptr(file.as_raw_fd(), NVDPCEC_IOC_HELLO, &mut hello) } {
            log(
                Level::Err,
                format_args!("module rejected interface {NVDPCEC_UAPI_VERSION_MAJOR}.{NVDPCEC_UAPI_VERSION_MINOR}: {e}"),
            );
            return Err(());
        }
        Ok(CtlDevice { file })
    }

    /// The device's fd, for `poll()`.
    pub(crate) fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    /// `NVDPCEC_IOC_ADD_ADAPTER`: the module's id of the new or re-attached adapter.
    pub(crate) fn add(&self, a: &NvdpcecAdapterAdd) -> io::Result<u32> {
        let mut rec = *a;
        // SAFETY: `NVDPCEC_IOC_ADD_ADAPTER` encodes `struct nvdpcec_adapter_add`, which `rec` is.
        unsafe { sys::ioctl_ptr(self.fd(), NVDPCEC_IOC_ADD_ADAPTER, &mut rec) }?;
        Ok(rec.id)
    }

    /// `NVDPCEC_IOC_REMOVE_ADAPTER`.
    pub(crate) fn remove(&self, id: u32) -> io::Result<()> {
        let mut rec = NvdpcecAdapterRef { id };
        // SAFETY: `NVDPCEC_IOC_REMOVE_ADAPTER` encodes `struct nvdpcec_adapter_ref`, which `rec` is.
        unsafe { sys::ioctl_ptr(self.fd(), NVDPCEC_IOC_REMOVE_ADAPTER, &mut rec) }.map(drop)
    }

    /// `NVDPCEC_IOC_SET_PHYS_ADDR`; `pa` may be `NVDPCEC_PHYS_ADDR_INVALID`.
    pub(crate) fn set_phys_addr(&self, id: u32, pa: u16) -> io::Result<()> {
        let mut rec = NvdpcecPhysAddr { id, phys_addr: pa, reserved: 0 };
        // SAFETY: `NVDPCEC_IOC_SET_PHYS_ADDR` encodes `struct nvdpcec_phys_addr`, which `rec` is.
        unsafe { sys::ioctl_ptr(self.fd(), NVDPCEC_IOC_SET_PHYS_ADDR, &mut rec) }.map(drop)
    }

    /// Queued requests into `buf`, as many as fit; none when the queue is empty (`EAGAIN`).
    pub(crate) fn read_requests<'b>(&self, buf: &'b mut [NvdpcecRequest]) -> io::Result<&'b [NvdpcecRequest]> {
        // SAFETY: `NvdpcecRequest` is `repr(C)` of integers only, so any bytes the module writes
        // are a valid value, and the byte slice covers exactly `buf`.
        let bytes = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), size_of_val(buf)) };
        let n = loop {
            match (&self.file).read(bytes) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break 0,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        };
        Ok(&buf[..n / size_of::<NvdpcecRequest>()])
    }

    /// Writes whole event records.
    pub(crate) fn write_events(&self, ev: &[NvdpcecEvent]) -> io::Result<()> {
        // SAFETY: `NvdpcecEvent` is `repr(C)` with explicit reserved bytes and no padding (32
        // bytes, asserted in `shared::uapi`): every byte is initialised.
        let bytes = unsafe { std::slice::from_raw_parts(ev.as_ptr().cast::<u8>(), size_of_val(ev)) };
        match (&self.file).write(bytes) {
            Ok(n) if n == bytes.len() => Ok(()),
            Ok(_) => Err(io::ErrorKind::WriteZero.into()),
            Err(e) => Err(e),
        }
    }
}

/// One registered adapter: the registry's [`AdapterId`] (the engine's), the module's id, the
/// display and its tunnelling state.
pub(crate) struct HAdapter {
    pub(crate) aid: AdapterId,
    /// The module's adapter id (uapi `id`).
    pub(crate) dev_id: u32,
    /// Engine GPU index (`Session::gpus()`).
    pub(crate) gpu: usize,
    pub(crate) display_id: u32,
    pub(crate) io: RefCell<AdapterIo>,
}

/// An adapter the registry unregistered, whose tunnelling still has to end
/// (`engine::adapter_release`, which needs the RM session: `DaemonPort` drains them).
pub(crate) struct Released {
    pub(crate) gpu: usize,
    pub(crate) display_id: u32,
    pub(crate) io: AdapterIo,
    /// The display is still there: leave the hardware idle.
    pub(crate) idle: bool,
}

/// The display registry's [`Registrar`] over the control device.
pub(crate) struct CtlRegistrar {
    pub(crate) dev: CtlDevice,
    /// Adapters unregistered since the last drain.
    pub(crate) released: [Option<Released>; MAX_ADAPTERS],
}

impl CtlRegistrar {
    pub(crate) fn new(dev: CtlDevice) -> Self {
        CtlRegistrar { dev, released: core::array::from_fn(|_| None) }
    }

    /// Writes one event; a failure is logged.
    fn send(&self, ev: NvdpcecEvent) {
        if let Err(e) = self.dev.write_events(&[ev]) {
            log(Level::Warn, format_args!("adapter {}: event {} to the module failed: {e}", ev.id, ev.type_));
        }
    }
}

impl Registrar for CtlRegistrar {
    type Adapter = HAdapter;

    fn find_connector(&self, pci: PciAddr, edid: &[u8]) -> Result<Connector, Lookup> {
        drm::find_connector(Path::new(drm::SYSFS_DRM), pci, edid)
    }

    fn register(
        &mut self,
        id: AdapterId,
        gpu: usize,
        d: &DisplayFacts,
        name: &[u8; NAME_LEN],
        conn: Option<&Connector>,
    ) -> Result<HAdapter, i32> {
        let dev_id = self.dev.add(&discover::adapter_add(d, name, conn)).map_err(|e| -e.raw_os_error().unwrap_or(5))?;
        Ok(HAdapter { aid: id, dev_id, gpu, display_id: d.display_id, io: RefCell::default() })
    }

    fn reattach(
        &mut self,
        id: AdapterId,
        gpu: usize,
        d: &DisplayFacts,
        name: &[u8; NAME_LEN],
    ) -> Result<Option<HAdapter>, i32> {
        match self.dev.add(&discover::adapter_reattach(d, name)) {
            Ok(dev_id) => Ok(Some(HAdapter { aid: id, dev_id, gpu, display_id: d.display_id, io: RefCell::default() })),
            // No orphan with this key and these facts: the module changed nothing.
            Err(e) if e.raw_os_error() == Some(ENOENT) => Ok(None),
            Err(e) => Err(-e.raw_os_error().unwrap_or(5)),
        }
    }

    fn unregister(&mut self, a: HAdapter, idle: bool) {
        match self.dev.remove(a.dev_id) {
            // The module has no such adapter: nothing to remove.
            Err(e) if e.raw_os_error() != Some(ENOENT) => {
                log(Level::Warn, format_args!("adapter {}: NVDPCEC_IOC_REMOVE_ADAPTER failed: {e}", a.dev_id));
            }
            _ => {}
        }
        let r = Released { gpu: a.gpu, display_id: a.display_id, io: a.io.into_inner(), idle };
        // `DaemonPort` drains after every registry call, and one call unregisters at most one
        // adapter per slot, so there is always room.
        if let Some(slot) = self.released.iter_mut().find(|s| s.is_none()) {
            *slot = Some(r);
        }
    }

    fn set_phys_addr(&mut self, a: &HAdapter, pa: u16) {
        if let Err(e) = self.dev.set_phys_addr(a.dev_id, pa) {
            log(Level::Warn, format_args!("adapter {}: NVDPCEC_IOC_SET_PHYS_ADDR failed: {e}", a.dev_id));
        }
    }

    fn received(&mut self, a: &HAdapter, msg: &[u8]) {
        let mut ev = NvdpcecEvent { type_: NVDPCEC_EVT_RX, id: a.dev_id, ..NvdpcecEvent::default() };
        let n = msg.len().min(NVDPCEC_MAX_MSG);
        ev.len = n as u8;
        ev.msg[..n].copy_from_slice(&msg[..n]);
        self.send(ev);
    }

    fn tx_done(&mut self, a: &HAdapter, status: u32) {
        self.send(NvdpcecEvent { type_: NVDPCEC_EVT_TX_DONE, id: a.dev_id, status, ..NvdpcecEvent::default() });
    }

    fn log(&self, level: Level, msg: core::fmt::Arguments<'_>) {
        log(level, msg);
    }
}
