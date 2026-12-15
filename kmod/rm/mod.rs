// SPDX-License-Identifier: GPL-2.0 OR MIT

//! In-kernel NVIDIA Resource Manager access for the open driver 565+ (tracker F17, D19).
//!
//! RM is reached only through nvidia.ko's `nvidia_get_rm_ops()`, resolved at run time by the C
//! shim (`nvdpcec_shim_rm_get()`, AGENTS.md rule 5). Of its ops table only `op`,
//! `alloc_stack`/`free_stack` and `open_gpu`/`close_gpu` are used; `set_callbacks` and
//! `enumerate_gpus` never are.
//!
//! # API
//!
//! - [`Rm::open`]`(sink: Arc<dyn EventSink>) -> Result<Rm, OpenError>`: version handshake,
//!   allowlist, then one RM client, with no GPU yet.
//! - [`Rm::attach`]`(&self) -> Attach`: sets up every GPU RM newly lists as attached
//!   (`logic::attach`, D21): per GPU a device, a display-common object, a subdevice and the DP
//!   IRQ and hotplug event callbacks. Call it at every display scan; RM attaches a GPU only
//!   once nvidia-drm/nvidia-modeset has opened it, which at boot can be after this module
//!   loaded.
//! - [`Rm::driver_version`]`(&self) -> &str`: the running driver, e.g. `"620.85.02"`. A `&str`
//!   rather than `&CStr` because `kernel::str::CStr` became `core::ffi::CStr` after 6.17.
//! - [`Rm::gpus`]`(&self) -> &[Gpu]`: the GPUs set up so far that have a display. The list
//!   only grows; indices into it are the `gpu` arguments of [`EventSink`].
//! - [`allowed_branches`]: the driver-branch allowlist, also in the module's `nvidia_branches`
//!   modinfo field for the installer.
//! - [`Gpu::gpu_id`], [`Gpu::pci`], [`Gpu::connected_dp_displays`] (a display-id mask, with the
//!   caller's `logic::scan::GpuDisplays` cache), [`Gpu::edid`] (into a reusable [`EdidBuf`]),
//!   [`Gpu::aux`] (a [`GpuAux`], the `logic::aux::AuxBackend`), [`Gpu::events_armed`].
//! - Dropping the [`Rm`] frees the RM client (and every object under it), closes the GPUs,
//!   frees the stacks and finally drops the nvidia.ko reference (`nvdpcec_shim_rm_put()`).
//!
//! # Concurrency
//!
//! [`Rm`] is `Send + Sync`. Each [`Gpu`] serialises its RM calls on its own mutex-guarded
//! `nvidia_stack_t`, held for exactly one RM call (one AUX transaction, AGENTS.md rule 2). RM
//! calls may sleep: call them from process context only.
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
//! holds one of this module's GPU mutexes. [`EventSink`] implementations must therefore treat
//! the context as atomic: only queue work, never call into [`Rm`] or take a lock that is held
//! around RM calls.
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

use core::ops::Range;
use core::pin::Pin;
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};
use kernel::ffi::c_void;
use kernel::new_mutex;
use kernel::prelude::*;
use kernel::sync::{Arc, Mutex};
use kernel::time::{delay::fsleep, Delta};

use crate::logic::attach::{GpuWatch, Note, MAX_GPUS};
use crate::logic::aux::{AuxBackend, AuxReply};
use crate::logic::backend;
use crate::logic::scan::GpuDisplays;
use abi::{RmParams, NV_OK};
use api::{Api, ModuleRef, Stack};

const _: () = assert!(MAX_GPUS == abi::NV0000_CTRL_GPU_MAX_ATTACHED_GPUS);

const BRANCHES_KEY: &[u8] = b"nvidia_branches";
const BRANCHES_LEN: usize = backend::modinfo_len(BRANCHES_KEY, &abi::ALLOWED_BRANCHES);
const BRANCHES_ENTRY: [u8; BRANCHES_LEN] =
    backend::modinfo_entry(BRANCHES_KEY, &abi::ALLOWED_BRANCHES);

/// `nvidia_branches=565,570,…`: [`abi::ALLOWED_BRANCHES`] in the module's modinfo, read by the
/// installer with `modinfo -F nvidia_branches` to pick the backend (D21). The loader does not
/// keep `.modinfo` in memory after the load, so code reads [`BRANCHES_TEXT`], never this.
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

