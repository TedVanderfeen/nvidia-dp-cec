// SPDX-License-Identifier: GPL-2.0 OR MIT

//! NVIDIA Resource Manager ABI of the in-kernel backend (tracker F17, AGENTS.md rule 4).
//!
//! Declarations mirror NVIDIA open-gpu-kernel-modules (MIT); paths are relative to that tree.
//! The ioctl-path ports come from `include/nvrm/nvrm.h`.
//!
//! Verified tags: the first and last tag of every allowed branch, [`ALLOWED_BRANCHES`]:
//! 565.57.01, 565.77, 570.86.15, 570.211.01, 575.51.02, 575.64.05, 580.65.06, 580.196.11,
//! 590.44.01, 590.48.01, 595.44.02, 595.112.13, 610.43.02, 610.57.04, 615.71.09, 615.78.08,
//! 620.70.06, 620.85.02, 621.73.03 and 621.73.04. At each tag, a C probe compiled against that
//! tag's own headers printed `sizeof`/`offsetof` of every struct and field below and the value of
//! every constant, and the raw headers were diffed. Within each branch the output is identical.
//! Across the range, the only differences that touch this file are the two the backend selects
//! at run time from the driver major:
//! - `nvidia_kernel_rmapi_ops_t.params.alloc` is `NVOS21_PARAMETERS` up to 570 and
//!   `NVOS64_PARAMETERS` from 575 ([`alloc_uses_nvos64`]);
//! - `open_gpu`/`close_gpu` gained `NvBool reset_aware` in 595 ([`gpu_ref_takes_reset_aware`]).
//!
//! Layouts are LP64 with natural alignment (x86_64 and aarch64, the open modules' targets).
//! Nothing checks sizes on this path, so every struct has a compile-time size assertion.

use core::ffi::c_void;
use core::mem::{offset_of, size_of};
use kernel::ffi::c_int;
use kernel::prelude::*;

/// Driver branches whose layouts were verified (see the module documentation).
pub(crate) const ALLOWED_BRANCHES: [u32; 10] = [565, 570, 575, 580, 590, 595, 610, 615, 620, 621];

/// `nvidia_kernel_rmapi_ops_t.params.alloc` is `NVOS64_PARAMETERS` (575+), else
/// `NVOS21_PARAMETERS`.
/// Source: `src/nvidia/arch/nvalloc/unix/include/nv-kernel-rmapi-ops.h`; `rm_kernel_rmapi_op()`
/// in `src/nvidia/arch/nvalloc/unix/src/osapi.c` calls `Nv04AllocKernel` up to 570.211.01 and
/// `Nv04AllocWithAccessKernel` from 575.51.02.
pub(crate) const fn alloc_uses_nvos64(major: u32) -> bool {
    major >= 575
}

/// `open_gpu`/`close_gpu` take a third `NvBool reset_aware` argument (595+).
/// Source: `kernel-open/common/inc/nv-modeset-interface.h` (590.48.01 → 595.44.02).
pub(crate) const fn gpu_ref_takes_reset_aware(major: u32) -> bool {
    major >= 595
}

// ---------------------------------------------------------------------------------------------
// C shim (kmod/shim.h)

/// `nvdpcec_get_rm_ops_fn`: nvidia.ko's `NV_STATUS nvidia_get_rm_ops(nvidia_modeset_rm_ops_t *)`.
pub(crate) type GetRmOpsFn = unsafe extern "C" fn(rm_ops: *mut c_void) -> u32;

unsafe extern "C" {
    /// `symbol_get(nvidia_get_rm_ops)`; `None` with `*err` = `-EPERM` (proprietary taint) or
    /// `-ENOENT` (not loaded, or not GPL-only: drivers before 565).
    pub(crate) fn nvdpcec_shim_rm_get(err: *mut c_int) -> Option<GetRmOpsFn>;
    /// Drops the reference taken by a successful [`nvdpcec_shim_rm_get`].
    pub(crate) fn nvdpcec_shim_rm_put();
}

