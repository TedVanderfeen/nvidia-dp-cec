// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Rust side of the C shim (`shim.h`): every `nvdpcec_shim_*` declaration, and thin safe
//! wrappers. The `nvdpcec_rs_*` functions the shim calls are defined in [`crate::registry`] (CEC
//! adapter callbacks) and in [`crate::userspace_gpu`] (control device).

use core::ffi::c_void;
use core::ptr::{self, NonNull};
use kernel::bindings;
use kernel::ffi::{c_char, c_int};
use kernel::prelude::*;

use crate::logic::discover::{Connector, UNREGISTER_DELAY_MS};
use crate::shared::host::PciAddr;

/// Errno values the 6.17 `kernel::error::code` lacks, as returned to C.
pub(crate) const EPROTO: c_int = -(bindings::EPROTO as c_int);
pub(crate) const EPROTONOSUPPORT: c_int = -(bindings::EPROTONOSUPPORT as c_int);
pub(crate) const EOPNOTSUPP: c_int = -(bindings::EOPNOTSUPP as c_int);

/// `struct nvdpcec_cec_desc`.
#[repr(C)]
pub(crate) struct CecDesc {
    pub(crate) name: *const c_char,
    pub(crate) monitor_all: bool,
    pub(crate) multiple_la: bool,
    pub(crate) has_connector: bool,
    pub(crate) drm_card_no: u32,
    pub(crate) drm_connector_id: u32,
    pub(crate) pci_domain: u32,
    pub(crate) pci_bus: u32,
    pub(crate) pci_devfn: u32,
}

/// `struct nvdpcec_cec` (opaque).
#[repr(C)]
pub(crate) struct RawCec {
    _opaque: [u8; 0],
}

/// `nvdpcec_get_rm_ops_fn`: nvidia.ko's `NV_STATUS nvidia_get_rm_ops(nvidia_modeset_rm_ops_t *)`.
pub(crate) type GetRmOpsFn = unsafe extern "C" fn(rm_ops: *mut c_void) -> u32;

unsafe extern "C" {
    fn nvdpcec_shim_param_gpu_access() -> *const c_char;
    fn nvdpcec_shim_kcfi() -> bool;
    fn nvdpcec_shim_init() -> c_int;
    fn nvdpcec_shim_exit();
    fn nvdpcec_shim_cec_add(desc: *const CecDesc, priv_: *mut c_void, err: *mut c_int) -> *mut RawCec;
    fn nvdpcec_shim_cec_remove(cec: *mut RawCec);
    fn nvdpcec_shim_cec_set_phys_addr(cec: *mut RawCec, pa: u16);
    fn nvdpcec_shim_cec_received(cec: *mut RawCec, msg: *const u8, len: u8);
    fn nvdpcec_shim_cec_tx_done(cec: *mut RawCec, status: u32);
    /// `symbol_get(nvidia_get_rm_ops)`; `None` with `*err` = `-EPERM` (proprietary taint) or
    /// `-ENOENT` (not loaded, or not GPL-only: drivers before 565).
    pub(crate) fn nvdpcec_shim_rm_get(err: *mut c_int) -> Option<GetRmOpsFn>;
    /// Drops the reference taken by a successful [`nvdpcec_shim_rm_get`].
    pub(crate) fn nvdpcec_shim_rm_put();
    fn nvdpcec_shim_drm_find_connector(
        pci_domain: u32,
        pci_bus: u32,
        pci_devfn: u32,
        edid: *const u8,
        edid_len: usize,
        card_no: *mut u32,
        connector_id: *mut u32,
        name: *mut c_char,
        name_len: usize,
    ) -> c_int;
    fn nvdpcec_shim_ctl_register() -> c_int;
    fn nvdpcec_shim_ctl_unregister();
    fn nvdpcec_shim_ctl_wake();
    fn nvdpcec_shim_copy_from_user(dst: *mut c_void, uptr: u64, len: u32) -> c_int;
    fn nvdpcec_shim_debug_dp_irq(gpu: u32, display_id: u32);
}