/// PCI address of a GPU, as the shim's `nvdpcec_shim_drm_find_connector()` takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PciAddr {
    pub(crate) domain: u32,
    pub(crate) bus: u32,
    /// `PCI_DEVFN(slot, 0)`: RM reports domain, bus and slot only (`NV0000_CTRL_GPU_GET_PCI_INFO`),
    /// and NVIDIA GPUs are function 0 (nvkms prints them the same way).
    pub(crate) devfn: u32,
}

/// Receiver of RM display events.
///
/// Called from RM's event dispatch (see the module documentation): treat it as atomic context,
/// only queue work, never call into [`Rm`]. `gpu` indexes [`Rm::gpus`]. Calls can arrive from
/// the moment [`Rm::open`] arms a GPU (before it returns) until dropping the [`Rm`] has freed
/// the RM client; work queued from here must not outlive the [`Rm`]. RM delivers each
/// notification once per subscribed event object and GSP post, so expect duplicates (F16).
pub(crate) trait EventSink: Send + Sync {
    /// `NV2080_NOTIFIERS_DP_IRQ`: an IRQ_HPD on one of the GPU's DisplayPort connectors.
    /// `display_id` is the RM display id from the event data (`Nv2080DpIrqNotification`), or 0
    /// if RM sent none (`osNotifyEvent()` passes no data). Treat it as a hint: on 0 or an unknown
    /// id, service every display of the GPU.
    fn dp_irq(&self, gpu: usize, display_id: u32);
    /// `NV2080_NOTIFIERS_HOTPLUG`: a display was connected or disconnected; rescan the GPU.
    fn hotplug(&self, gpu: usize);
}

/// Why [`Rm::open`] failed. `open` logs the details of [`OpenError::Handshake`] and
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

/// What one [`Rm::attach`] did.
pub(crate) struct Attach {
    /// The GPUs it set up, as indices into [`Rm::gpus`].
    pub(crate) added: Range<usize>,
    /// What to log about waiting for GPUs. [`Note::CheckFailed`] is logged by `attach` itself.
    pub(crate) note: Option<Note>,
}

/// Longest accepted `NV_VERSION_STRING`, including the NUL.
const VERSION_MAX: usize = 64;

/// Version string passed to the first `nvidia_get_rm_ops()` call: never a driver version, so
/// the call only writes back the running driver's `version_string` (tracker F17).
const HANDSHAKE_VERSION: &[u8] = b"nvidia-dp-cec\0";

/// The RM session: one client, the GPUs with a display, their event callbacks.
pub(crate) struct Rm {
    api: Api,
    h_client: u32,
    stack: Pin<KBox<Mutex<Stack>>>,
    sink: Arc<dyn EventSink>,
    /// GPUs tried so far; held for a whole [`Rm::attach`], which serialises appends to `gpus`.
    watch: Pin<KBox<Mutex<GpuWatch>>>,
    gpus: GpuList,
    version: [u8; VERSION_MAX],
    version_len: usize,
    // Dropped last: every stack is freed and every GPU closed before nvidia.ko is released.
    _module: ModuleRef,
}

impl Rm {
    /// Resolves RM, checks the driver branch and allocates the RM client. GPUs are set up by
    /// [`Rm::attach`].
    ///
    /// Version handshake (F17): `nvidia_get_rm_ops()` is called with a string that never
    /// matches, which makes it write back only the running driver's version; the major is checked
    /// against [`abi::ALLOWED_BRANCHES`]; a second call with the running string fills the table.
    pub(crate) fn open(sink: Arc<dyn EventSink>) -> Result<Rm, OpenError> {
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
        let watch =
            KBox::pin_init(new_mutex!(GpuWatch::new()), GFP_KERNEL).map_err(OpenError::Rm)?;
        let gpus = GpuList::new().map_err(OpenError::Rm)?;
        let mut rm = Rm {
            api,
            h_client: 0,
            stack,
            sink,
            watch,
            gpus,
            version,
            version_len,
            _module: module,
        };

        {
            let mut stack = rm.stack.lock();
            // SAFETY: no parameters.
            let h_client = unsafe {
                rm.api
                    .alloc::<abi::Nv2080AllocParams>(&mut stack, 0, 0, abi::NV01_ROOT, None)
            };
            rm.h_client = h_client.map_err(|st| {
                pr_err!("RM client allocation failed (status {:#x})\n", st);
                OpenError::Rm(EIO)
            })?;
        }
        Ok(rm)
    }

