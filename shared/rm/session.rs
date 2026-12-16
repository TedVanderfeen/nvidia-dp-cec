// SPDX-License-Identifier: GPL-2.0-or-later

//! The RM session: an [`RmClient`] and the GPUs set up on it so far ([`Gpu`]), published in an
//! append-only [`GpuList`] so that readers (the kernel's CEC callbacks) need no lock while the
//! scan appends.
//!
//! GPU set-up ([`Session::attach`], `shared::attach`, D21): for every GPU id the client newly
//! lists, `GET_ID_INFO_V2` and `GET_PCI_INFO` on the client, `open_gpu`, then on the GPU's own
//! call path a device (shared with an earlier GPU of the same RM device under SLI), a display
//! common object (a refusal means no display: the GPU is closed and not used), a subdevice, and
//! the DP IRQ and hotplug events (an event object, `SET_NOTIFICATION` with `ACTION_REPEAT`; a
//! failure leaves that event unarmed).

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::ops::Range;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::abi::{self, RmParams, SystemCtrl, NV_OK};
use super::gpu::{Gpu, GpuInfo};
use super::RmClient;
use super::super::attach::{GpuWatch, Note, MAX_GPUS};
use super::super::host::{Host, Level, PciAddr};

/// What one [`Session::attach`] did.
pub(crate) struct Attach {
    /// The GPUs it set up, as indices into [`Session::gpus`].
    pub(crate) added: Range<usize>,
    /// What to log about waiting for GPUs. [`Note::CheckFailed`] is logged by `attach` itself.
    /// None when a stop request ended a GPU's set-up ([`super::RmClient::open_gpu`]'s `-EINTR`):
    /// that GPU stays untried and the ones after it are not tried.
    pub(crate) note: Option<Note>,
}

/// The RM session: the client and the GPUs set up so far. `&self` everywhere: kernel CEC
/// callbacks read [`Session::gpus`] while the scan appends.
pub(crate) struct Session<R: RmClient> {
    // Field order is drop order: every GPU (its call path: the kernel's per-GPU stack, whose drop
    // calls nvidia.ko's `free_stack`; its event contexts) drops before `rm`, whose drop releases
    // nvidia.ko (kernel `ModuleRef`) or closes /dev/nvidiactl (daemon). Do not reorder.
    gpus: GpuList<Gpu<R>>,
    rm: R,
}

impl<R: RmClient> Session<R> {
    /// A session of `rm` with no GPU yet, built in place: it holds room for [`MAX_GPUS`] GPUs, so
    /// the value never passes through the stack (design §7.3). The kernel builds it in a
    /// `KBox::new_uninit`, the daemon and the tests in a `Box`.
    ///
    /// # Safety
    ///
    /// `slot` is valid for writes of a `Session<R>` and suitably aligned; on return it holds an
    /// initialised session, which the caller owns (and drops).
    pub(crate) unsafe fn init_at(slot: *mut Self, rm: R) {
        // SAFETY: `slot` is valid for writes (caller); the fields are written through raw
        // pointers, without forming a reference to the uninitialised value. The GPU slots are
        // `MaybeUninit` and need no initialisation.
        unsafe {
            ptr::addr_of_mut!((*slot).gpus.len).write(AtomicUsize::new(0));
            ptr::addr_of_mut!((*slot).gpus.writing).write(AtomicBool::new(false));
            ptr::addr_of_mut!((*slot).rm).write(rm);
        }
    }

    /// The RM client.
    pub(crate) fn rm(&self) -> &R {
        &self.rm
    }

    /// The GPUs with a display set up so far; event `gpu` indices refer to this slice. It only
    /// grows ([`Session::attach`]); a slice taken earlier stays valid.
    pub(crate) fn gpus(&self) -> &[Gpu<R>] {
        self.gpus.as_slice()
    }

    /// The index in [`Session::gpus`] of the GPU whose DP IRQ or hotplug event object has the
    /// handle `h_object` (an OS event's `hObject`, design §9); None for any other handle.
    pub(crate) fn gpu_for_event(&self, h_object: u32) -> Option<usize> {
        self.gpus().iter().position(|g| g.has_event(h_object))
    }