// ---------------------------------------------------------------------------------------------
// Status codes: src/common/sdk/nvidia/inc/nvstatuscodes.h

pub(crate) const NV_OK: u32 = 0x0000_0000;
pub(crate) const NV_ERR_INVALID_ARGUMENT: u32 = 0x0000_001F;

// ---------------------------------------------------------------------------------------------
// kernel-open/common/inc/nv-modeset-interface.h: nvidia_modeset_rm_ops_t

/// Opaque `nvidia_stack_t` (`nvidia_modeset_stack_ptr` points to it).
pub(crate) type NvStack = c_void;
/// `int (*alloc_stack)(nvidia_modeset_stack_ptr *sp)`; 0 on success, `*sp` may be NULL.
pub(crate) type AllocStackFn = unsafe extern "C" fn(sp: *mut *mut NvStack) -> c_int;
/// `void (*free_stack)(nvidia_modeset_stack_ptr sp)`; accepts NULL.
pub(crate) type FreeStackFn = unsafe extern "C" fn(sp: *mut NvStack);
/// `open_gpu` before 595: `int (*)(NvU32 gpu_id, nvidia_modeset_stack_ptr sp)`.
pub(crate) type OpenGpuFn = unsafe extern "C" fn(gpu_id: u32, sp: *mut NvStack) -> c_int;
/// `open_gpu` from 595: `int (*)(NvU32 gpu_id, nvidia_modeset_stack_ptr sp, NvBool reset_aware)`.
pub(crate) type OpenGpu595Fn =
    unsafe extern "C" fn(gpu_id: u32, sp: *mut NvStack, reset_aware: u8) -> c_int;
/// `close_gpu` before 595: `void (*)(NvU32 gpu_id, nvidia_modeset_stack_ptr sp)`.
pub(crate) type CloseGpuFn = unsafe extern "C" fn(gpu_id: u32, sp: *mut NvStack);
/// `close_gpu` from 595: `void (*)(NvU32 gpu_id, nvidia_modeset_stack_ptr sp, NvBool reset_aware)`.
pub(crate) type CloseGpu595Fn =
    unsafe extern "C" fn(gpu_id: u32, sp: *mut NvStack, reset_aware: u8);
/// `void (*op)(nvidia_modeset_stack_ptr sp, void *ops_cmd)`; `ops_cmd` is a
/// [`NvidiaKernelRmapiOps`].
pub(crate) type OpFn = unsafe extern "C" fn(sp: *mut NvStack, ops_cmd: *mut c_void);
/// A member whose signature depends on the branch (`open_gpu`, `close_gpu`), or one that is never
/// called (`enumerate_gpus`: F17; `set_callbacks`: AGENTS.md rule 5).
pub(crate) type UntypedFn = unsafe extern "C" fn();

/// `nvidia_modeset_rm_ops_t`. Field order and offsets are unchanged 565.57.01 … 621.73.04.
#[repr(C)]
pub(crate) struct NvidiaModesetRmOps {
    /// `const char *version_string`: in, the caller's version; on mismatch, out, the running one.
    pub(crate) version_string: *const u8,
    /// `struct { NvBool allow_write_combining; } system_info` (unused).
    pub(crate) _system_info: u8,
    pub(crate) alloc_stack: Option<AllocStackFn>,
    pub(crate) free_stack: Option<FreeStackFn>,
    /// `NvU32 (*enumerate_gpus)(nv_gpu_info_t *)`: never called (`nv_gpu_info_t` changes size).
    pub(crate) _enumerate_gpus: Option<UntypedFn>,
    /// [`OpenGpuFn`] or [`OpenGpu595Fn`].
    pub(crate) open_gpu: Option<UntypedFn>,
    /// [`CloseGpuFn`] or [`CloseGpu595Fn`].
    pub(crate) close_gpu: Option<UntypedFn>,
    pub(crate) op: Option<OpFn>,
    /// `int (*set_callbacks)(const nvidia_modeset_callbacks_t *)`: never called (rule 5).
    pub(crate) _set_callbacks: Option<UntypedFn>,
}

