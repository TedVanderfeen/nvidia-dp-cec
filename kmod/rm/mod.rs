// SPDX-License-Identifier: GPL-2.0 OR MIT

//! In-kernel NVIDIA Resource Manager access for the open driver 565+ (tracker F17, D19): the
//! kernel's [`RmClient`] and [`RmCall`]s, under the shared RM logic (`crate::shared::rm`).
//!
//! RM is reached only through nvidia.ko's `nvidia_get_rm_ops()`, resolved at run time by the C
//! shim (`nvdpcec_shim_rm_get()`, AGENTS.md rule 5). Of its ops table only `op`,
//! `alloc_stack`/`free_stack` and `open_gpu`/`close_gpu` are used; `set_callbacks` and
//! `enumerate_gpus` never are.
//!
//! # API
//!
//! - [`KernelRm::open`]`(access: NonNull<KernelGpuAccess>) -> Result<KernelRm, OpenError>`: version
//!   handshake, allowlist, then one RM client, with no GPU yet. The caller puts it into a
//!   `shared::rm::session::Session` (built in place with `Session::init_at`), whose `attach`
//!   sets up the GPUs and whose drop frees the client, closes the GPUs, frees their stacks and
//!   finally drops the nvidia.ko reference (`nvdpcec_shim_rm_put()`).
//! - [`KernelRm`] is the client ([`RmClient`], and [`RmCall`] on its own stack): GPU ids from
//!   `NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS` (F27), `open_gpu` + a per-GPU stack ([`KernelGpu`]),
//!   `NV01_EVENT_KERNEL_CALLBACK_EX` event objects whose callback reaches
//!   [`KernelGpuAccess::on_dp_irq`] / [`KernelGpuAccess::on_hotplug`].
//! - [`KernelRm::driver_version`]`(&self) -> &str`: the running driver, e.g. `"620.85.02"`. A
//!   `&str` rather than `&CStr` because `kernel::str::CStr` became `core::ffi::CStr` after 6.17.
//! - [`KernelGpu`]: one GPU's [`RmCall`] path on its own stack.
//! - [`allowed_branches`]: the driver-branch allowlist, also in the module's `nvidia_branches`
//!   modinfo field for the installer.
//!
//! # Concurrency
//!
//! [`KernelRm`] and [`KernelGpu`] are `Send + Sync`. Each serialises its RM calls on its own
//! mutex-guarded `nvidia_stack_t`, held for exactly one RM call (one AUX transaction, AGENTS.md
//! rule 2). RM calls may sleep: call them from process context only.
//!
//! # Event callbacks
//!
//! RM runs `NV01_EVENT_KERNEL_CALLBACK_EX` callbacks synchronously from its event dispatch
//! (`osEventNotificationWithInfo()` / `osNotifyEvent()` in `src/nvidia/arch/nvalloc/unix/src/
//! os.c`, 565.57.01 … 621.73.04). With GSP firmware (always, for the open modules), DP IRQ and
//! hotplug notifications reach kernel RM as GSP `POST_EVENT` messages
//! (`_kgspRpcPostEvent()` → `gpuNotifySubDeviceEvent()`, `src/nvidia/src/kernel/gpu/gsp/
//! kernel_gsp.c`), drained either by the interrupt bottom half (threaded IRQ handler
//! `nvidia_isr_kthread_bh`/`nvidia_isr_msix_kthread_bh` → `rm_isr_bh` → `kgspRpcRecvEvents`) or
//! by *any* thread that is inside an RM call and polls GSP for its reply (`_kgspRpcRecvPoll`),
//! including this module's own AUX calls. So the callback runs in process context as observed in
//! 620.85.02, but with RM's GPU lock (and possibly its API lock) held, possibly on a thread that
//! holds one of this module's GPU mutexes. [`KernelGpuAccess::on_dp_irq`] and
//! [`KernelGpuAccess::on_hotplug`] therefore treat the context as atomic: only atomics and queueing
//! work, never an RM call or a lock that is held around RM calls. Calls can arrive from the
//! moment `Session::attach` arms a GPU until the session's drop has freed the RM client. RM
//! delivers each notification once per subscribed event object and GSP post, so expect
//! duplicates (F16).
//!
//! Both notifiers are broadcasts and subscribing consumes nothing nvkms needs (AGENTS.md rule
//! 3): `gpuNotifySubDeviceEvent()` (`src/nvidia/src/kernel/gpu/gpu_rmapi.c`) walks every
//! subdevice of every client and notifies each whose `notifyActions[index]` is enabled;
//! `NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION` (`subdevice_ctrl_event_kernel.c`) only sets that
//! array on this module's own subdevice (and forwards the same control for that subdevice to
//! GSP). Hotplug *state* is read-and-cleared by `NV0073_CTRL_CMD_SYSTEM_GET_HOTPLUG_UNPLUG_STATE`,
//! which this module never calls.

