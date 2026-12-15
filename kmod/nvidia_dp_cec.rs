// SPDX-License-Identifier: GPL-2.0 OR MIT

//! nvidia-dp-cec: kernel CEC adapters (`/dev/cecN`) for DisplayPort CEC-Tunneling-over-AUX
//! adapters on NVIDIA GPUs (tracker D18).
//!
//! One of two backends runs, chosen at load time by the `backend` parameter (`shim.c`):
//! - [`rm_backend`]: the module does the DP AUX I/O itself through nvidia.ko's in-kernel RM
//!   interface ([`rm`]; open driver 565+, D19);
//! - [`helper`]: the module exposes `/dev/nvidia-dp-cec` and the userspace helper in `src/` does
//!   the AUX I/O (closed driver, older open drivers).
//!
//! `auto` (0) tries the RM backend and falls back to the helper; `1` fails the load when RM is
//! unusable; `2` uses the helper only.
//!
//! Modules: [`shim`] (the C shim's ABI), [`wq`] (workqueue and work items), [`logic`] (pure
//! logic, host-tested in `tests/kmod-logic`).

use core::ffi::c_void;
use core::fmt;
use core::sync::atomic::{AtomicU8, Ordering};
use kernel::ffi::c_int;
use kernel::prelude::*;
use kernel::sync::Arc;

mod helper;
mod logic;
mod rm;
mod rm_backend;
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

/// Why the in-kernel RM backend is not used.
enum RmUnusable {
    Kcfi,
    Open(rm::OpenError),
}

impl fmt::Display for RmUnusable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RmUnusable::Kcfi => f.write_str(
                "kernel CFI (CONFIG_CFI) is enabled, and calls into nvidia.ko through its ops table \
                 would fail the type checks",
            ),
            RmUnusable::Open(rm::OpenError::Unavailable(e)) if *e == EPERM => {
                f.write_str("a proprietary module taints the kernel (closed NVIDIA driver?)")
            }
            RmUnusable::Open(rm::OpenError::Unavailable(_)) => f.write_str(
                "nvidia_get_rm_ops() is not available: nvidia.ko is not loaded, or is older than \
                 the open driver 565",
            ),
            RmUnusable::Open(rm::OpenError::Handshake) => {
                f.write_str("the nvidia_get_rm_ops() version handshake failed")
            }
            RmUnusable::Open(rm::OpenError::Unsupported { major }) => write!(
                f,
                "NVIDIA driver branch {} is not verified for in-kernel RM access",
                major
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
        let shim = shim::ShimInit::new()?;
        let param = shim::backend_param();
        let backend = match param {
            shim::BACKEND_AUTO | shim::BACKEND_RM => match start_rm() {
                Ok(rm) => Backend::Rm(rm),
                Err(why) if param == shim::BACKEND_AUTO => {
                    pr_info!("in-kernel RM backend not used: {}\n", format_args!("{}", why));
                    start_helper()?
                }
                Err(why) => {
                    pr_err!("backend=1: in-kernel RM backend unusable: {}\n", format_args!("{}", why));
                    return Err(match why {
                        RmUnusable::Kcfi => Error::from_errno(shim::EOPNOTSUPP),
                        RmUnusable::Open(e) => e.into(),
                    });
                }
            },
            shim::BACKEND_HELPER => {
                pr_info!("backend=2: helper backend requested\n");
                start_helper()?
            }
            other => {
                pr_err!(
                    "invalid backend={} (0 auto, 1 in-kernel RM, 2 helper)\n",
                    other
                );
                return Err(EINVAL);
            }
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
    if msg.is_null() || len == 0 || usize::from(len) > logic::uapi::NVDPCEC_MAX_MSG {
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