impl NvidiaModesetRmOps {
    /// All members NULL except the version string.
    pub(crate) const fn with_version(version_string: *const u8) -> Self {
        Self {
            version_string,
            _system_info: 0,
            alloc_stack: None,
            free_stack: None,
            _enumerate_gpus: None,
            open_gpu: None,
            close_gpu: None,
            op: None,
            _set_callbacks: None,
        }
    }
}

const _: () = {
    assert!(size_of::<NvidiaModesetRmOps>() == 72);
    assert!(offset_of!(NvidiaModesetRmOps, _system_info) == 8);
    assert!(offset_of!(NvidiaModesetRmOps, alloc_stack) == 16);
    assert!(offset_of!(NvidiaModesetRmOps, free_stack) == 24);
    assert!(offset_of!(NvidiaModesetRmOps, _enumerate_gpus) == 32);
    assert!(offset_of!(NvidiaModesetRmOps, open_gpu) == 40);
    assert!(offset_of!(NvidiaModesetRmOps, close_gpu) == 48);
    assert!(offset_of!(NvidiaModesetRmOps, op) == 56);
    assert!(offset_of!(NvidiaModesetRmOps, _set_callbacks) == 64);
};

// ---------------------------------------------------------------------------------------------
// src/common/sdk/nvidia/inc/nvos.h: operations, NVOS parameters, kernel callbacks

/// `NV01_FREE`
pub(crate) const NV01_FREE: u32 = 0x0000_0000;
/// `NV04_ALLOC`
pub(crate) const NV04_ALLOC: u32 = 0x0000_0015;
/// `NV04_CONTROL`
pub(crate) const NV04_CONTROL: u32 = 0x0000_0036;
/// `NV01_EVENT_KERNEL_CALLBACK_EX`
pub(crate) const NV01_EVENT_KERNEL_CALLBACK_EX: u32 = 0x0000_007E;

/// `NVOS00_PARAMETERS` (free).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Nvos00Params {
    pub(crate) h_root: u32,
    pub(crate) h_object_parent: u32,
    pub(crate) h_object_old: u32,
    pub(crate) status: u32,
}
const _: () = assert!(size_of::<Nvos00Params>() == 16);

/// `NVOS21_PARAMETERS` (alloc, the `params.alloc` member up to 570).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Nvos21Params {
    pub(crate) h_root: u32,
    pub(crate) h_object_parent: u32,
    pub(crate) h_object_new: u32,
    pub(crate) h_class: u32,
    pub(crate) p_alloc_parms: u64,
    pub(crate) params_size: u32,
    pub(crate) status: u32,
}
const _: () = {
    assert!(size_of::<Nvos21Params>() == 32);
    assert!(offset_of!(Nvos21Params, p_alloc_parms) == 16);
    assert!(offset_of!(Nvos21Params, params_size) == 24);
    assert!(offset_of!(Nvos21Params, status) == 28);
};

/// `NVOS64_PARAMETERS` (alloc, the `params.alloc` member from 575).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Nvos64Params {
    pub(crate) h_root: u32,
    pub(crate) h_object_parent: u32,
    pub(crate) h_object_new: u32,
    pub(crate) h_class: u32,
    pub(crate) p_alloc_parms: u64,
    pub(crate) p_rights_requested: u64,
    pub(crate) params_size: u32,
    pub(crate) flags: u32,
    pub(crate) status: u32,
}
const _: () = {
    assert!(size_of::<Nvos64Params>() == 48);
    assert!(offset_of!(Nvos64Params, p_alloc_parms) == 16);
    assert!(offset_of!(Nvos64Params, p_rights_requested) == 24);
    assert!(offset_of!(Nvos64Params, params_size) == 32);
    assert!(offset_of!(Nvos64Params, flags) == 36);
    assert!(offset_of!(Nvos64Params, status) == 40);
};