mod abi;
mod api;

use core::pin::Pin;
use core::ptr::{self, NonNull};
use kernel::ffi::c_void;
use kernel::new_mutex;
use kernel::prelude::*;
use kernel::sync::Mutex;

use crate::logic::gpu_access;
use crate::kernel_gpu::KernelGpuAccess;
use crate::shared::attach::MAX_GPUS;
use crate::shared::rm::abi::{RmParams, NV_OK};
use crate::shared::rm::{parse_major, EventKind, EventTarget, RmCall, RmClient};
use api::{Api, ModuleRef, Stack};

const _: () = assert!(MAX_GPUS == abi::NV0000_CTRL_GPU_MAX_ATTACHED_GPUS);

const BRANCHES_KEY: &[u8] = b"nvidia_branches";
const BRANCHES_LEN: usize = gpu_access::modinfo_len(BRANCHES_KEY, &abi::ALLOWED_BRANCHES);
const BRANCHES_ENTRY: [u8; BRANCHES_LEN] =
    gpu_access::modinfo_entry(BRANCHES_KEY, &abi::ALLOWED_BRANCHES);

/// `nvidia_branches=565,570,…`: [`abi::ALLOWED_BRANCHES`] in the module's modinfo, read by the
/// installer with `modinfo -F nvidia_branches` to pick the GPU access path (D21). The loader
/// does not keep `.modinfo` in memory after the load, so code reads [`BRANCHES_TEXT`], never
/// this.
#[link_section = ".modinfo"]
#[used(compiler)]
static NVIDIA_BRANCHES: [u8; BRANCHES_LEN] = BRANCHES_ENTRY;

/// The same string in ordinary read-only data.
static BRANCHES_TEXT: [u8; BRANCHES_LEN] = BRANCHES_ENTRY;

/// The driver-branch allowlist as `modinfo -F nvidia_branches` shows it, e.g. `"565,570"`.
pub(crate) fn allowed_branches() -> &'static str {
    let list = &BRANCHES_TEXT[BRANCHES_KEY.len() + 1..BRANCHES_LEN - 1];
    core::str::from_utf8(list).unwrap_or("")
}

/// Why [`KernelRm::open`] failed. `open` logs the details of [`OpenError::Handshake`] and
/// [`OpenError::Rm`]; the caller explains the others.
#[derive(Debug)]
pub(crate) enum OpenError {
    /// `nvdpcec_shim_rm_get()` failed: `EPERM` (proprietary taint) or `ENOENT` (nvidia.ko not
    /// loaded, or a driver before 565).
    Unavailable(Error),
    /// `nvidia_get_rm_ops()` gave no usable version string or ops table.
    Handshake,
    /// The running driver branch is not in the verified allowlist.
    Unsupported {
        /// Driver major version, e.g. 625.
        major: u32,
    },
    /// RM refused the stack or client allocation.
    Rm(Error),
}

impl From<OpenError> for Error {
    fn from(e: OpenError) -> Self {
        match e {
            OpenError::Unavailable(e) | OpenError::Rm(e) => e,
            OpenError::Handshake => EIO,
            OpenError::Unsupported { .. } => Error::from_errno(crate::shim::EOPNOTSUPP),
        }
    }
}

/// Longest accepted `NV_VERSION_STRING`, including the NUL.
const VERSION_MAX: usize = 64;