    /// Sets up every GPU RM lists as attached that was not tried before (module documentation,
    /// `logic::attach`). Logs a failed attached-GPU query once per run of failures.
    pub(crate) fn attach(&self) -> Attach {
        let mut watch = self.watch.lock();
        let first = self.gpus().len();
        let ok = match self.attached_gpu_ids() {
            Ok(p) => {
                for &gpu_id in p
                    .gpu_ids
                    .iter()
                    .take_while(|&&id| id != abi::NV0000_CTRL_GPU_INVALID_ID)
                {
                    if !watch.is_new(gpu_id) {
                        continue;
                    }
                    let usable = match self.setup_gpu(gpu_id, self.gpus().len()) {
                        // SAFETY: `watch` is locked, so no other push runs.
                        Ok(Some(gpu)) => match unsafe { self.gpus.push(gpu) } {
                            Ok(()) => true,
                            Err(mut gpu) => {
                                gpu.release();
                                false
                            }
                        },
                        Ok(None) => false,
                        Err(e) => {
                            pr_warn!("GPU {:#x}: skipped ({:?})\n", gpu_id, e);
                            false
                        }
                    };
                    watch.tried(gpu_id, usable);
                }
                Ok(())
            }
            Err(st) => Err(st),
        };
        let note = watch.checked(ok.is_ok());
        if let (Err(st), Some(Note::CheckFailed)) = (ok, note) {
            pr_warn!(
                "GET_ATTACHED_IDS failed (status {:#x}); retrying at every scan\n",
                st
            );
        }
        Attach {
            added: first..self.gpus().len(),
            note,
        }
    }

    /// The running driver's version, e.g. `"620.85.02"`.
    pub(crate) fn driver_version(&self) -> &str {
        core::str::from_utf8(&self.version[..self.version_len]).unwrap_or("")
    }

    /// The GPUs with a display set up so far; [`EventSink`] indices refer to this slice. It only
    /// grows ([`Rm::attach`]); a slice taken earlier stays valid.
    pub(crate) fn gpus(&self) -> &[Gpu] {
        self.gpus.as_slice()
    }

    /// `NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS`: GPUs RM has initialised (nvkms enumerates the same
    /// way, `OpenDevice()` in nvkms-rm.c). A GPU nobody has opened yet is not attached. `Err`:
    /// the RM status.
    fn attached_gpu_ids(&self) -> Result<abi::Nv0000CtrlGpuGetAttachedIdsParams, u32> {
        let mut p = abi::Nv0000CtrlGpuGetAttachedIdsParams::zeroed();
        let st = self.api.control(
            &mut self.stack.lock(),
            self.h_client,
            self.h_client,
            abi::NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
            &mut p,
        );
        if st != NV_OK {
            return Err(st);
        }
        Ok(p)
    }

    /// Opens one GPU and allocates its objects. `Ok(None)`: the GPU has no display.
    fn setup_gpu(&self, gpu_id: u32, index: usize) -> Result<Option<Gpu>> {
        let mut id = abi::Nv0000CtrlGpuGetIdInfoV2Params::zeroed();
        id.gpu_id = gpu_id;
        let mut pci = abi::Nv0000CtrlGpuGetPciInfoParams::zeroed();
        pci.gpu_id = gpu_id;
        {
            let mut stack = self.stack.lock();
            let st = self.api.control(
                &mut stack,
                self.h_client,
                self.h_client,
                abi::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
                &mut id,
            );
            if st != NV_OK {
                pr_warn!(
                    "GPU {:#x}: GET_ID_INFO_V2 failed (status {:#x})\n",
                    gpu_id,
                    st
                );
                return Err(EIO);
            }
            let st = self.api.control(
                &mut stack,
                self.h_client,
                self.h_client,
                abi::NV0000_CTRL_CMD_GPU_GET_PCI_INFO,
                &mut pci,
            );
            if st != NV_OK {
                pr_warn!(
                    "GPU {:#x}: GET_PCI_INFO failed (status {:#x})\n",
                    gpu_id,
                    st
                );
                return Err(EIO);
            }
            let rc = self.api.open_gpu(&mut stack, gpu_id);
            if rc != 0 {
                pr_warn!("GPU {:#x}: open_gpu failed ({})\n", gpu_id, rc);
                return Err(Error::from_errno(rc));
            }
        }

        let gpu_stack = match self.api.alloc_stack() {
            Ok(s) => KBox::pin_init(new_mutex!(s), GFP_KERNEL),
            Err(e) => Err(e),
        };
        let gpu_stack = match gpu_stack {
            Ok(s) => s,
            Err(e) => {
                self.api.close_gpu(&mut self.stack.lock(), gpu_id);
                return Err(e);
            }
        };
        let mut gpu = Gpu {
            api: self.api,
            h_client: self.h_client,
            gpu_id,
            index,
            device_instance: id.device_instance,
            sub_device_instance: id.sub_device_instance,
            pci: PciAddr {
                domain: pci.domain,
                bus: u32::from(pci.bus),
                devfn: u32::from(pci.slot) << 3,
            },
            h_device: 0,
            h_disp: 0,
            h_subdev: 0,
            owns_device: false,
            stack: gpu_stack,
            dp_irq: None,
            hotplug: None,
        };
        let res = match gpu.alloc_objects(self.gpus()) {
            Ok(true) => {
                gpu.arm_events(&self.sink);
                return Ok(Some(gpu));
            }
            Ok(false) => Ok(None),
            Err(e) => Err(e),
        };
        gpu.release();
        res
    }
}