/// `NVOS54_PARAMETERS` (control).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Nvos54Params {
    pub(crate) h_client: u32,
    pub(crate) h_object: u32,
    pub(crate) cmd: u32,
    pub(crate) flags: u32,
    pub(crate) params: u64,
    pub(crate) params_size: u32,
    pub(crate) status: u32,
}
const _: () = {
    assert!(size_of::<Nvos54Params>() == 32);
    assert!(offset_of!(Nvos54Params, params) == 16);
    assert!(offset_of!(Nvos54Params, params_size) == 24);
    assert!(offset_of!(Nvos54Params, status) == 28);
};

/// `Callback5ArgVoidReturn`: `void (*)(void *arg1, void *arg2, NvHandle hEvent, NvU32 data,
/// NvU32 status)`. RM passes `NVOS10_EVENT_KERNEL_CALLBACK_EX.arg` as `arg1` and the
/// notification's event data (or NULL) as `arg2`.
pub(crate) type Callback5ArgVoidReturn = unsafe extern "C" fn(
    arg1: *mut c_void,
    arg2: *mut c_void,
    h_event: u32,
    data: u32,
    status: u32,
);

/// `NVOS10_EVENT_KERNEL_CALLBACK_EX`. RM keeps a pointer to it (`NV0005_ALLOC_PARAMETERS.data`):
/// it must stay valid until the event object is freed.
#[repr(C)]
pub(crate) struct Nvos10EventKernelCallbackEx {
    pub(crate) func: Option<Callback5ArgVoidReturn>,
    pub(crate) arg: *mut c_void,
}
const _: () = {
    assert!(size_of::<Nvos10EventKernelCallbackEx>() == 16);
    assert!(offset_of!(Nvos10EventKernelCallbackEx, arg) == 8);
};

// ---------------------------------------------------------------------------------------------
// src/nvidia/arch/nvalloc/unix/include/nv-kernel-rmapi-ops.h: nvidia_kernel_rmapi_ops_t

/// `nvidia_kernel_rmapi_ops_t.params`, the members this backend uses.
///
/// `rm_kernel_rmapi_op()` (`src/nvidia/arch/nvalloc/unix/src/osapi.c`) reads `op` and then only
/// the member that `op` selects. The padding member gives the union the size and alignment of
/// the full C union from 580 on (64 bytes, 8-aligned; 56 bytes before 580), so `params` sits at
/// offset 8 as in C.
#[repr(C)]
pub(crate) union RmapiParams {
    /// `NVOS00_PARAMETERS free` (`NV01_FREE`).
    pub(crate) free: Nvos00Params,
    /// `NVOS21_PARAMETERS alloc` (`NV04_ALLOC`), up to 570.
    pub(crate) alloc21: Nvos21Params,
    /// `NVOS64_PARAMETERS alloc` (`NV04_ALLOC`), from 575.
    pub(crate) alloc64: Nvos64Params,
    /// `NVOS54_PARAMETERS control` (`NV04_CONTROL`).
    pub(crate) control: Nvos54Params,
    _size: [u64; 8],
}

/// `nvidia_kernel_rmapi_ops_t`.
#[repr(C)]
pub(crate) struct NvidiaKernelRmapiOps {
    pub(crate) op: u32,
    pub(crate) params: RmapiParams,
}

impl NvidiaKernelRmapiOps {
    /// Operation `op` with zeroed parameters.
    pub(crate) const fn new(op: u32) -> Self {
        Self {
            op,
            params: RmapiParams { _size: [0; 8] },
        }
    }
}

const _: () = {
    assert!(size_of::<RmapiParams>() == 64);
    assert!(size_of::<NvidiaKernelRmapiOps>() == 72);
    assert!(offset_of!(NvidiaKernelRmapiOps, params) == 8);
};

// ---------------------------------------------------------------------------------------------
// Parameter structs passed to RM by pointer