/// The `gpu_access` module parameter's value.
pub(crate) fn gpu_access_param() -> &'static [u8] {
    // SAFETY: the shim returns a NUL-terminated string, never NULL, that is neither changed nor
    // freed while the module is loaded (a read-only charp parameter).
    unsafe { core::ffi::CStr::from_ptr(nvdpcec_shim_param_gpu_access().cast()) }.to_bytes()
}

/// The `unregister_delay` module parameter, in seconds: `shim.c` declares the parameter on this
/// variable (`module_param_named`, uint, 0444), so its initial value here is the default. The
/// kernel writes it only while loading the module, before init.
#[export_name = "nvdpcec_param_unregister_delay"]
static mut UNREGISTER_DELAY_PARAM: u32 = (UNREGISTER_DELAY_MS / 1000) as u32;

/// The `unregister_delay` module parameter's value, in seconds
/// ([`crate::logic::discover::unregister_delay_ms`]).
pub(crate) fn unregister_delay_param() -> u32 {
    // SAFETY: the parameter is read-only (0444): the kernel writes the variable only while
    // parsing the load's parameters, before module init, so nothing writes it concurrently.
    unsafe { ptr::addr_of!(UNREGISTER_DELAY_PARAM).read() }
}

/// Kernel CFI is enabled (`CONFIG_CFI`/`CONFIG_CFI_CLANG`).
pub(crate) fn kcfi() -> bool {
    // SAFETY: no arguments.
    unsafe { nvdpcec_shim_kcfi() }
}

/// The shim's module-wide registrations (the auxiliary driver of the adapters' parents).
/// Created first in module init, dropped last.
pub(crate) struct ShimInit(());

impl ShimInit {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: called once, from module init.
        let ret = unsafe { nvdpcec_shim_init() };
        if ret < 0 {
            return Err(Error::from_errno(ret));
        }
        Ok(Self(()))
    }
}

impl Drop for ShimInit {
    fn drop(&mut self) {
        // SAFETY: `nvdpcec_shim_init()` succeeded; every adapter has been removed.
        unsafe { nvdpcec_shim_exit() };
    }
}

/// A registered kernel CEC adapter (`/dev/cecN`). Dropping it unregisters the adapter
/// (`nvdpcec_shim_cec_remove()`); after that no `nvdpcec_rs_adap_*` call for it happens.
///
/// Every method takes the framework's adapter lock: never call one (or drop a `Cec`) while
/// holding a lock that the `nvdpcec_rs_adap_*` callbacks take.
pub(crate) struct Cec(NonNull<RawCec>);

// SAFETY: the shim's CEC functions may be called from any thread in process context; the
// framework serialises them with the adapter lock.
unsafe impl Send for Cec {}
// SAFETY: as above; every method takes `&self` and the shim locks internally.
unsafe impl Sync for Cec {}

impl Cec {
    /// Registers an adapter; `priv_` comes back to every `nvdpcec_rs_adap_*` call for it.
    ///
    /// # Safety
    ///
    /// `priv_` must stay valid for those callbacks until the returned `Cec` is dropped, and the
    /// callbacks must interpret it as the type the caller registered.
    pub(crate) unsafe fn add(desc: &CecDesc, priv_: *const c_void) -> Result<Cec> {
        let mut err: c_int = 0;
        // SAFETY: `desc` and its name are valid for the call (the shim copies the name); the
        // caller guarantees `priv_`.
        let raw = unsafe { nvdpcec_shim_cec_add(desc, priv_.cast_mut(), &mut err) };
        NonNull::new(raw).map(Cec).ok_or_else(|| Error::from_errno(err))
    }

    /// `cec_s_phys_addr()`; [`PHYS_ADDR_INVALID`] unsets it.
    ///
    /// [`PHYS_ADDR_INVALID`]: crate::logic::discover::PHYS_ADDR_INVALID
    pub(crate) fn set_phys_addr(&self, pa: u16) {
        // SAFETY: `self.0` is registered until drop.
        unsafe { nvdpcec_shim_cec_set_phys_addr(self.0.as_ptr(), pa) };
    }

