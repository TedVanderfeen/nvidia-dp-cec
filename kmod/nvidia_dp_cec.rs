// SPDX-License-Identifier: GPL-2.0 OR MIT

//! nvidia-dp-cec: kernel CEC adapters (`/dev/cecN`) for DisplayPort CEC-Tunneling-over-AUX
//! adapters on NVIDIA GPUs (tracker D18).
//!
//! One of two GPU access paths runs, chosen by the installer through the `gpu_access` parameter
//! (`shim.c`, [`logic::gpu_access`], D21, Decision 6):
//! - `kernel` (the default) → [`kernel_gpu`]: the module does the DP AUX I/O itself through
//!   nvidia.ko's in-kernel RM interface ([`rm`]; open driver 565+ on an allowlisted branch, no
//!   kernel CFI; D19), with the shared engine ([`shared::engine`]) and the module's display
//!   registry ([`logic::registry`]);
//! - `userspace` → [`userspace_gpu`]: the module exposes `/dev/nvidia-dp-cec` (uapi v2) and the
//!   userspace helper does the RM access, scan and AUX I/O (closed driver, other branches, kCFI
//!   kernels), reporting raw display facts into the same display registry. RM is never touched.
//!
//! There is no fallback: with `kernel`, a driver or kernel that kernel GPU access can't use fails
//! the load with an error that names the cause. RM without an attached GPU is not such a case:
//! the module stays loaded and waits for one ([`shared::attach`]).
//!
//! Both paths register their adapters with the same callback data ([`registry::KAdapter`]);
//! the CEC callbacks dispatch on it in [`registry`].
//!
//! Modules: [`shim`] (the C shim's ABI), [`wq`] (workqueue and work items), [`shared`] (pure
//! logic shared with the helper, `shared/`) and [`logic`] (pure logic of the module alone), both
//! host-tested in `tests/host`.

use core::fmt;
use kernel::prelude::*;
use kernel::sync::Arc;

use logic::gpu_access::GpuAccess;

mod kernel_gpu;
mod logic;
mod registry;
mod rm;
#[path = "../shared/mod.rs"]
mod shared;
mod shim;
mod userspace_gpu;
mod wq;

module! {
    type: NvidiaDpCec,
    name: "nvidia_dp_cec",
    authors: ["nvidia-dp-cec contributors"],
    description: "HDMI-CEC over DisplayPort CEC-Tunneling-over-AUX for NVIDIA GPUs",
    license: "Dual MIT/GPL",
}

enum Backend {
    Kernel(Arc<kernel_gpu::KernelGpuAccess>),
    Userspace(Pin<KBox<userspace_gpu::UserspaceGpuAccess>>, shim::CtlDevice),
}

struct NvidiaDpCec {
    backend: Option<Backend>,
    // Dropped after the backend: unregisters the adapters' parent driver.
    _shim: shim::ShimInit,
}

/// Why kernel GPU access can't run.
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

fn start_kernel() -> Result<Arc<kernel_gpu::KernelGpuAccess>, RmUnusable> {
    if shim::kcfi() {
        return Err(RmUnusable::Kcfi);
    }
    kernel_gpu::KernelGpuAccess::start().map_err(RmUnusable::Open)
}

impl kernel::Module for NvidiaDpCec {
    fn init(_module: &'static ThisModule) -> Result<Self> {
        let value = shim::gpu_access_param();
        let Some(param) = GpuAccess::parse(value) else {
            pr_err!(
                "invalid gpu_access=\"{}\": use gpu_access=kernel (the module calls NVIDIA's \
                 in-kernel RM itself, the default) or gpu_access=userspace\n",
                core::str::from_utf8(value).unwrap_or("?")
            );
            return Err(EINVAL);
        };
        let shim = shim::ShimInit::new()?;
        let backend = match param {
            GpuAccess::Kernel => match start_kernel() {
                Ok(k) => Backend::Kernel(k),
                Err(why) => {
                    pr_err!(
                        "gpu_access=kernel: kernel GPU access can't run: {}. To pick the GPU \
                         access path for this driver and kernel, re-run \
                         packaging/steamos/install.sh on SteamOS or run nvidia-dp-cec-check on \
                         Arch\n",
                        format_args!("{}", why)
                    );
                    return Err(why.errno());
                }
            },
            GpuAccess::Userspace => {
                let (u, dev) = userspace_gpu::UserspaceGpuAccess::start()?;
                Backend::Userspace(u, dev)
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
            Some(Backend::Kernel(k)) => k.stop(),
            Some(Backend::Userspace(u, dev)) => u.stop(dev),
            None => {}
        }
    }
}