/// Parameter structs of RM allocations and controls.
///
/// # Safety
///
/// Implementors are `#[repr(C)]` mirrors of an RM parameter struct whose size and layout were
/// verified for every allowed branch, valid for any bit pattern RM writes back.
pub(crate) unsafe trait RmParams: Sized {}

// Classes: src/common/sdk/nvidia/inc/class/cl0000.h, cl0080.h, cl0073.h, cl2080.h

/// `NV01_ROOT` (cl0000.h), the client.
pub(crate) const NV01_ROOT: u32 = 0x0000_0000;
/// `NV01_DEVICE_0` (cl0080.h).
pub(crate) const NV01_DEVICE_0: u32 = 0x0000_0080;
/// `NV04_DISPLAY_COMMON` (cl0073.h), allocated under the device, no parameters.
pub(crate) const NV04_DISPLAY_COMMON: u32 = 0x0000_0073;
/// `NV20_SUBDEVICE_0` (cl2080.h).
pub(crate) const NV20_SUBDEVICE_0: u32 = 0x0000_2080;

/// `NV0005_ALLOC_PARAMETERS` (class/cl0005.h). For `NV01_EVENT_KERNEL_CALLBACK_EX`, `data` is
/// the address of an [`Nvos10EventKernelCallbackEx`].
#[repr(C)]
#[derive(Zeroable)]
pub(crate) struct Nv0005AllocParams {
    pub(crate) h_parent_client: u32,
    pub(crate) h_src_resource: u32,
    pub(crate) h_class: u32,
    pub(crate) notify_index: u32,
    pub(crate) data: u64,
}
const _: () = {
    assert!(size_of::<Nv0005AllocParams>() == 24);
    assert!(offset_of!(Nv0005AllocParams, data) == 16);
};
// SAFETY: verified layout (module documentation); plain integers.
unsafe impl RmParams for Nv0005AllocParams {}

/// `NV0080_ALLOC_PARAMETERS` (class/cl0080.h).
#[repr(C)]
#[derive(Zeroable)]
pub(crate) struct Nv0080AllocParams {
    pub(crate) device_id: u32,
    pub(crate) h_client_share: u32,
    pub(crate) h_target_client: u32,
    pub(crate) h_target_device: u32,
    pub(crate) flags: u32,
    pub(crate) va_space_size: u64,
    pub(crate) va_start_internal: u64,
    pub(crate) va_limit_internal: u64,
    pub(crate) va_mode: u32,
}
const _: () = {
    assert!(size_of::<Nv0080AllocParams>() == 56);
    assert!(offset_of!(Nv0080AllocParams, va_space_size) == 24);
    assert!(offset_of!(Nv0080AllocParams, va_mode) == 48);
};
// SAFETY: verified layout (module documentation); plain integers.
unsafe impl RmParams for Nv0080AllocParams {}

/// `NV2080_ALLOC_PARAMETERS` (class/cl2080.h).
#[repr(C)]
#[derive(Zeroable)]
pub(crate) struct Nv2080AllocParams {
    pub(crate) sub_device_id: u32,
}
const _: () = assert!(size_of::<Nv2080AllocParams>() == 4);
// SAFETY: verified layout (module documentation); plain integers.
unsafe impl RmParams for Nv2080AllocParams {}

// src/common/sdk/nvidia/inc/class/cl2080_notification.h

/// `NV2080_NOTIFIERS_HOTPLUG`: display connect/disconnect.
pub(crate) const NV2080_NOTIFIERS_HOTPLUG: u32 = 1;
/// `NV2080_NOTIFIERS_DP_IRQ`: DisplayPort IRQ_HPD (short pulse).
pub(crate) const NV2080_NOTIFIERS_DP_IRQ: u32 = 7;

/// `Nv2080DpIrqNotification`, the event data of `NV2080_NOTIFIERS_DP_IRQ`.
#[repr(C)]
pub(crate) struct Nv2080DpIrqNotification {
    pub(crate) display_id: u32,
}
const _: () = assert!(size_of::<Nv2080DpIrqNotification>() == 4);

