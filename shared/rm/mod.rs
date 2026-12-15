// SPDX-License-Identifier: GPL-2.0 OR MIT

//! NVIDIA Resource Manager access, written once over two call paths.
//!
//! - [`RmCall`]: one RM call path (control, alloc, free). Kernel: `nvidia_modeset_rm_ops_t.op`
//!   on an `nvidia_stack_t` (`kmod/rm/`). Helper: `NV_ESC_RM_*` ioctls on `/dev/nvidiactl`.
//!   Tests: `FakeRm`.
//! - [`RmClient`]: an RM client, a call path for client-level controls plus GPU enumeration,
//!   opening and how events reach its shell.
//! - [`EventKind`], [`EventTarget`]: the two RM notifications both GPU access paths subscribe to
//!   and the event object a client allocates for one.
//! - [`parse_major`]: the major of a driver version string.
//! - [`abi`]: the RM structs and ids both call paths use.
//! - [`gpu`]: one GPU over any client: display discovery, the RM EDID cache, the AUX channel
//!   (`Gpu`, `GpuAux`).
//! - [`session`]: the client and its GPUs, set up as RM attaches them (`Session`, `Attach`).
//!
//! The contract every implementation satisfies (design `docs/reports/oo-design-76859d7.md`
//! §7.1, Liskov): every `control` is exactly one RM call (AGENTS.md rule 2); statuses are RM
//! statuses; `alloc` returns RM-chosen handles; freeing the client frees everything under it.

pub(crate) mod abi;
pub(crate) mod gpu;
pub(crate) mod session;

use super::attach::MAX_GPUS;
use abi::RmParams;

/// One RM call path. Kernel: `rm_kernel_rmapi_op` through `nvidia_modeset_rm_ops_t.op` on an
/// `nvidia_stack_t` behind a mutex held for exactly this call (rule 2), with NVOS21/NVOS64 chosen by
/// branch (F17). Helper: `NV_ESC_RM_CONTROL/ALLOC/FREE` on /dev/nvidiactl (NVOS54/64/00). Tests:
/// FakeRm.
pub(crate) trait RmCall {
    /// The RM client every call is made on.
    fn h_client(&self) -> u32;
    /// NV04_CONTROL. Returns the RM status; a failed ioctl is `RM_STATUS_CALL_FAILED`
    /// (0xffff_ffff, logged by the helper's call path, as rm_ctrl does today).
    fn control<P: RmParams>(&self, h_object: u32, cmd: u32, params: &mut P) -> u32;
    /// NV04_ALLOC with an RM-chosen handle: Ok(handle) or Err(status).
    ///
    /// # Safety
    ///
    /// For event classes, what `params.data` points to stays valid until the object is freed.
    unsafe fn alloc<P: RmParams>(&self, h_parent: u32, class: u32, params: Option<&mut P>) -> Result<u32, u32>;
    /// NV01_FREE of `h_object` and its children; returns the status.
    fn free(&self, h_parent: u32, h_object: u32) -> u32;
}

/// An RM client: client-level calls (it is a call path, hence the supertrait), GPU enumeration and
/// opening, and how events reach its shell. Kernel: `KernelRm` (kmod/rm/mod.rs). Helper: `IoctlRm`
/// (helper/src/nvctl.rs). Tests: FakeRm.
pub(crate) trait RmClient: RmCall {
    /// Call path of one opened GPU (kernel: its own stack; helper: the shared fd, `Copy`).
    type Gpu: RmCall;
    /// What must outlive an armed event object (kernel: `KBox<EventCtx>`; helper: `()`).
    type EventKeep;
    /// Major of the running driver (kernel: from the F17 handshake; helper:
    /// /proc/driver/nvidia/version). Selects branch-dependent control ids
    /// ([`abi::SystemCtrl::for_major`], design §4.3.1).
    fn driver_major(&self) -> u32;
    /// RM GPU ids to consider, in `out[..n]`. Kernel: NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS (F27).
    /// Helper: the CARD_INFO list taken at open (ATTACH_GPUS_TO_FD works once per fd, nv.c
    /// 620.85.02). Err: the RM status.
    fn gpu_ids(&self, out: &mut [u32; MAX_GPUS]) -> Result<usize, u32>;
    /// Kernel: `open_gpu` + `alloc_stack`. Helper: open /dev/nvidiaN + NV_ESC_REGISTER_FD. Err: a
    /// negative errno.
    fn open_gpu(&self, gpu_id: u32) -> Result<Self::Gpu, i32>;
    /// Kernel: `close_gpu` (the stack frees on drop). Helper: nothing (the fd closes on drop).
    fn close_gpu(&self, gpu_id: u32);
    /// The event object to allocate for `kind` on GPU index `gpu`. Kernel:
    /// NV01_EVENT_KERNEL_CALLBACK_EX with `data` = &EventCtx.cb. Helper: NV01_EVENT_OS_EVENT with
    /// `data` = ctl fd (after NV_ESC_ALLOC_OS_EVENT at open). None: not available.
    fn event_target(&self, gpu: usize, kind: EventKind) -> Option<EventTarget<Self::EventKeep>>;
}

/// The RM notifications the backends subscribe to (both broadcasts, AGENTS.md rule 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventKind {
    /// `NV2080_NOTIFIERS_DP_IRQ`: an IRQ_HPD on one of the GPU's DisplayPort connectors.
    DpIrq,
    /// `NV2080_NOTIFIERS_HOTPLUG`: a display was connected or disconnected.
    Hotplug,
}

impl EventKind {
    /// The `NV2080_NOTIFIERS_*` index of this notification.
    pub(crate) const fn notify_index(self) -> u32 {
        match self {
            EventKind::DpIrq => abi::NV2080_NOTIFIERS_DP_IRQ,
            EventKind::Hotplug => abi::NV2080_NOTIFIERS_HOTPLUG,
        }
    }
}

/// The event object an [`RmClient`] allocates for one [`EventKind`]: its class, the
/// `NV0005_ALLOC_PARAMETERS.data` for it, and what must outlive the object.
pub(crate) struct EventTarget<K> {
    pub(crate) class: u32,
    pub(crate) data: u64,
    pub(crate) keep: K,
}

/// Major of an `N.N[.N…]` version string (digits and dots only): the kernel's F17 handshake
/// string and the helper's `/proc/driver/nvidia/version` token.
pub(crate) fn parse_major(v: &[u8]) -> Option<u32> {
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
