// SPDX-License-Identifier: GPL-2.0 OR MIT

//! nvidia-dp-cec: kernel CEC adapters (`/dev/cecN`) for DisplayPort CEC-Tunneling-over-AUX
//! adapters on NVIDIA GPUs (tracker D18).
//!
//! One of two backends runs, chosen by the installer through the `backend` parameter (`shim.c`,
//! [`logic::backend`], D21):
//! - `rm` (the default) → [`rm_backend`]: the module does the DP AUX I/O itself through
//!   nvidia.ko's in-kernel RM interface ([`rm`]; open driver 565+ on an allowlisted branch, no
//!   kernel CFI; D19);
//! - `helper` → [`helper`]: the module exposes `/dev/nvidia-dp-cec` and the userspace helper in
//!   `src/` does the AUX I/O (closed driver, other branches, kCFI kernels). RM is never touched.
//!
//! There is no fallback: with `rm`, a driver or kernel the RM backend can't use fails the load
//! with an error that names the cause. RM without an attached GPU is not such a case: the
//! backend stays loaded and waits for one ([`shared::attach`]).
//!
//! Modules: [`shim`] (the C shim's ABI), [`wq`] (workqueue and work items), [`shared`] (pure
//! logic shared with the helper, `shared/`) and [`logic`] (pure logic of the module alone), both
//! host-tested in `tests/host`.

use core::ffi::c_void;
use core::fmt;
use core::sync::atomic::{AtomicU8, Ordering};
use kernel::ffi::c_int;
use kernel::prelude::*;
use kernel::sync::Arc;

use logic::backend::Param;

mod helper;
mod logic;
mod rm;
mod rm_backend;
#[path = "../shared/mod.rs"]
mod shared;
mod shim;
mod wq;

module! {
    type: NvidiaDpCec,
    name: "nvidia_dp_cec",
    authors: ["nvidia-dp-cec contributors"],
    description: "HDMI-CEC over DisplayPort CEC-Tunneling-over-AUX for NVIDIA GPUs",
    license: "Dual MIT/GPL",
}

/// Which backend registers adapters, for the `nvdpcec_rs_adap_*` dispatch. Set before the
/// backend starts, cleared after it stopped (when no adapter is left).
static ACTIVE: AtomicU8 = AtomicU8::new(ACTIVE_NONE);
const ACTIVE_NONE: u8 = 0;
const ACTIVE_RM: u8 = 1;
const ACTIVE_HELPER: u8 = 2;

enum Backend {
    Rm(Arc<rm_backend::RmBackend>),
    Helper(Pin<KBox<helper::Helper>>, shim::CtlDevice),
}

struct NvidiaDpCec {
    backend: Option<Backend>,
    // Dropped after the backend: unregisters the adapters' parent driver.
    _shim: shim::ShimInit,
}

/// Why the in-kernel RM backend can't run.
enum RmUnusable {
    Kcfi,
    Open(rm::OpenError),
}

impl RmUnusable {
    /// The load's error (D21).
    fn errno(self) -> Error {
        match self {
            RmUnusable::Kcfi => Error::from_errno(shim::EOPNOTSUPP),
            RmUnusable::Open(e) => e.into(),
        }
    }
}

impl fmt::Display for RmUnusable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RmUnusable::Kcfi => f.write_str(
                "the kernel has control-flow integrity (CONFIG_CFI) enabled, and calls into \
                 nvidia.ko through its ops table would fail the type checks",
            ),
            RmUnusable::Open(rm::OpenError::Unavailable(e)) if *e == EPERM => f.write_str(
                "a proprietary module taints the kernel (the closed NVIDIA driver?), so nvidia.ko \
                 can't be used",
            ),
            RmUnusable::Open(rm::OpenError::Unavailable(_)) => f.write_str(
                "nvidia.ko is not loaded or does not export nvidia_get_rm_ops() GPL-only (the \
                 open driver before 565, or the closed driver)",
            ),
            RmUnusable::Open(rm::OpenError::Handshake) => {
                f.write_str("the nvidia_get_rm_ops() version handshake failed")
            }
            RmUnusable::Open(rm::OpenError::Unsupported { major }) => write!(
                f,
                "NVIDIA driver branch {} is not one this module was checked against ({})",
                major,
                rm::allowed_branches()
            ),
            RmUnusable::Open(rm::OpenError::Rm(e)) => write!(f, "RM setup failed ({:?})", e),
        }
    }
}

fn start_rm() -> Result<Arc<rm_backend::RmBackend>, RmUnusable> {
    if shim::kcfi() {
        return Err(RmUnusable::Kcfi);
    }
    ACTIVE.store(ACTIVE_RM, Ordering::Release);
    rm_backend::RmBackend::start().map_err(|e| {
        ACTIVE.store(ACTIVE_NONE, Ordering::Release);
        RmUnusable::Open(e)
    })
}