impl Drop for Rm {
    fn drop(&mut self) {
        let mut stack = self.stack.lock();
        if self.h_client != 0 {
            // Frees every object under the client, event objects included; RM takes the GPU
            // lock for it, so no callback is running or will run once this returns
            // (`RS_FLAGS_ACQUIRE_GPUS_LOCK`, src/nvidia/src/kernel/rmapi/resource_list.h).
            let st = self
                .api
                .free(&mut stack, self.h_client, self.h_client, self.h_client);
            if st != NV_OK {
                pr_warn!("RM client free failed (status {:#x})\n", st);
            }
        }
        for gpu in self.gpus() {
            self.api.close_gpu(&mut stack, gpu.gpu_id);
        }
        // Fields drop next: the stacks, the callback contexts (no longer referenced by RM), then
        // the nvidia.ko reference.
    }
}

/// The set-up GPUs: room for [`MAX_GPUS`], allocated once; append-only, so elements never move
/// and a `&[Gpu]` taken earlier stays valid while [`Rm::attach`] (the pump work) appends and CEC
/// callbacks read.
struct GpuList {
    /// Raw parts of a `KVec<Gpu>` of capacity `cap`; elements `..len` are initialised.
    ptr: *mut Gpu,
    cap: usize,
    len: AtomicUsize,
}

// SAFETY: `GpuList` owns its `Gpu`s, which are `Send`.
unsafe impl Send for GpuList {}
// SAFETY: shared access only reads published elements (`as_slice`), which are `Sync`; `push`
// writes past them, serialised by its caller.
unsafe impl Sync for GpuList {}

impl GpuList {
    fn new() -> Result<Self> {
        let (ptr, _, cap) = KVec::<Gpu>::with_capacity(MAX_GPUS, GFP_KERNEL)?.into_raw_parts();
        Ok(GpuList {
            ptr,
            cap,
            len: AtomicUsize::new(0),
        })
    }

    fn as_slice(&self) -> &[Gpu] {
        let len = self.len.load(Ordering::Acquire);
        // SAFETY: elements `..len` are initialised (published by `push` with `Release`) and are
        // neither moved, changed nor dropped while `self` exists.
        unsafe { core::slice::from_raw_parts(self.ptr, len) }
    }

    /// Appends `gpu`; gives it back when the list is full.
    ///
    /// # Safety
    ///
    /// No other `push` runs concurrently.
    unsafe fn push(&self, gpu: Gpu) -> Result<(), Gpu> {
        let len = self.len.load(Ordering::Relaxed);
        if len == self.cap {
            return Err(gpu);
        }
        // SAFETY: `len < cap`: the slot is allocated, uninitialised and not visible to readers,
        // which see `..len`; no concurrent `push` writes it (caller).
        unsafe { self.ptr.add(len).write(gpu) };
        self.len.store(len + 1, Ordering::Release);
        Ok(())
    }
}

impl Drop for GpuList {
    fn drop(&mut self) {
        // SAFETY: the raw parts of the `KVec` from `new`, with `len` initialised elements.
        drop(unsafe { KVec::from_raw_parts(self.ptr, *self.len.get_mut(), self.cap) });
    }
}