    /// `cec_received_msg()`; `msg` is 1..=16 bytes.
    pub(crate) fn received(&self, msg: &[u8]) {
        let Ok(len) = u8::try_from(msg.len()) else {
            return;
        };
        // SAFETY: `self.0` is registered; `msg` is valid for `len` bytes (the shim drops lengths
        // outside 1..=16).
        unsafe { nvdpcec_shim_cec_received(self.0.as_ptr(), msg.as_ptr(), len) };
    }

    /// `cec_transmit_attempt_done()` with an `NVDPCEC_TX_*` status.
    pub(crate) fn tx_done(&self, status: u32) {
        // SAFETY: `self.0` is registered until drop.
        unsafe { nvdpcec_shim_cec_tx_done(self.0.as_ptr(), status) };
    }
}

impl Drop for Cec {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from `nvdpcec_shim_cec_add()` and is removed exactly once.
        unsafe { nvdpcec_shim_cec_remove(self.0.as_ptr()) };
    }
}

/// Finds the connector on the GPU's DRM card whose EDID is `edid`. Errors: `ENOENT` (no match,
/// always for an empty EDID), `EEXIST` (several), `ENODEV` (no PCI device or DRM card yet).
pub(crate) fn drm_find_connector(pci: PciAddr, edid: &[u8]) -> Result<Connector> {
    let mut c = Connector {
        card_no: 0,
        id: 0,
        name: [0; 32],
    };
    // SAFETY: all pointers are valid for the given lengths for the duration of the call.
    let ret = unsafe {
        nvdpcec_shim_drm_find_connector(
            pci.domain,
            pci.bus,
            pci.devfn,
            if edid.is_empty() { ptr::null() } else { edid.as_ptr() },
            edid.len(),
            &mut c.card_no,
            &mut c.id,
            c.name.as_mut_ptr().cast(),
            c.name.len(),
        )
    };
    if ret < 0 {
        return Err(Error::from_errno(ret));
    }
    Ok(c)
}

/// The control device `/dev/nvidia-dp-cec` (userspace GPU access). Dropping it unregisters the
/// device.
pub(crate) struct CtlDevice(());

impl CtlDevice {
    pub(crate) fn register() -> Result<Self> {
        // SAFETY: called once per backend; the `nvdpcec_rs_ctl_*` state exists until drop.
        let ret = unsafe { nvdpcec_shim_ctl_register() };
        if ret < 0 {
            return Err(Error::from_errno(ret));
        }
        Ok(Self(()))
    }
}

impl Drop for CtlDevice {
    fn drop(&mut self) {
        // SAFETY: registered in `register()`.
        unsafe { nvdpcec_shim_ctl_unregister() };
    }
}

/// Requests were queued: wake readers and pollers of the control device.
pub(crate) fn ctl_wake() {
    // SAFETY: no arguments; the wait queue is static.
    unsafe { nvdpcec_shim_ctl_wake() };
}

/// Fills `dst` from the user address `uptr` (`copy_from_user`); `EFAULT` on a fault. Only in an
/// ioctl, from the calling process.
pub(crate) fn copy_from_user(dst: &mut [u8], uptr: u64) -> Result {
    let len = u32::try_from(dst.len()).map_err(|_| EINVAL)?;
    // SAFETY: `dst` is valid for writes of `len` bytes; the shim checks the user range.
    let ret = unsafe { nvdpcec_shim_copy_from_user(dst.as_mut_ptr().cast(), uptr, len) };
    if ret < 0 {
        return Err(Error::from_errno(ret));
    }
    Ok(())
}

/// Dynamic-debug message for one DP IRQ callback (`shim.h`); safe in RM's event callback.
pub(crate) fn debug_dp_irq(gpu: usize, display_id: u32) {
    // SAFETY: plain integers; the function takes no locks.
    unsafe { nvdpcec_shim_debug_dp_irq(u32::try_from(gpu).unwrap_or(u32::MAX), display_id) };
}