    /// Sets up every GPU the client lists that `watch` has not seen tried (module documentation).
    /// `watch` (the caller's, under its lock) is what makes the waiting notes once-only; a
    /// failed listing is logged once per run of failures ([`Note::CheckFailed`]), set-up
    /// failures once per GPU, all through `host`.
    pub(crate) fn attach<H: Host>(&self, watch: &mut GpuWatch, host: &H) -> Attach {
        let first = self.gpus().len();
        let mut ids = [0u32; MAX_GPUS];
        let listed = self.rm.gpu_ids(&mut ids);
        if let Ok(n) = listed {
            for &gpu_id in &ids[..n.min(MAX_GPUS)] {
                if watch.is_new(gpu_id) {
                    let Some(usable) = self.add_gpu(gpu_id, host) else {
                        return Attach { added: first..self.gpus().len(), note: None };
                    };
                    watch.tried(gpu_id, usable);
                }
            }
        }
        let note = watch.checked(listed.is_ok());
        if let (Err(st), Some(Note::CheckFailed)) = (listed, note) {
            host.log(
                Level::Warn,
                format_args!("GET_ATTACHED_IDS failed (status {:#x}); retrying at every scan", st),
            );
        }
        Attach { added: first..self.gpus().len(), note }
    }

    /// Sets up GPU `gpu_id` and publishes it; whether it is usable (has a display). None: a stop
    /// request ended the set-up.
    fn add_gpu<H: Host>(&self, gpu_id: u32, host: &H) -> Option<bool> {
        Some(match self.setup_gpu(gpu_id, host) {
            Ok(gpu) => match self.gpus.push(gpu) {
                Ok(()) => true,
                Err(mut gpu) => {
                    gpu.release(&self.rm);
                    false
                }
            },
            Err(NoGpu::NoDisplay) => false,
            Err(NoGpu::Stopped) => return None,
            Err(NoGpu::Failed) => {
                host.log(Level::Warn, format_args!("GPU {:#x}: skipped", gpu_id));
                false
            }
        })
    }

    /// A client control that logs its failure.
    fn client_control<P: RmParams, H: Host>(&self, gpu_id: u32, cmd: u32, what: &str, p: &mut P, host: &H) -> Result<(), ()> {
        let h_client = self.rm.h_client();
        let st = self.rm.control(h_client, cmd, p);
        if st != NV_OK {
            host.log(Level::Warn, format_args!("GPU {:#x}: {} failed (status {:#x})", gpu_id, what, st));
            return Err(());
        }
        Ok(())
    }

    /// Opens one GPU and allocates its objects. Err: why there is no GPU; the GPU is closed, and
    /// a failure logged.
    fn setup_gpu<H: Host>(&self, gpu_id: u32, host: &H) -> Result<Gpu<R>, NoGpu> {
        let mut id = abi::Nv0000CtrlGpuGetIdInfoV2Params::zeroed();
        id.gpu_id = gpu_id;
        self.client_control(gpu_id, abi::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, "GET_ID_INFO_V2", &mut id, host)
            .map_err(|()| NoGpu::Failed)?;
        let mut pci = abi::Nv0000CtrlGpuGetPciInfoParams::zeroed();
        pci.gpu_id = gpu_id;
        self.client_control(gpu_id, abi::NV0000_CTRL_CMD_GPU_GET_PCI_INFO, "GET_PCI_INFO", &mut pci, host)
            .map_err(|()| NoGpu::Failed)?;
        let call = self.rm.open_gpu(gpu_id).map_err(|rc| {
            if rc == -super::EINTR {
                // The caller reports the stop.
                return NoGpu::Stopped;
            }
            host.log(Level::Warn, format_args!("GPU {:#x}: open_gpu failed ({})", gpu_id, rc));
            NoGpu::Failed
        })?;
        let info = GpuInfo {
            gpu_id,
            index: self.gpus().len(),
            device_instance: id.device_instance,
            sub_device_instance: id.sub_device_instance,
            pci: PciAddr { domain: pci.domain, bus: u32::from(pci.bus), devfn: u32::from(pci.slot) << 3 },
            ctrl: SystemCtrl::for_major(self.rm.driver_major()),
        };
        let mut gpu = Gpu::new(call, info);
        let why = match gpu.alloc_objects(self.gpus(), host) {
            Ok(true) => {
                gpu.arm_events(&self.rm, host);
                return Ok(gpu);
            }
            Ok(false) => NoGpu::NoDisplay,
            Err(()) => NoGpu::Failed,
        };
        gpu.release(&self.rm);
        Err(why)
    }
}