/// One GPU with a display.
pub(crate) struct Gpu {
    api: Api,
    h_client: u32,
    gpu_id: u32,
    index: usize,
    device_instance: u32,
    sub_device_instance: u32,
    pci: PciAddr,
    h_device: u32,
    /// `NV04_DISPLAY_COMMON`, the target of every 0x0073 control.
    h_disp: u32,
    /// `NV20_SUBDEVICE_0`, the parent of the event objects.
    h_subdev: u32,
    /// False when the device object belongs to another GPU of the same RM device (SLI).
    owns_device: bool,
    stack: Pin<KBox<Mutex<Stack>>>,
    dp_irq: Option<KBox<EventCtx>>,
    hotplug: Option<KBox<EventCtx>>,
}

/// Rule 1: the only DPCD range this backend writes, the CEC tunneling block.
const CEC_TUNNEL_FIRST: u32 = 0x3000;
const CEC_TUNNEL_LAST: u32 = 0x30FF;

impl Gpu {
    /// RM's GPU id.
    pub(crate) fn gpu_id(&self) -> u32 {
        self.gpu_id
    }

    /// The GPU's PCI address.
    pub(crate) fn pci(&self) -> PciAddr {
        self.pci
    }

    /// False when this GPU shares its device and display objects with an earlier GPU of the same
    /// RM device (SLI): its displays are already listed there (`same_display_object()` in
    /// `src/discover.c`).
    pub(crate) fn owns_display(&self) -> bool {
        self.owns_device
    }

    /// Whether the DP IRQ and hotplug callbacks are armed. Without DP IRQ the caller has to poll
    /// (D17); without hotplug, rescan periodically.
    pub(crate) fn events_armed(&self) -> (bool, bool) {
        (self.dp_irq.is_some(), self.hotplug.is_some())
    }

    fn control<P: RmParams>(&self, h_object: u32, cmd: u32, params: &mut P) -> u32 {
        self.api
            .control(&mut self.stack.lock(), self.h_client, h_object, cmd, params)
    }

    /// `GET_SUPPORTED`'s display mask.
    fn supported_displays(&self) -> Result<u32> {
        let mut sup = abi::Nv0073CtrlSystemGetSupportedParams::zeroed();
        sup.sub_device_instance = self.sub_device_instance;
        let st = self.control(
            self.h_disp,
            abi::NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED,
            &mut sup,
        );
        if st != NV_OK {
            pr_warn!(
                "GPU {:#x}: GET_SUPPORTED failed (status {:#x})\n",
                self.gpu_id,
                st
            );
            return Err(EIO);
        }
        Ok(sup.display_mask)
    }

    /// The cached connect state (no DDC, no load detection) of the displays in `supported`.
    fn connect_state(&self, supported: u32) -> Result<u32> {
        let mut cs = abi::Nv0073CtrlSystemGetConnectStateParams::zeroed();
        cs.sub_device_instance = self.sub_device_instance;
        cs.flags = abi::NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_METHOD_CACHED
            | abi::NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_DDC_DISABLE
            | abi::NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_LOAD_DISABLE;
        cs.display_mask = supported;
        let st = self.control(
            self.h_disp,
            abi::NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE,
            &mut cs,
        );
        if st != NV_OK {
            pr_warn!(
                "GPU {:#x}: GET_CONNECT_STATE failed (status {:#x})\n",
                self.gpu_id,
                st
            );
            return Err(EIO);
        }
        Ok(cs.display_mask)
    }