// src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080event.h

pub(crate) const NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION: u32 = 0x2080_0301;
pub(crate) const NV2080_CTRL_EVENT_SET_NOTIFICATION_ACTION_REPEAT: u32 = 0x0000_0002;

/// `NV2080_CTRL_EVENT_SET_NOTIFICATION_PARAMS`.
#[repr(C)]
#[derive(Zeroable)]
pub(crate) struct Nv2080CtrlEventSetNotificationParams {
    pub(crate) event: u32,
    pub(crate) action: u32,
    pub(crate) b_notify_state: u8,
    pub(crate) info32: u32,
    pub(crate) info16: u16,
}
const _: () = {
    assert!(size_of::<Nv2080CtrlEventSetNotificationParams>() == 20);
    assert!(offset_of!(Nv2080CtrlEventSetNotificationParams, info32) == 12);
    assert!(offset_of!(Nv2080CtrlEventSetNotificationParams, info16) == 16);
};
// SAFETY: verified layout (module documentation); plain integers.
unsafe impl RmParams for Nv2080CtrlEventSetNotificationParams {}

// src/common/sdk/nvidia/inc/ctrl/ctrl0000/ctrl0000gpu.h (controls on the client)

pub(crate) const NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS: u32 = 0x0000_0201;
pub(crate) const NV0000_CTRL_GPU_MAX_ATTACHED_GPUS: usize = 32;
pub(crate) const NV0000_CTRL_GPU_INVALID_ID: u32 = 0xFFFF_FFFF;

/// `NV0000_CTRL_GPU_GET_ATTACHED_IDS_PARAMS`.
#[repr(C)]
#[derive(Zeroable)]
pub(crate) struct Nv0000CtrlGpuGetAttachedIdsParams {
    pub(crate) gpu_ids: [u32; NV0000_CTRL_GPU_MAX_ATTACHED_GPUS],
}
const _: () = assert!(size_of::<Nv0000CtrlGpuGetAttachedIdsParams>() == 128);
// SAFETY: verified layout (module documentation); plain integers.
unsafe impl RmParams for Nv0000CtrlGpuGetAttachedIdsParams {}

pub(crate) const NV0000_CTRL_CMD_GPU_GET_PCI_INFO: u32 = 0x0000_021B;

/// `NV0000_CTRL_GPU_GET_PCI_INFO_PARAMS`. No PCI function: RM decodes domain, bus and device.
#[repr(C)]
#[derive(Zeroable)]
pub(crate) struct Nv0000CtrlGpuGetPciInfoParams {
    pub(crate) gpu_id: u32,
    pub(crate) domain: u32,
    pub(crate) bus: u16,
    pub(crate) slot: u16,
}
const _: () = {
    assert!(size_of::<Nv0000CtrlGpuGetPciInfoParams>() == 12);
    assert!(offset_of!(Nv0000CtrlGpuGetPciInfoParams, bus) == 8);
    assert!(offset_of!(Nv0000CtrlGpuGetPciInfoParams, slot) == 10);
};
// SAFETY: verified layout (module documentation); plain integers.
unsafe impl RmParams for Nv0000CtrlGpuGetPciInfoParams {}

pub(crate) const NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2: u32 = 0x0000_0205;

/// `NV0000_CTRL_GPU_GET_ID_INFO_V2_PARAMS`.
#[repr(C)]
#[derive(Zeroable)]
pub(crate) struct Nv0000CtrlGpuGetIdInfoV2Params {
    pub(crate) gpu_id: u32,
    pub(crate) gpu_flags: u32,
    pub(crate) device_instance: u32,
    pub(crate) sub_device_instance: u32,
    pub(crate) sli_status: u32,
    pub(crate) board_id: u32,
    pub(crate) gpu_instance: u32,
    pub(crate) numa_id: i32,
}
const _: () = {
    assert!(size_of::<Nv0000CtrlGpuGetIdInfoV2Params>() == 32);
    assert!(offset_of!(Nv0000CtrlGpuGetIdInfoV2Params, device_instance) == 8);
    assert!(offset_of!(Nv0000CtrlGpuGetIdInfoV2Params, sub_device_instance) == 12);
};
// SAFETY: verified layout (module documentation); plain integers.
unsafe impl RmParams for Nv0000CtrlGpuGetIdInfoV2Params {}