/// Version string passed to the first `nvidia_get_rm_ops()` call: never a driver version, so
/// the call only writes back the running driver's `version_string` (tracker F17).
const HANDSHAKE_VERSION: &[u8] = b"nvidia-dp-cec\0";

/// The kernel's RM client: one `NV01_ROOT` client on its own stack.
///
/// Dropping it does not free the client: the `Session` that owns it does, before its GPUs and
/// then this drop (stack, then the nvidia.ko reference).
pub(crate) struct KernelRm {
    api: Api,
    h_client: u32,
    major: u32,
    stack: Pin<KBox<Mutex<Stack>>>,
    /// What the event callbacks reach (see [`EventCtx`]).
    access: NonNull<KernelGpuAccess>,
    version: [u8; VERSION_MAX],
    version_len: usize,
    // Dropped last: every stack is freed and every GPU closed before nvidia.ko is released.
    _module: ModuleRef,
}

// SAFETY: `access` is only copied into event contexts (see `EventCtx`); `KernelGpuAccess` is
// `Sync`. The rest is `Send + Sync` (the stack behind a mutex).
unsafe impl Send for KernelRm {}
// SAFETY: as above.
unsafe impl Sync for KernelRm {}

impl KernelRm {
    /// Resolves RM, checks the driver branch and allocates the RM client. Event callbacks of the
    /// GPUs set up on it later go to `access`, which must outlive the client (it does: the
    /// access drops the session first, `KernelGpuAccess::stop`).
    ///
    /// Version handshake (F17): `nvidia_get_rm_ops()` is called with a string that never
    /// matches, which makes it write back only the running driver's version; the major is checked
    /// against [`abi::ALLOWED_BRANCHES`]; a second call with the running string fills the table.
    pub(crate) fn open(access: NonNull<KernelGpuAccess>) -> Result<KernelRm, OpenError> {
        let (module, get_rm_ops) = ModuleRef::get().map_err(OpenError::Unavailable)?;

        let mut ops = abi::NvidiaModesetRmOps::with_version(HANDSHAKE_VERSION.as_ptr());
        // SAFETY: `get_rm_ops` is `nvidia_get_rm_ops`; on a version mismatch it only reads the
        // NUL-terminated `version_string` and overwrites that pointer (nv-modeset-interface.c,
        // 525 … 621), which is valid whatever the branch.
        let status = unsafe { get_rm_ops(ptr::from_mut(&mut ops).cast()) };

        let mut version = [0u8; VERSION_MAX];
        let version_len = read_version(ops.version_string, &mut version).ok_or_else(|| {
            pr_err!("nvidia_get_rm_ops() returned no usable version string\n");
            OpenError::Handshake
        })?;
        let ver = core::str::from_utf8(&version[..version_len]).unwrap_or("");
        let major = parse_major(&version[..version_len]).ok_or_else(|| {
            pr_err!("cannot parse NVIDIA driver version \"{}\"\n", ver);
            OpenError::Handshake
        })?;
        if !abi::ALLOWED_BRANCHES.contains(&major) {
            return Err(OpenError::Unsupported { major });
        }
        if status != NV_OK {
            // `ops.version_string` now points to the running driver's own string.
            // SAFETY: as above; the version matches, so it fills the table, whose layout is
            // verified for this branch.
            let status = unsafe { get_rm_ops(ptr::from_mut(&mut ops).cast()) };
            if status != NV_OK {
                pr_err!(
                    "nvidia_get_rm_ops() rejected version {} (status {:#x})\n",
                    ver,
                    status
                );
                return Err(OpenError::Handshake);
            }
        }
        let api = Api::new(&ops, major).ok_or_else(|| {
            pr_err!("nvidia_get_rm_ops() returned an incomplete ops table\n");
            OpenError::Handshake
        })?;

        let stack = api.alloc_stack().map_err(OpenError::Rm)?;
        let stack = KBox::pin_init(new_mutex!(stack), GFP_KERNEL).map_err(OpenError::Rm)?;
        let h_client = {
            let mut stack = stack.lock();
            // SAFETY: not an event class; no parameters.
            unsafe {
                api.alloc::<crate::shared::rm::abi::Nv2080AllocParams>(
                    &mut stack,
                    0,
                    0,
                    abi::NV01_ROOT,
                    None,
                )
            }
        };
        let h_client = h_client.map_err(|st| {
            pr_err!("RM client allocation failed (status {:#x})\n", st);
            OpenError::Rm(EIO)
        })?;
        Ok(KernelRm {
            api,
            h_client,
            major,
            stack,
            access,
            version,
            version_len,
            _module: module,
        })
    }

