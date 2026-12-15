// SPDX-License-Identifier: GPL-2.0 OR MIT

//! NVIDIA Resource Manager ABI that both RM call paths use (tracker F3, F17, AGENTS.md rule 4):
//! the in-kernel ops of the module (`kmod/rm/`) and the `/dev/nvidiactl` ioctls of the helper.
//!
//! Declarations mirror NVIDIA open-gpu-kernel-modules (MIT); paths are relative to that tree.
//! Kernel-only ABI (the ops tables, `NVOS21`, the event callback struct, `ALLOWED_BRANCHES`)
//! stays in `kmod/rm/abi.rs`; the helper's ioctl-only ABI (`NV_ESC_*`, card info, OS events) is
//! the helper's.
//!
//! Verified tags. At each, a C probe compiled against that tag's own headers printed
//! `sizeof`/`offsetof` of every struct and field below and the value of every constant, and the
//! output was diffed:
//! - in-kernel path: the first and last tag of every allowed branch, 565.57.01 … 621.73.04
//!   (`kmod/rm/abi.rs`, F28);
//! - ioctl path: 535.247.01 … 620.85.02 (F3), plus 535.43.02, 535.309.01, 550.40.07,
//!   550.163.01, 560.28.03 and 560.35.03 (design `docs/reports/oo-design-76859d7.md` §4.3.1).
//!   Everything here is identical across them except the two system control ids that
//!   [`SystemCtrl::for_major`] selects (F64).
//!
//! Layouts are LP64 with natural alignment (x86_64 and aarch64, the open modules' targets).
//! Every struct has a compile-time size assertion.

use core::mem::{offset_of, size_of};

// ---------------------------------------------------------------------------------------------
// Status codes: src/common/sdk/nvidia/inc/nvstatuscodes.h

pub(crate) const NV_OK: u32 = 0x0000_0000;
pub(crate) const NV_ERR_INVALID_ARGUMENT: u32 = 0x0000_001F;
pub(crate) const NV_ERR_TIMEOUT: u32 = 0x0000_0065;
pub(crate) const NV_ERR_TIMEOUT_RETRY: u32 = 0x0000_0066;

// ---------------------------------------------------------------------------------------------
// src/common/sdk/nvidia/inc/nvos.h: NVOS parameters (the in-kernel `params` union members and
// the ioctl payloads)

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

/// `NVOS64_PARAMETERS` (alloc: the in-kernel `params.alloc` member from 575, the ioctl payload
/// of `NV_ESC_RM_ALLOC`).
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

// ---------------------------------------------------------------------------------------------
// Parameter structs passed to RM by pointer

/// Parameter structs of RM allocations and controls.
///
/// # Safety
///
/// Implementors are `#[repr(C)]` mirrors of an RM parameter struct whose size and layout were
/// verified (module documentation), made only of integers and integer arrays, so that every bit
/// pattern, all zeroes included, is a valid value, and any value RM writes back is too.
pub(crate) unsafe trait RmParams: Sized {
    /// All fields zero, as RM expects unused input fields.
    fn zeroed() -> Self {
        // SAFETY: all-zero bytes are a valid `Self` (trait contract: integers only).
        unsafe { core::mem::zeroed() }
    }
}

// Classes: src/common/sdk/nvidia/inc/class/cl0080.h, cl0073.h, cl2080.h

/// `NV01_DEVICE_0` (cl0080.h).
pub(crate) const NV01_DEVICE_0: u32 = 0x0000_0080;
/// `NV04_DISPLAY_COMMON` (cl0073.h), allocated under the device, no parameters.
pub(crate) const NV04_DISPLAY_COMMON: u32 = 0x0000_0073;
/// `NV20_SUBDEVICE_0` (cl2080.h).
pub(crate) const NV20_SUBDEVICE_0: u32 = 0x0000_2080;

/// `NV0005_ALLOC_PARAMETERS` (class/cl0005.h): an event object. `data` is what the event class
/// needs: the address of the kernel callback struct (`NV01_EVENT_KERNEL_CALLBACK_EX`) or the
/// file descriptor to notify (`NV01_EVENT_OS_EVENT`).
#[repr(C)]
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

// src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080event.h

pub(crate) const NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION: u32 = 0x2080_0301;
pub(crate) const NV2080_CTRL_EVENT_SET_NOTIFICATION_ACTION_REPEAT: u32 = 0x0000_0002;

/// `NV2080_CTRL_EVENT_SET_NOTIFICATION_PARAMS`.
#[repr(C)]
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

pub(crate) const NV0000_CTRL_CMD_GPU_GET_PCI_INFO: u32 = 0x0000_021B;

/// `NV0000_CTRL_GPU_GET_PCI_INFO_PARAMS`. No PCI function: RM decodes domain, bus and device.
#[repr(C)]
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

/// The two 0x0073 system controls whose ids changed between 550 and 555 (design §4.3.1, F64):
/// `NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED` and `NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE` are
/// `0x730120`/`0x730122` at 535.43.02 … 550.163.01 (and 545), `0x730107`/`0x730108` from
/// 555.42.02 on. Their parameter structs did not change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SystemCtrl {
    pub(crate) get_supported: u32,
    pub(crate) get_connect_state: u32,
}

impl SystemCtrl {
    /// The ids of driver major `major`.
    pub(crate) const fn for_major(major: u32) -> Self {
        if major < 555 {
            Self { get_supported: 0x0073_0120, get_connect_state: 0x0073_0122 }
        } else {
            Self { get_supported: 0x0073_0107, get_connect_state: 0x0073_0108 }
        }
    }
}

/// `NV0073_CTRL_SYSTEM_GET_SUPPORTED_PARAMS`.
#[repr(C)]
pub(crate) struct Nv0073CtrlSystemGetSupportedParams {
    pub(crate) sub_device_instance: u32,
    pub(crate) display_mask: u32,
    pub(crate) display_mask_ddc: u32,
}
const _: () = assert!(size_of::<Nv0073CtrlSystemGetSupportedParams>() == 12);
// SAFETY: verified layout (module documentation); plain integers.
unsafe impl RmParams for Nv0073CtrlSystemGetSupportedParams {}

pub(crate) const NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_METHOD_CACHED: u32 = 0x0000_0001;
/// `DRF_DEF(0073, _CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS, _DDC, _DISABLE)`
pub(crate) const NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_DDC_DISABLE: u32 = 1 << 4;
/// `DRF_DEF(0073, _CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS, _LOAD, _DISABLE)`
pub(crate) const NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_LOAD_DISABLE: u32 = 1 << 5;

/// `NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_PARAMS`.
#[repr(C)]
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
pub(crate) const NV0073_CTRL_DP_AUXCH_REPLYTYPE_NACK: u32 = 0x0000_0001;
pub(crate) const NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER: u32 = 0x0000_0002;
pub(crate) const NV0073_CTRL_DP_AUXCH_REPLYTYPE_TIMEOUT: u32 = 0x0000_0003;

/// `NV0073_CTRL_DP_AUXCH_CTRL_PARAMS`. `size` is bytes − 1 on input and bytes transferred on
/// output.
#[repr(C)]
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