// src/common/sdk/nvidia/inc/ctrl/ctrl0073/ctrl0073system.h

pub(crate) const NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED: u32 = 0x0073_0107;

/// `NV0073_CTRL_SYSTEM_GET_SUPPORTED_PARAMS`.
#[repr(C)]
#[derive(Zeroable)]
pub(crate) struct Nv0073CtrlSystemGetSupportedParams {
    pub(crate) sub_device_instance: u32,
    pub(crate) display_mask: u32,
    pub(crate) display_mask_ddc: u32,
}
const _: () = assert!(size_of::<Nv0073CtrlSystemGetSupportedParams>() == 12);
// SAFETY: verified layout (module documentation); plain integers.
unsafe impl RmParams for Nv0073CtrlSystemGetSupportedParams {}

pub(crate) const NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE: u32 = 0x0073_0108;
pub(crate) const NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_METHOD_CACHED: u32 = 0x0000_0001;
/// `DRF_DEF(0073, _CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS, _DDC, _DISABLE)`
pub(crate) const NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_DDC_DISABLE: u32 = 1 << 4;
/// `DRF_DEF(0073, _CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS, _LOAD, _DISABLE)`
pub(crate) const NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_LOAD_DISABLE: u32 = 1 << 5;

/// `NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_PARAMS`.
#[repr(C)]
#[derive(Zeroable)]
pub(crate) struct Nv0073CtrlSystemGetConnectStateParams {
    pub(crate) sub_device_instance: u32,
    pub(crate) flags: u32,
    pub(crate) display_mask: u32,
    pub(crate) retry_time_ms: u32,
}
const _: () = assert!(size_of::<Nv0073CtrlSystemGetConnectStateParams>() == 16);
// SAFETY: verified layout (module documentation); plain integers.
unsafe impl RmParams for Nv0073CtrlSystemGetConnectStateParams {}

// src/common/sdk/nvidia/inc/ctrl/ctrl0073/ctrl0073specific.h

pub(crate) const NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO: u32 = 0x0073_028B;
pub(crate) const NV0073_CTRL_SPECIFIC_OR_TYPE_SOR: u32 = 0x0000_0002;
pub(crate) const NV0073_CTRL_SPECIFIC_OR_PROTOCOL_SOR_DP_A: u32 = 0x0000_0008;
pub(crate) const NV0073_CTRL_SPECIFIC_OR_PROTOCOL_SOR_DP_B: u32 = 0x0000_0009;

/// `NV0073_CTRL_SPECIFIC_OR_GET_INFO_PARAMS`.
#[repr(C)]
#[derive(Zeroable)]
pub(crate) struct Nv0073CtrlSpecificOrGetInfoParams {
    pub(crate) sub_device_instance: u32,
    pub(crate) display_id: u32,
    pub(crate) index: u32,
    pub(crate) type_: u32,
    pub(crate) protocol: u32,
    pub(crate) dither_type: u32,
    pub(crate) dither_algo: u32,
    pub(crate) location: u32,
    pub(crate) root_port_id: u32,
    pub(crate) dcb_index: u32,
    pub(crate) vbios_address: u64,
    pub(crate) b_is_lit_by_vbios: u8,
    pub(crate) b_is_disp_dynamic: u8,
}
const _: () = {
    assert!(size_of::<Nv0073CtrlSpecificOrGetInfoParams>() == 56);
    assert!(offset_of!(Nv0073CtrlSpecificOrGetInfoParams, type_) == 12);
    assert!(offset_of!(Nv0073CtrlSpecificOrGetInfoParams, protocol) == 16);
};
// SAFETY: verified layout (module documentation); plain integers.
unsafe impl RmParams for Nv0073CtrlSpecificOrGetInfoParams {}