    /// Display ids (a mask) of the connected DisplayPort displays, as `src/discover.c` finds
    /// them: supported displays, their cached connect state, then the output resource of each,
    /// keeping SOR with protocol DP A/B. `GET_CONNECT_STATE` runs every call; `GET_SUPPORTED`
    /// and the `OR_GET_INFO`s come from `cache` while it holds them for this connect mask
    /// (`logic::scan`).
    pub(crate) fn connected_dp_displays(&self, cache: &mut GpuDisplays) -> Result<u32> {
        let supported = match cache.supported() {
            Some(s) => s,
            None => {
                let s = self.supported_displays()?;
                cache.set_supported(s);
                s
            }
        };
        let mut connected = self.connect_state(supported)?;
        if let Some(dp) = cache.dp_displays(connected) {
            return Ok(dp);
        }
        // Unknown, or the connect mask changed (which forgot `supported` too).
        if cache.supported().is_none() {
            let s = self.supported_displays()?;
            cache.set_supported(s);
            if s != supported {
                connected = self.connect_state(s)?;
            }
        }

        let mut out = 0;
        let mut complete = true;
        for bit in 0..u32::BITS {
            let display_id = 1u32 << bit;
            if connected & display_id == 0 {
                continue;
            }
            let mut or = abi::Nv0073CtrlSpecificOrGetInfoParams::zeroed();
            or.sub_device_instance = self.sub_device_instance;
            or.display_id = display_id;
            let st = self.control(
                self.h_disp,
                abi::NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO,
                &mut or,
            );
            if st != NV_OK {
                pr_warn!(
                    "display {:#x}: OR_GET_INFO failed (status {:#x})\n",
                    display_id,
                    st
                );
                complete = false;
                continue;
            }
            if or.type_ == abi::NV0073_CTRL_SPECIFIC_OR_TYPE_SOR
                && (or.protocol == abi::NV0073_CTRL_SPECIFIC_OR_PROTOCOL_SOR_DP_A
                    || or.protocol == abi::NV0073_CTRL_SPECIFIC_OR_PROTOCOL_SOR_DP_B)
            {
                out |= display_id;
            }
        }
        if complete {
            cache.set_list(connected, out);
        }
        Ok(out)
    }

