// SPDX-License-Identifier: GPL-2.0-or-later

//! NVIDIA Resource Manager access, written once over two call paths.
//!
//! - [`RmCall`]: one RM call path (control, alloc, free). Daemon: `NV_ESC_RM_*` ioctls on
//!   `/dev/nvidiactl`. Tests: `FakeRm`.
//! - [`RmClient`]: an RM client, a call path for client-level controls plus the GPUs the driver
//!   lists ([`Card`]), opening them and how events reach the daemon.
//! - [`EventKind`], [`EventTarget`]: the two RM notifications the engine subscribes to and the
//!   event object a client allocates for one.
//! - [`parse_major`]: the major of a driver version string.
//! - [`abi`]: the RM structs and ids both call paths use.
//! - [`gpu`]: one GPU over any client: display discovery, the RM EDID cache, the AUX channel
//!   (`Gpu`, `GpuAux`).
//! - [`session`]: the client and its GPUs, set up once at the start (`Session`).
//!
//! The contract every implementation satisfies (design `docs/reports/oo-design-76859d7.md`
//! §7.1, Liskov): every `control` is exactly one RM call (AGENTS.md rule 2); statuses are RM
//! statuses; `alloc` returns RM-chosen handles; freeing the client frees everything under it.

pub(crate) mod abi;
pub(crate) mod gpu;
pub(crate) mod session;

use abi::RmParams;

use crate::host::PciAddr;

/// The most GPUs the daemon reads from `NV_ESC_CARD_INFO` and sets up: one bit each in the
/// engine's and the event drain's masks.
pub(crate) const MAX_GPUS: usize = 32;

/// One GPU the driver lists, usable or not (the daemon: `NV_ESC_CARD_INFO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Card {
    pub(crate) gpu_id: u32,
    pub(crate) pci: PciAddr,
    pub(crate) vendor_id: u16,
    pub(crate) device_id: u16,
}

/// One RM call path. Daemon: `NV_ESC_RM_CONTROL/ALLOC/FREE` on /dev/nvidiactl (NVOS54/64/00).
/// Tests: FakeRm.
pub(crate) trait RmCall {
    /// The RM client every call is made on.
    fn h_client(&self) -> u32;
    /// NV04_CONTROL. Returns the RM status; a failed ioctl is `RM_STATUS_CALL_FAILED`
    /// (0xffff_ffff, logged by the daemon's call path).
    fn control<P: RmParams>(&self, h_object: u32, cmd: u32, params: &mut P) -> u32;
    /// NV04_ALLOC with an RM-chosen handle: Ok(handle) or Err(status).
    fn alloc<P: RmParams>(&self, h_parent: u32, class: u32, params: Option<&mut P>) -> Result<u32, u32>;
    /// NV01_FREE of `h_object` and its children; returns the status.
    fn free(&self, h_parent: u32, h_object: u32) -> u32;
}

/// An RM client: client-level calls (it is a call path, hence the supertrait), the GPUs the
/// driver lists and opening them, and how events reach the daemon. Daemon: `IoctlRm`
/// (daemon/src/nvctl.rs). Tests: FakeRm.
pub(crate) trait RmClient: RmCall {
    /// Call path of one opened GPU (the daemon: its `/dev/nvidiaN`, which closes when it drops).
    type Gpu: RmCall;
    /// Major of the running driver (`/proc/driver/nvidia/version`). Selects branch-dependent
    /// control ids ([`abi::SystemCtrl::for_major`], design §4.3.1).
    fn driver_major(&self) -> u32;
    /// Every GPU the driver lists, with its PCI address: the daemon's `NV_ESC_CARD_INFO` at open
    /// (`ATTACH_GPUS_TO_FD` works once per fd, nv.c 620.85.02, so the list never grows).
    fn cards(&self) -> &[Card];
    /// Opens GPU `gpu_id` (the daemon: `/dev/nvidiaN` + `NV_ESC_REGISTER_FD`). Err: a negative
    /// errno; `-EINTR` ([`EINTR`]) when a stop request ended it (the daemon's wait for the device
    /// node), which is not a failure to report.
    fn open_gpu(&self, gpu_id: u32) -> Result<Self::Gpu, i32>;
    /// The event object to allocate for `kind` on GPU index `gpu` (the daemon:
    /// NV01_EVENT_OS_EVENT with `data` = the control fd, after NV_ESC_ALLOC_OS_EVENT at open).
    /// None: not available.
    fn event_target(&self, gpu: usize, kind: EventKind) -> Option<EventTarget>;
}

/// `EINTR`, negated by [`RmClient::open_gpu`] for a stop request.
pub(crate) const EINTR: i32 = 4;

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

/// The event object an [`RmClient`] allocates for one [`EventKind`]: its class and the
/// `NV0005_ALLOC_PARAMETERS.data` for it.
pub(crate) struct EventTarget {
    pub(crate) class: u32,
    pub(crate) data: u64,
}

/// Major of an `N.N[.N…]` version string (digits and dots only): the daemon's
/// `/proc/driver/nvidia/version` token.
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