pub(crate) const NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2: u32 = 0x0073_0245;
pub(crate) const NV0073_CTRL_SPECIFIC_GET_EDID_MAX_EDID_BYTES: usize = 2048;
/// `DRF_DEF(0073_CTRL_SPECIFIC, _GET_EDID_FLAGS, _COPY_CACHE, _YES)`: RM's cached EDID, no DDC.
pub(crate) const NV0073_CTRL_SPECIFIC_GET_EDID_FLAGS_COPY_CACHE_YES: u32 = 0x0000_0001;

/// `NV0073_CTRL_SPECIFIC_GET_EDID_V2_PARAMS`.
#[repr(C)]
#[derive(Zeroable)]
pub(crate) struct Nv0073CtrlSpecificGetEdidV2Params {
    pub(crate) sub_device_instance: u32,
    pub(crate) display_id: u32,
    pub(crate) buffer_size: u32,
    pub(crate) flags: u32,
    pub(crate) edid_buffer: [u8; NV0073_CTRL_SPECIFIC_GET_EDID_MAX_EDID_BYTES],
}
const _: () = {
    assert!(size_of::<Nv0073CtrlSpecificGetEdidV2Params>() == 2064);
    assert!(offset_of!(Nv0073CtrlSpecificGetEdidV2Params, edid_buffer) == 16);
};
// SAFETY: verified layout (module documentation); plain integers.
unsafe impl RmParams for Nv0073CtrlSpecificGetEdidV2Params {}

// src/common/sdk/nvidia/inc/ctrl/ctrl0073/ctrl0073dp.h

pub(crate) const NV0073_CTRL_CMD_DP_AUXCH_CTRL: u32 = 0x0073_1341;
pub(crate) const NV0073_CTRL_DP_AUXCH_MAX_DATA_SIZE: usize = 16;
/// `DRF_DEF(0073_CTRL, _DP, _AUXCH_CMD_TYPE, _AUX)`: native AUX.
pub(crate) const NV0073_CTRL_DP_AUXCH_CMD_TYPE_AUX: u32 = 1 << 3;
pub(crate) const NV0073_CTRL_DP_AUXCH_CMD_REQ_TYPE_WRITE: u32 = 0x0000_0000;
pub(crate) const NV0073_CTRL_DP_AUXCH_CMD_REQ_TYPE_READ: u32 = 0x0000_0001;
pub(crate) const NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK: u32 = 0x0000_0000;

/// `NV0073_CTRL_DP_AUXCH_CTRL_PARAMS`. `size` is bytes − 1 on input and bytes transferred on
/// output.
#[repr(C)]
#[derive(Zeroable)]
pub(crate) struct Nv0073CtrlDpAuxchCtrlParams {
    pub(crate) sub_device_instance: u32,
    pub(crate) display_id: u32,
    pub(crate) b_addr_only: u8,
    pub(crate) cmd: u32,
    pub(crate) addr: u32,
    pub(crate) data: [u8; NV0073_CTRL_DP_AUXCH_MAX_DATA_SIZE],
    pub(crate) size: u32,
    pub(crate) reply_type: u32,
    pub(crate) retry_time_ms: u32,
}
const _: () = {
    assert!(size_of::<Nv0073CtrlDpAuxchCtrlParams>() == 48);
    assert!(offset_of!(Nv0073CtrlDpAuxchCtrlParams, cmd) == 12);
    assert!(offset_of!(Nv0073CtrlDpAuxchCtrlParams, data) == 20);
    assert!(offset_of!(Nv0073CtrlDpAuxchCtrlParams, size) == 36);
    assert!(offset_of!(Nv0073CtrlDpAuxchCtrlParams, retry_time_ms) == 44);
};
// SAFETY: verified layout (module documentation); plain integers.
unsafe impl RmParams for Nv0073CtrlDpAuxchCtrlParams {}