    /// The EDID RM has cached for `display_id` (`COPY_CACHE_YES`: no DDC traffic, tracker F10),
    /// in `buf`; empty if RM has none.
    pub(crate) fn edid<'a>(&self, display_id: u32, buf: &'a mut EdidBuf) -> &'a [u8] {
        let p = &mut *buf.0;
        p.sub_device_instance = self.sub_device_instance;
        p.display_id = display_id;
        p.buffer_size = abi::NV0073_CTRL_SPECIFIC_GET_EDID_MAX_EDID_BYTES as u32;
        p.flags = abi::NV0073_CTRL_SPECIFIC_GET_EDID_FLAGS_COPY_CACHE_YES;
        let st = self.control(self.h_disp, abi::NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2, p);
        let len = p.buffer_size as usize;
        if st == NV_OK && len <= p.edid_buffer.len() {
            &p.edid_buffer[..len]
        } else {
            &[]
        }
    }

    /// The AUX channel of `display_id`: one `NV0073_CTRL_CMD_DP_AUXCH_CTRL` per transaction.
    pub(crate) fn aux(&self, display_id: u32) -> GpuAux<'_> {
        GpuAux {
            gpu: self,
            display_id,
        }
    }

    /// One native AUX transaction (rules 1 and 2): 1..=16 bytes, writes only inside the CEC
    /// tunneling block, the stack mutex held for this one RM call only.
    fn aux_xfer(&self, display_id: u32, write: bool, addr: u32, data: &mut [u8]) -> AuxReply {
        let len = data.len();
        let allowed = (1..=abi::NV0073_CTRL_DP_AUXCH_MAX_DATA_SIZE).contains(&len)
            && (!write
                || ((CEC_TUNNEL_FIRST..=CEC_TUNNEL_LAST).contains(&addr)
                    && addr + (len as u32 - 1) <= CEC_TUNNEL_LAST));
        if !allowed {
            return AuxReply {
                status: abi::NV_ERR_INVALID_ARGUMENT,
                reply_type: 0,
                done: 0,
                retry_ms: 0,
            };
        }

        let mut p = abi::Nv0073CtrlDpAuxchCtrlParams::zeroed();
        p.sub_device_instance = self.sub_device_instance;
        p.display_id = display_id;
        p.cmd = abi::NV0073_CTRL_DP_AUXCH_CMD_TYPE_AUX
            | if write {
                abi::NV0073_CTRL_DP_AUXCH_CMD_REQ_TYPE_WRITE
            } else {
                abi::NV0073_CTRL_DP_AUXCH_CMD_REQ_TYPE_READ
            };
        p.addr = addr;
        p.size = len as u32 - 1;
        if write {
            p.data[..len].copy_from_slice(data);
        }
        let status = self.control(self.h_disp, abi::NV0073_CTRL_CMD_DP_AUXCH_CTRL, &mut p);
        if !write && status == NV_OK && p.reply_type == abi::NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK {
            let n = len.min(p.size as usize);
            data[..n].copy_from_slice(&p.data[..n]);
        }
        AuxReply {
            status,
            reply_type: p.reply_type,
            done: p.size,
            retry_ms: p.retry_time_ms,
        }
    }

    /// Device (shared with an earlier GPU of the same RM device), display common and subdevice.
    /// `Ok(false)`: no display (`NV04_DISPLAY_COMMON` refused).
    fn alloc_objects(&mut self, earlier: &[Gpu]) -> Result<bool> {
        let mut guard = self.stack.lock();
        let stack = &mut *guard;
        // GPUs linked into one RM device share its device and display objects (src/rm.c).
        if let Some(other) = earlier
            .iter()
            .find(|g| g.device_instance == self.device_instance)
        {
            self.h_device = other.h_device;
            self.h_disp = other.h_disp;
        } else {
            let mut dev = abi::Nv0080AllocParams::zeroed();
            dev.device_id = self.device_instance;
            dev.h_client_share = self.h_client;
            // SAFETY: plain parameters.
            let h = unsafe {
                self.api.alloc(
                    stack,
                    self.h_client,
                    self.h_client,
                    abi::NV01_DEVICE_0,
                    Some(&mut dev),
                )
            };
            self.h_device = h.map_err(|st| {
                pr_warn!(
                    "GPU {:#x}: device allocation failed (status {:#x})\n",
                    self.gpu_id,
                    st
                );
                EIO
            })?;
            self.owns_device = true;
            // SAFETY: no parameters.
            let h = unsafe {
                self.api.alloc::<abi::Nv2080AllocParams>(
                    stack,
                    self.h_client,
                    self.h_device,
                    abi::NV04_DISPLAY_COMMON,
                    None,
                )
            };
            match h {
                Ok(h) => self.h_disp = h,
                Err(st) => {
                    pr_info!("GPU {:#x}: no display (status {:#x})\n", self.gpu_id, st);
                    return Ok(false);
                }
            }
        }
        let mut sub = abi::Nv2080AllocParams {
            sub_device_id: self.sub_device_instance,
        };
        // SAFETY: plain parameters.
        let h = unsafe {
            self.api.alloc(
                stack,
                self.h_client,
                self.h_device,
                abi::NV20_SUBDEVICE_0,
                Some(&mut sub),
            )
        };
        self.h_subdev = h.map_err(|st| {
            pr_warn!(
                "GPU {:#x}: subdevice allocation failed (status {:#x})\n",
                self.gpu_id,
                st
            );
            EIO
        })?;
        Ok(true)
    }

    /// Arms the DP IRQ and hotplug callbacks; a failure leaves that event unarmed.
    fn arm_events(&mut self, sink: &Arc<dyn EventSink>) {
        self.dp_irq = self.arm_event(sink, EventKind::DpIrq);
        self.hotplug = self.arm_event(sink, EventKind::Hotplug);
    }

    fn arm_event(&self, sink: &Arc<dyn EventSink>, kind: EventKind) -> Option<KBox<EventCtx>> {
        let notify_index = match kind {
            EventKind::DpIrq => abi::NV2080_NOTIFIERS_DP_IRQ,
            EventKind::Hotplug => abi::NV2080_NOTIFIERS_HOTPLUG,
        };
        let mut ctx = KBox::new(
            EventCtx {
                cb: abi::Nvos10EventKernelCallbackEx {
                    func: Some(event_callback),
                    arg: ptr::null_mut(),
                },
                sink: sink.clone(),
                gpu: self.index,
                kind,
            },
            GFP_KERNEL,
        )
        .ok()?;
        ctx.cb.arg = ptr::from_mut(&mut *ctx).cast();

        let mut guard = self.stack.lock();
        let stack = &mut *guard;
        let mut ev = abi::Nv0005AllocParams {
            h_parent_client: self.h_client,
            h_src_resource: self.h_subdev,
            h_class: abi::NV01_EVENT_KERNEL_CALLBACK_EX,
            notify_index,
            data: ptr::from_ref(&ctx.cb) as u64,
        };
        // SAFETY: `ctx` (and the callback struct in it) lives on the heap until this GPU is
        // dropped, which happens only after the RM client, and with it this event object, has
        // been freed (`Rm::drop`, `Gpu::release`).
        let h_event = unsafe {
            self.api.alloc(
                stack,
                self.h_client,
                self.h_subdev,
                abi::NV01_EVENT_KERNEL_CALLBACK_EX,
                Some(&mut ev),
            )
        };
        let h_event = match h_event {
            Ok(h) => h,
            Err(st) => {
                pr_warn!(
                    "GPU {:#x}: event {} allocation failed (status {:#x})\n",
                    self.gpu_id,
                    notify_index,
                    st
                );
                return None;
            }
        };
        let mut sn = abi::Nv2080CtrlEventSetNotificationParams::zeroed();
        sn.event = notify_index;
        sn.action = abi::NV2080_CTRL_EVENT_SET_NOTIFICATION_ACTION_REPEAT;
        let st = self.api.control(
            stack,
            self.h_client,
            self.h_subdev,
            abi::NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION,
            &mut sn,
        );
        if st != NV_OK {
            pr_warn!(
                "GPU {:#x}: enabling event {} failed (status {:#x})\n",
                self.gpu_id,
                notify_index,
                st
            );
            self.api.free(stack, self.h_client, self.h_subdev, h_event);
            return None;
        }
        Some(ctx)
    }

    /// Frees this GPU's own objects and closes it (setup failure; `Rm::drop` frees the client
    /// instead).
    fn release(&mut self) {
        let mut guard = self.stack.lock();
        let stack = &mut *guard;
        if self.h_subdev != 0 {
            self.api
                .free(stack, self.h_client, self.h_device, self.h_subdev);
        }
        if self.owns_device {
            // Frees the display object with it.
            self.api
                .free(stack, self.h_client, self.h_client, self.h_device);
        }
        self.api.close_gpu(stack, self.gpu_id);
    }
}