    /// The running driver's version, e.g. `"620.85.02"`.
    pub(crate) fn driver_version(&self) -> &str {
        core::str::from_utf8(&self.version[..self.version_len]).unwrap_or("")
    }
}

impl RmCall for KernelRm {
    fn h_client(&self) -> u32 {
        self.h_client
    }

    fn control<P: RmParams>(&self, h_object: u32, cmd: u32, params: &mut P) -> u32 {
        self.api
            .control(&mut self.stack.lock(), self.h_client, h_object, cmd, params)
    }

    unsafe fn alloc<P: RmParams>(
        &self,
        h_parent: u32,
        class: u32,
        params: Option<&mut P>,
    ) -> core::result::Result<u32, u32> {
        // SAFETY: forwarded from the caller (event classes: `data` outlives the object).
        unsafe {
            self.api
                .alloc(&mut self.stack.lock(), self.h_client, h_parent, class, params)
        }
    }

    fn free(&self, h_parent: u32, h_object: u32) -> u32 {
        let st = self
            .api
            .free(&mut self.stack.lock(), self.h_client, h_parent, h_object);
        if st != NV_OK && h_object == self.h_client {
            pr_warn!("RM client free failed (status {:#x})\n", st);
        }
        st
    }
}

impl RmClient for KernelRm {
    type Gpu = KernelGpu;
    type EventKeep = KBox<EventCtx>;

    fn driver_major(&self) -> u32 {
        self.major
    }

    /// `NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS`: GPUs RM has initialised (nvkms enumerates the same
    /// way, `OpenDevice()` in nvkms-rm.c). A GPU nobody has opened yet is not attached.
    fn gpu_ids(&self, out: &mut [u32; MAX_GPUS]) -> core::result::Result<usize, u32> {
        let mut p = abi::Nv0000CtrlGpuGetAttachedIdsParams::zeroed();
        let st = self.control(
            self.h_client,
            abi::NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
            &mut p,
        );
        if st != NV_OK {
            return Err(st);
        }
        let n = p
            .gpu_ids
            .iter()
            .take_while(|&&id| id != abi::NV0000_CTRL_GPU_INVALID_ID)
            .count();
        out[..n].copy_from_slice(&p.gpu_ids[..n]);
        Ok(n)
    }

    /// `open_gpu` (client stack), then the GPU's own stack; a failed stack closes the GPU again.
    fn open_gpu(&self, gpu_id: u32) -> core::result::Result<KernelGpu, i32> {
        let rc = self.api.open_gpu(&mut self.stack.lock(), gpu_id);
        if rc != 0 {
            return Err(rc);
        }
        let stack = match self.api.alloc_stack() {
            Ok(s) => KBox::pin_init(new_mutex!(s), GFP_KERNEL),
            Err(e) => Err(e),
        };
        match stack {
            Ok(stack) => Ok(KernelGpu {
                api: self.api,
                h_client: self.h_client,
                stack,
            }),
            Err(e) => {
                self.close_gpu(gpu_id);
                Err(e.to_errno())
            }
        }
    }

    fn close_gpu(&self, gpu_id: u32) {
        self.api.close_gpu(&mut self.stack.lock(), gpu_id);
    }

    /// `NV01_EVENT_KERNEL_CALLBACK_EX` whose `data` is the heap-allocated callback struct of a
    /// new [`EventCtx`]; None when that allocation fails.
    fn event_target(&self, gpu: usize, kind: EventKind) -> Option<EventTarget<KBox<EventCtx>>> {
        let mut ctx = KBox::new(
            EventCtx {
                cb: abi::Nvos10EventKernelCallbackEx {
                    func: Some(event_callback),
                    arg: ptr::null_mut(),
                },
                access: self.access,
                gpu,
                kind,
            },
            GFP_KERNEL,
        )
        .ok()?;
        ctx.cb.arg = ptr::from_mut(&mut *ctx).cast();
        let data = ptr::from_ref(&ctx.cb) as u64;
        Some(EventTarget {
            class: abi::NV01_EVENT_KERNEL_CALLBACK_EX,
            data,
            keep: ctx,
        })
    }
}