fn start_helper() -> Result<Backend> {
    ACTIVE.store(ACTIVE_HELPER, Ordering::Release);
    match helper::Helper::start() {
        Ok((h, dev)) => Ok(Backend::Helper(h, dev)),
        Err(e) => {
            ACTIVE.store(ACTIVE_NONE, Ordering::Release);
            Err(e)
        }
    }
}

impl kernel::Module for NvidiaDpCec {
    fn init(_module: &'static ThisModule) -> Result<Self> {
        let value = shim::backend_param();
        let Some(param) = Param::parse(value) else {
            pr_err!(
                "invalid backend=\"{}\": use backend=rm (in-kernel RM, the default) or \
                 backend=helper\n",
                core::str::from_utf8(value).unwrap_or("?")
            );
            return Err(EINVAL);
        };
        let shim = shim::ShimInit::new()?;
        let backend = match param {
            Param::Rm => match start_rm() {
                Ok(rm) => Backend::Rm(rm),
                Err(why) => {
                    pr_err!(
                        "backend=rm: the in-kernel RM backend can't run: {}. To pick the backend \
                         for this driver and kernel, re-run packaging/steamos/install.sh on \
                         SteamOS or run nvidia-dp-cec-check on Arch\n",
                        format_args!("{}", why)
                    );
                    return Err(why.errno());
                }
            },
            Param::Helper => start_helper()?,
        };
        Ok(NvidiaDpCec {
            backend: Some(backend),
            _shim: shim,
        })
    }
}

impl Drop for NvidiaDpCec {
    fn drop(&mut self) {
        match self.backend.take() {
            Some(Backend::Rm(rm)) => rm.stop(),
            Some(Backend::Helper(h, dev)) => h.stop(dev),
            None => {}
        }
        ACTIVE.store(ACTIVE_NONE, Ordering::Release);
    }
}

// --------------------------------------------------------------- CEC adapter callbacks (shim.h)
//
// The shim's cec_adap_ops call these with the framework's adapter lock held, in process context.
// `priv_` is what the active backend registered the adapter with; it stays valid until
// `nvdpcec_shim_cec_remove()` for the adapter returns, after which no call happens.

#[no_mangle]
extern "C" fn nvdpcec_rs_adap_enable(priv_: *mut c_void, enable: bool) -> c_int {
    // SAFETY: `priv_` belongs to the active backend (see above).
    unsafe {
        match ACTIVE.load(Ordering::Acquire) {
            ACTIVE_RM => rm_backend::adap_enable(priv_, enable),
            ACTIVE_HELPER => helper::adap_enable(priv_, enable),
            _ => ENODEV.to_errno(),
        }
    }
}

#[no_mangle]
extern "C" fn nvdpcec_rs_adap_monitor_all(priv_: *mut c_void, enable: bool) -> c_int {
    // SAFETY: `priv_` belongs to the active backend (see above).
    unsafe {
        match ACTIVE.load(Ordering::Acquire) {
            ACTIVE_RM => rm_backend::adap_monitor_all(priv_, enable),
            ACTIVE_HELPER => helper::adap_monitor_all(priv_, enable),
            _ => ENODEV.to_errno(),
        }
    }
}

#[no_mangle]
extern "C" fn nvdpcec_rs_adap_log_addr(priv_: *mut c_void, mask: u16, addr_valid: bool) -> c_int {
    // SAFETY: `priv_` belongs to the active backend (see above).
    unsafe {
        match ACTIVE.load(Ordering::Acquire) {
            ACTIVE_RM => rm_backend::adap_log_addr(priv_, mask, addr_valid),
            ACTIVE_HELPER => helper::adap_log_addr(priv_, mask, addr_valid),
            _ => ENODEV.to_errno(),
        }
    }
}

#[no_mangle]
extern "C" fn nvdpcec_rs_adap_transmit(
    priv_: *mut c_void,
    attempts: u8,
    msg: *const u8,
    len: u8,
) -> c_int {
    if msg.is_null() || len == 0 || usize::from(len) > shared::uapi::NVDPCEC_MAX_MSG {
        return EINVAL.to_errno();
    }
    // SAFETY: the shim passes the framework's message buffer, `len` bytes long.
    let msg = unsafe { core::slice::from_raw_parts(msg, usize::from(len)) };
    // SAFETY: `priv_` belongs to the active backend (see above).
    unsafe {
        match ACTIVE.load(Ordering::Acquire) {
            ACTIVE_RM => rm_backend::adap_transmit(priv_, attempts, msg),
            ACTIVE_HELPER => helper::adap_transmit(priv_, attempts, msg),
            _ => ENODEV.to_errno(),
        }
    }
}