/// Reusable `GET_EDID_V2` parameters (about 2 KiB) for [`Gpu::edid`], so that scans don't
/// allocate.
pub(crate) struct EdidBuf(KBox<abi::Nv0073CtrlSpecificGetEdidV2Params>);

impl EdidBuf {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self(KBox::init(
            abi::Nv0073CtrlSpecificGetEdidV2Params::init_zeroed(),
            GFP_KERNEL,
        )?))
    }
}

/// [`AuxBackend`] of one display; see [`Gpu::aux`].
pub(crate) struct GpuAux<'a> {
    gpu: &'a Gpu,
    display_id: u32,
}

impl AuxBackend for GpuAux<'_> {
    fn xfer(&mut self, write: bool, addr: u32, data: &mut [u8]) -> AuxReply {
        self.gpu.aux_xfer(self.display_id, write, addr, data)
    }

    fn sleep_us(&mut self, us: u32) {
        fsleep(Delta::from_micros(i64::from(us)));
    }
}

#[derive(Clone, Copy)]
enum EventKind {
    DpIrq,
    Hotplug,
}

/// What an armed event's callback needs; RM holds a pointer to `cb`, and `cb.arg` points to the
/// whole context.
struct EventCtx {
    cb: abi::Nvos10EventKernelCallbackEx,
    sink: Arc<dyn EventSink>,
    gpu: usize,
    kind: EventKind,
}

// SAFETY: `cb` only holds a function pointer and a pointer to this (heap-pinned) context, which
// RM reads; the rest is `Send + Sync`.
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
    // SAFETY: `arg` is the `EventCtx` given to RM in `Gpu::arm_event`; it outlives the RM event
    // object (see there).
    let ctx = unsafe { &*arg.cast::<EventCtx>() };
    match ctx.kind {
        EventKind::DpIrq => {
            let display_id = if data.is_null() {
                0
            } else {
                // SAFETY: for `NV2080_NOTIFIERS_DP_IRQ`, RM's event data is an
                // `Nv2080DpIrqNotification` (as nvkms-rm.c `ReceiveDPIRQEvent()` reads it).
                unsafe { data.cast::<abi::Nv2080DpIrqNotification>().read_unaligned() }.display_id
            };
            ctx.sink.dp_irq(ctx.gpu, display_id);
        }
        EventKind::Hotplug => ctx.sink.hotplug(ctx.gpu),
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

/// Major of an `N.N[.N…]` version string (digits and dots only).
fn parse_major(v: &[u8]) -> Option<u32> {
    if v.is_empty() || !v.iter().all(|&b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let dot = v.iter().position(|&b| b == b'.')?;
    let mut major: u32 = 0;
    for &b in &v[..dot] {
        major = major.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    (dot > 0).then_some(major)
}