/// One opened GPU's call path: its own `nvidia_stack_t`, so that the GPUs' AUX calls do not
/// wait for each other.
pub(crate) struct KernelGpu {
    api: Api,
    h_client: u32,
    stack: Pin<KBox<Mutex<Stack>>>,
}

impl RmCall for KernelGpu {
    fn h_client(&self) -> u32 {
        self.h_client
    }

    fn control<P: RmParams>(&self, h_object: u32, cmd: u32, params: &mut P) -> u32 {
        self.api
            .control(&mut self.stack.lock(), self.h_client, h_object, cmd, params)
    }

    unsafe fn alloc<P: RmParams>(
        &self,
        h_parent: u32,
        class: u32,
        params: Option<&mut P>,
    ) -> core::result::Result<u32, u32> {
        // SAFETY: forwarded from the caller (event classes: `data` outlives the object).
        unsafe {
            self.api
                .alloc(&mut self.stack.lock(), self.h_client, h_parent, class, params)
        }
    }

    fn free(&self, h_parent: u32, h_object: u32) -> u32 {
        self.api
            .free(&mut self.stack.lock(), self.h_client, h_parent, h_object)
    }
}

/// What an armed event's callback needs; RM holds a pointer to `cb`, and `cb.arg` points to the
/// whole context. Kept by the GPU (`RmClient::EventKeep`) until after the RM client is freed.
pub(crate) struct EventCtx {
    cb: abi::Nvos10EventKernelCallbackEx,
    access: NonNull<KernelGpuAccess>,
    gpu: usize,
    kind: EventKind,
}

// SAFETY: `cb` only holds a function pointer and a pointer to this (heap-pinned) context, which
// RM reads; `access` is only used as `&KernelGpuAccess`, which is `Sync`, and outlives the
// context (`KernelRm::open`).
unsafe impl Send for EventCtx {}
// SAFETY: as above; the callback takes `&EventCtx` only.
unsafe impl Sync for EventCtx {}

/// `Callback5ArgVoidReturn` for every armed event.
unsafe extern "C" fn event_callback(
    arg: *mut c_void,
    data: *mut c_void,
    _h_event: u32,
    _data: u32,
    _status: u32,
) {
    // SAFETY: `arg` is the `EventCtx` given to RM in `KernelRm::event_target`; it outlives the
    // RM event object (see `shared::rm::gpu`).
    let ctx = unsafe { &*arg.cast::<EventCtx>() };
    // SAFETY: the access outlives the RM client and so every event object (`KernelRm::open`).
    let access = unsafe { ctx.access.as_ref() };
    match ctx.kind {
        EventKind::DpIrq => {
            let display_id = if data.is_null() {
                0
            } else {
                // SAFETY: for `NV2080_NOTIFIERS_DP_IRQ`, RM's event data is an
                // `Nv2080DpIrqNotification` (as nvkms-rm.c `ReceiveDPIRQEvent()` reads it).
                unsafe { data.cast::<abi::Nv2080DpIrqNotification>().read_unaligned() }.display_id
            };
            access.on_dp_irq(ctx.gpu, display_id);
        }
        EventKind::Hotplug => access.on_hotplug(ctx.gpu),
    }
}

/// Copies the NUL-terminated `NV_VERSION_STRING` at `p`; returns its length without the NUL.
fn read_version(p: *const u8, out: &mut [u8; VERSION_MAX]) -> Option<usize> {
    if p.is_null() {
        return None;
    }
    for i in 0..VERSION_MAX {
        // SAFETY: `p` is nvidia.ko's NUL-terminated version string (or ours), kept alive by the
        // module reference; reading stops at the first NUL.
        let b = unsafe { p.add(i).read() };
        if b == 0 {
            return Some(i);
        }
        out[i] = b;
    }
    None
}