/// Why [`Session::setup_gpu`] set up no GPU.
enum NoGpu {
    /// The GPU has no display.
    NoDisplay,
    /// A step failed (logged).
    Failed,
    /// A stop request ended `open_gpu` ([`super::RmClient::open_gpu`]'s `-EINTR`).
    Stopped,
}

/// Frees the client (every object under it, so no event callback runs after it: the kernel's
/// `RS_FLAGS_ACQUIRE_GPUS_LOCK` note, F25) and closes every GPU; then the fields drop in
/// declaration order: the GPUs (kernel stacks, event contexts), then the client (kernel:
/// nvidia.ko's reference).
impl<R: RmClient> Drop for Session<R> {
    fn drop(&mut self) {
        let h_client = self.rm.h_client();
        self.rm.free(h_client, h_client);
        for gpu in self.gpus.as_slice() {
            self.rm.close_gpu(gpu.gpu_id());
        }
    }
}

/// Append-only list of at most [`MAX_GPUS`], written through `&self` by one writer at a time and
/// read concurrently. The elements sit in an `UnsafeCell`: writing through a shared reference
/// without one is undefined behaviour. [`GpuList::push`] claims the writer flag, writes slot
/// `len`, then publishes it with `len.store(len + 1, Release)`; readers `len.load(Acquire)` and
/// only touch slots below it, which are never written again until the list drops.
pub(crate) struct GpuList<T> {
    slots: UnsafeCell<MaybeUninit<[T; MAX_GPUS]>>,
    len: AtomicUsize,
    /// A `push` is writing slot `len`.
    writing: AtomicBool,
}

// SAFETY: the list owns its elements; sending it sends them.
unsafe impl<T: Send> Send for GpuList<T> {}
// SAFETY: shared access reads only published slots, which are never written again (`&T` across
// threads: `T: Sync`); the one writer at a time (the `writing` flag) touches only the unpublished
// slot `len`, and moves a `T` in from its own thread (`T: Send`).
unsafe impl<T: Send + Sync> Sync for GpuList<T> {}

impl<T> GpuList<T> {
    fn base(&self) -> *mut T {
        self.slots.get().cast::<T>()
    }

    /// The published elements.
    pub(crate) fn as_slice(&self) -> &[T] {
        let len = self.len.load(Ordering::Acquire);
        // SAFETY: slots `..len` are initialised (published by `push` with `Release`) and are
        // neither moved, written nor dropped while `self` is borrowed.
        unsafe { core::slice::from_raw_parts(self.base(), len) }
    }

    /// Appends `v`; gives it back when the list is full or another `push` is running.
    pub(crate) fn push(&self, v: T) -> Result<(), T> {
        if self.writing.swap(true, Ordering::Acquire) {
            return Err(v);
        }
        let len = self.len.load(Ordering::Relaxed);
        let res = if len < MAX_GPUS {
            // SAFETY: `len < MAX_GPUS`: the slot is in bounds, uninitialised and not visible to
            // readers, which see `..len`; this is the only writer (`writing`).
            unsafe { self.base().add(len).write(v) };
            self.len.store(len + 1, Ordering::Release);
            Ok(())
        } else {
            Err(v)
        };
        self.writing.store(false, Ordering::Release);
        res
    }
}

impl<T> Drop for GpuList<T> {
    fn drop(&mut self) {
        let len = *self.len.get_mut();
        // SAFETY: slots `..len` are initialised and owned by the list; nothing reads them after.
        unsafe { ptr::drop_in_place(ptr::slice_from_raw_parts_mut(self.base(), len)) };
    }
}
